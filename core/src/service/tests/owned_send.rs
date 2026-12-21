//! Sends from a wallet the user holds, judged against every wallet and
//! contact they hold: which destinations are their own, which of their
//! wallets a send offers, what an owned build keeps of its review, who each
//! end of a transfer is, and what a replacement of a pending send pays.
use super::*;
use crate::send::stages::PreparedPayload;
use crate::service::history_query::{EndpointHolder, TransactionEndpoint, TransactionEndpoints};
use crate::store::persistence_models::TransactionRecord;
use crate::store::state::WalletState;
use serde_json::{Value, json};
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

const SOURCE: &str = "0x1111111111111111111111111111111111111111";
const OTHER: &str = "0x2222222222222222222222222222222222222222";
const CONTACT: &str = "0x3333333333333333333333333333333333333333";
const HOLDING: &str = "ethereum:native";

/// An Ethereum node that answers every read an owned send makes. A pending
/// transaction it is asked about has nonce 7.
async fn node() -> MockServer {
    // Offered 10 gwei and a 3 gwei tip, above what the network asks now.
    node_reporting(json!({
        "nonce": "0x7",
        "maxFeePerGas": "0x2540be400",
        "maxPriorityFeePerGas": "0xb2d05e00"
    }))
    .await
}

/// [`node`], answering `eth_getTransactionByHash` with `pending`.
async fn node_reporting(pending: Value) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(move |request: &Request| {
            let body: Value = request.body_json().unwrap();
            let answer = |call: &Value| {
                let result = match call["method"].as_str().unwrap() {
                    "eth_chainId" => json!("0x1"),
                    "eth_getTransactionCount" => json!("0x7"),
                    "eth_getBalance" => json!("0x8ac7230489e80000"),
                    "eth_estimateGas" => json!("0x5208"),
                    "eth_getCode" => json!("0x"),
                    "eth_feeHistory" => {
                        json!({"baseFeePerGas":["0x3b9aca00"],"reward":[["0x77359400"]]})
                    }
                    "eth_getTransactionByHash" => pending.clone(),
                    other => panic!("unexpected RPC {other}"),
                };
                json!({"jsonrpc":"2.0","id":call["id"],"result":result})
            };
            ResponseTemplate::new(200).set_body_json(match body.as_array() {
                Some(batch) => json!(batch.iter().map(answer).collect::<Vec<_>>()),
                None => answer(&body),
            })
        })
        .mount(&server)
        .await;
    server
}

/// Two watched Ethereum wallets, "Source" holding ten ether and "Other",
/// and an Arbitrum wallet "Elsewhere" at `elsewhere`.
async fn wallets(
    endpoints: Vec<String>,
    elsewhere: &str,
) -> (Arc<WalletService>, crate::test_support::TempPath) {
    let service = WalletService::serving(vec![ChainEndpoints {
        capabilities: EndpointCapability::ALL.to_vec(),
        chain_id: Chain::Ethereum,
        endpoints,
    }])
    .unwrap();
    let database = crate::test_support::temp_path("owned-send.sqlite");
    service.opened(database.string()).await.unwrap();
    let mut source =
        WalletState::single_address("source", "Source", Chain::Ethereum, SOURCE, None, true);
    let mut ether = Chain::Ethereum.native_holding_template();
    ether.amount = "10".into();
    source.holdings.push(ether);
    for wallet in [
        source,
        WalletState::single_address("other", "Other", Chain::Ethereum, OTHER, None, true),
        WalletState::single_address(
            "elsewhere",
            "Elsewhere",
            Chain::Arbitrum,
            elsewhere,
            None,
            true,
        ),
    ] {
        service.upsert_wallet(wallet).await.unwrap();
    }
    (service, database)
}

fn input(destination: &str, amount: &str) -> super::super::send_review::SendReviewInput {
    super::super::send_review::SendReviewInput {
        wallet_id: "source".into(),
        holding_key: HOLDING.into(),
        amount: amount.into(),
        destination: destination.into(),
        overrides: None,
        memo: None,
        options: None,
    }
}

/// A pending send of `amount` ether from Source to `address`, as a
/// broadcast stores it.
fn pending_send(id: &str, address: &str, amount: &str, hash: &str) -> TransactionRecord {
    serde_json::from_value(json!({
        "id": id, "walletId": "source", "kind": "send", "status": "pending",
        "walletName": "Source", "assetDisplayName": "Ether", "symbol": "ETH",
        "chainId": "ethereum", "deploymentId": HOLDING, "amount": amount,
        "address": address, "transactionHash": hash, "createdAtUnix": 1234.0
    }))
    .unwrap()
}

/// A send to any of the user's wallets on the network is to their own
/// address, in whatever case it is typed; a stranger's is not.
#[tokio::test]
async fn another_of_the_users_wallets_is_an_own_destination() {
    let (service, _database) = wallets(vec![], &format!("0x{}", "44".repeat(20))).await;
    let own = |destination: String| {
        let service = service.clone();
        async move {
            service
                .is_own_send_destination("source".into(), HOLDING.into(), destination)
                .await
                .unwrap()
        }
    };
    assert!(own(SOURCE.into()).await);
    assert!(own(OTHER.into()).await);
    assert!(own(OTHER.to_uppercase().replacen("0X", "0x", 1)).await);
    assert!(!own(CONTACT.into()).await);
}

/// An owned build keeps what its review said: the self-send confirmation,
/// the warnings, and the network fee the quote showed, which bounds the
/// transaction it stores.
#[tokio::test]
async fn an_owned_build_keeps_its_reviews_advisories_and_fee() {
    let server = node().await;
    let (service, _database) = wallets(vec![server.uri()], &format!("0x{}", "44".repeat(20))).await;
    let quote = service.review_owned_send(input(OTHER, "1")).await.unwrap();
    assert!(quote.requires_self_send_confirmation);
    let quoted_fee = quote
        .preview
        .as_ref()
        .unwrap()
        .estimated_network_fee
        .clone();
    let built = service.build_owned_send(input(OTHER, "1")).await.unwrap();
    let reviewed = crate::send::stages::SendArtifactReview::of_transfer(
        quote.warnings.clone(),
        quote.recipient_warnings.clone(),
        true,
    );
    assert!(
        built
            .review
            .warnings
            .contains(&crate::send::stages::ReviewWarning::OwnAddress)
    );
    assert_eq!(built.review.warnings, reviewed.warnings);
    let fee = built.review.network_fee.clone().unwrap();
    assert_eq!(
        (fee.amount.as_str(), fee.bound),
        (quoted_fee.as_str(), crate::send::stages::FeeBound::Estimate)
    );
    let PreparedPayload::Evm(prepared) =
        service.load_send_artifact(built.id).await.unwrap().prepared
    else {
        panic!("not an EVM transaction")
    };
    assert_eq!(prepared.nonce, 7);
    assert_eq!(
        crate::amount::decimal::from_units(prepared.maximum_fee_wei().unwrap(), 18),
        quoted_fee
    );
}

/// Each end of a stored transfer, and an address about to be sent to, is
/// named by who holds it: the sending wallet, another of the user's wallets
/// on the network, or a saved contact. A wallet on another network is not
/// named, though it shares the address.
#[tokio::test]
async fn transfer_ends_and_destinations_are_named_by_their_holder() {
    let elsewhere = format!("0x{}", "44".repeat(20));
    let (service, _database) = wallets(vec![], &elsewhere).await;
    service
        .apply_state_command(StateCommand::AddAddressBookEntry {
            name: "Alice".into(),
            chain_id: Chain::Ethereum,
            address: CONTACT.into(),
            note: String::new(),
        })
        .await
        .unwrap();
    service
        .upsert_history_records(vec![
            pending_send("to-other", OTHER, "1", &format!("0x{}", "aa".repeat(32))),
            pending_send("to-alice", CONTACT, "1", &format!("0x{}", "bb".repeat(32))),
        ])
        .await
        .unwrap();
    let wallet = |name: &str| Some(EndpointHolder::Wallet { name: name.into() });
    let alice = Some(EndpointHolder::Contact {
        name: "Alice".into(),
    });
    assert_eq!(
        service
            .transaction_endpoints("to-other".into())
            .await
            .unwrap(),
        Some(TransactionEndpoints {
            from: None,
            to: Some(TransactionEndpoint {
                address: OTHER.into(),
                is_mine: false,
                holder: wallet("Other"),
            }),
        })
    );
    assert_eq!(
        service
            .transaction_endpoints("to-alice".into())
            .await
            .unwrap()
            .and_then(|ends| ends.to)
            .and_then(|to| to.holder),
        alice
    );
    let holder = |address: String| {
        let service = service.clone();
        async move {
            service
                .address_holder("source".into(), Chain::Ethereum, address)
                .await
                .unwrap()
        }
    };
    assert_eq!(holder(SOURCE.into()).await, wallet("Source"));
    assert_eq!(
        holder(OTHER.to_uppercase().replacen("0X", "0x", 1)).await,
        wallet("Other")
    );
    assert_eq!(holder(CONTACT.into()).await, alice);
    assert_eq!(holder(elsewhere).await, None);
}

/// A replacement re-sends the pending transfer's exact amount to its
/// recipient at its nonce, its fees 20% over the pending transaction's when
/// the network asks less now; a cancellation sends nothing, to the wallet
/// itself.
#[tokio::test]
async fn a_replacement_resends_the_exact_amount_and_a_cancellation_sends_nothing_home() {
    let server = node().await;
    let (service, _database) = wallets(vec![server.uri()], &format!("0x{}", "44".repeat(20))).await;
    service
        .upsert_history_records(vec![pending_send(
            "pending",
            OTHER,
            "0.123456789012",
            &format!("0x{}", "aa".repeat(32)),
        )])
        .await
        .unwrap();
    let speed_up = service
        .replacement_draft("pending".into(), false)
        .await
        .unwrap();
    assert_eq!(
        (
            speed_up.wallet_id.as_str(),
            speed_up.holding_key.as_str(),
            speed_up.destination.as_str(),
            speed_up.amount.as_str(),
            speed_up.nonce,
            speed_up.max_fee_gwei.as_str(),
            speed_up.priority_fee_gwei.as_str(),
        ),
        ("source", HOLDING, OTHER, "0.123456789012", 7, "12", "3.6")
    );
    let cancel = service
        .replacement_draft("pending".into(), true)
        .await
        .unwrap();
    assert_eq!(
        (
            cancel.destination.as_str(),
            cancel.amount.as_str(),
            cancel.nonce
        ),
        (SOURCE, "0", 7)
    );
}

/// A pending send this wallet signed is replaced from the bytes it signed:
/// its nonce and fees are known here, so a node that reports others for its
/// hash, however high, does not set the replacement's, for a speed-up or a
/// cancellation. It signed at the network's 4 gwei and 2 gwei tip; the
/// replacement raises both 20%.
#[tokio::test]
async fn a_send_signed_here_is_replaced_from_its_own_signed_bytes() {
    const SIGNER: &str = "0x9858EfFD232B4033E47d90003D41EC34EcaEda94";
    let server = node_reporting(json!({
        "nonce": "0x9",
        "maxFeePerGas": format!("0x{:x}", 10u128.pow(24)),
        "maxPriorityFeePerGas": format!("0x{:x}", 10u128.pow(24))
    }))
    .await;
    let (service, _database) = wallets(vec![server.uri()], &format!("0x{}", "44".repeat(20))).await;
    let secrets = Arc::new(crate::secrets::backends::InMemorySecretStore::new());
    service.set_secret_store(secrets.clone());
    crate::secrets::wallet::store_seed_phrase(
        &*secrets,
        "signer",
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
        &Default::default(),
        None,
    )
    .unwrap();
    let mut signer = WalletState::single_address(
        "signer",
        "Signer",
        Chain::Ethereum,
        SIGNER,
        Some("m/44'/60'/0'/0/0".into()),
        false,
    );
    let mut ether = Chain::Ethereum.native_holding_template();
    ether.amount = "10".into();
    signer.holdings.push(ether);
    service.upsert_wallet(signer).await.unwrap();
    let built = service
        .build_owned_send(super::super::send_review::SendReviewInput {
            wallet_id: "signer".into(),
            ..input(OTHER, "0.5")
        })
        .await
        .unwrap();
    let signed = service
        .sign_send(built.id.clone(), built.review_digest.clone(), None, None)
        .await
        .unwrap();
    let mut record = pending_send(
        &signed.id,
        OTHER,
        "0.5",
        signed.transaction_hash.as_deref().unwrap(),
    );
    record.wallet_id = Some("signer".into());
    service.upsert_history_records(vec![record]).await.unwrap();
    for cancel in [false, true] {
        let draft = service
            .replacement_draft(signed.id.clone(), cancel)
            .await
            .unwrap();
        assert_eq!(
            (
                draft.nonce,
                draft.max_fee_gwei.as_str(),
                draft.priority_fee_gwei.as_str()
            ),
            (7, "4.8", "2.4"),
            "cancel {cancel}"
        );
    }
}

/// A pending send signed elsewhere is replaced from the fees a node reports
/// for it only within the ceilings the network's suggested fees are held
/// to: a max fee whose raise passes twice the base-fee ceiling and the tip
/// ceiling (200,500 gwei on Ethereum), or a tip whose raise passes the tip
/// ceiling (500 gwei), is refused rather than drafted.
#[tokio::test]
async fn a_node_reported_fee_a_replacement_would_raise_past_its_ceiling_is_refused() {
    for (max_fee_gwei, tip_gwei, refusal) in [
        (
            170_000u128,
            3u128,
            "The replacement's max fee is 204000 gwei a gas, above the 200500 gwei Spectra pays at most.",
        ),
        (
            1_000,
            450,
            "The replacement's priority fee is 540 gwei a gas, above the 500 gwei Spectra tips at most.",
        ),
    ] {
        let gwei = |value: u128| format!("0x{:x}", value * 1_000_000_000);
        let server = node_reporting(json!({
            "nonce": "0x7",
            "maxFeePerGas": gwei(max_fee_gwei),
            "maxPriorityFeePerGas": gwei(tip_gwei)
        }))
        .await;
        let (service, _database) =
            wallets(vec![server.uri()], &format!("0x{}", "44".repeat(20))).await;
        service
            .upsert_history_records(vec![pending_send(
                "pending",
                OTHER,
                "1",
                &format!("0x{}", "aa".repeat(32)),
            )])
            .await
            .unwrap();
        for cancel in [false, true] {
            let error = service
                .replacement_draft("pending".into(), cancel)
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(error, refusal);
        }
    }
}

mod replacement_tests {
    use super::super::{replacement_fees, signed_evm_terms};
    use crate::api::evm_json_rpc::EvmFeeEstimate;
    use crate::registry::Chain;

    const GWEI: u128 = 1_000_000_000;

    fn pending(max_fee_gwei: u128, tip_gwei: u128) -> EvmFeeEstimate {
        EvmFeeEstimate {
            max_fee_per_gas_wei: max_fee_gwei * GWEI,
            priority_fee_wei: tip_gwei * GWEI,
        }
    }

    /// The nonce, fees and network of each transaction ethers signed for
    /// these fields are read back from its signed bytes: EIP-1559 transfers
    /// at 4 gwei and a 2 gwei tip, and legacy ones at their one gas price,
    /// whose network is in `v`. Bytes of another shape, or with anything
    /// after the transaction, are not read.
    #[test]
    fn signed_bytes_give_back_the_nonce_and_fees_they_were_signed_with() {
        let raw = |value: &serde_json::Value| {
            hex::decode(value.as_str().unwrap().trim_start_matches("0x")).unwrap()
        };
        let nft: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/nft-transfer-vectors.json"
        ))
        .unwrap();
        let fees = |fees: EvmFeeEstimate| (fees.max_fee_per_gas_wei, fees.priority_fee_wei);
        for case in [&nft["signed"]["erc721"], &nft["signed"]["erc1155"]] {
            let (chain_id, signed) = signed_evm_terms(&raw(&case["raw"])).unwrap();
            assert_eq!(chain_id, 1);
            assert_eq!(signed.nonce, case["nonce"].as_u64().unwrap());
            assert_eq!(fees(signed.fees), fees(pending(4, 2)));
        }
        let legacy: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/evm-legacy-transactions.json"
        ))
        .unwrap();
        for case in legacy["transactions"].as_array().unwrap() {
            let (chain_id, signed) = signed_evm_terms(&raw(&case["raw"])).unwrap();
            let price: u128 = case["gas_price"].as_str().unwrap().parse().unwrap();
            assert_eq!(
                chain_id,
                case["chain_id"].as_u64().unwrap(),
                "{}",
                case["name"]
            );
            assert_eq!(signed.nonce, case["nonce"].as_u64().unwrap());
            assert_eq!(fees(signed.fees), (price, price));
        }
        let signed = raw(&nft["signed"]["erc721"]["raw"]);
        let mut trailing = signed.clone();
        trailing.push(0);
        for bytes in [&signed[1..], &trailing[..], &[1u8, 0xc0][..], &[][..]] {
            assert!(signed_evm_terms(bytes).is_none(), "{}", hex::encode(bytes));
        }
    }

    /// A replacement raises each fee 20%, or takes the network's where that
    /// is more, and is held to the ceilings the network's are: the tip to
    /// the tip ceiling, the max fee to twice the base-fee ceiling and the
    /// tip ceiling, and a legacy network's one gas price to its tip ceiling.
    /// A raise to exactly a ceiling is drafted.
    #[test]
    fn a_replacement_is_held_to_the_ceilings_a_suggested_fee_is() {
        let drafted = |chain, suggested: (&str, &str), old| {
            replacement_fees(chain, suggested.0, suggested.1, &old)
                .map(|bump| (bump.max_fee_gwei, bump.priority_fee_gwei))
                .map_err(|error| error.to_string())
        };
        assert_eq!(
            drafted(Chain::Ethereum, ("4", "2"), pending(10, 3)),
            Ok(("12".into(), "3.6".into()))
        );
        assert_eq!(
            drafted(Chain::Ethereum, ("40", "20"), pending(10, 3)),
            Ok(("40".into(), "20".into()))
        );
        // 200,500 gwei and 500 gwei are Ethereum's ceilings, 1.2 times
        // 167,083.3… and 416.6… gwei.
        assert_eq!(
            drafted(
                Chain::Ethereum,
                ("4", "2"),
                EvmFeeEstimate {
                    max_fee_per_gas_wei: 200_500 * GWEI * 10 / 12,
                    priority_fee_wei: 500 * GWEI * 10 / 12,
                }
            ),
            Ok(("200500".into(), "500".into()))
        );
        assert_eq!(
            drafted(Chain::Ethereum, ("4", "2"), pending(167_084, 3)),
            Err("The replacement's max fee is 200500.8 gwei a gas, above the 200500 gwei Spectra pays at most.".into())
        );
        assert_eq!(
            drafted(Chain::Ethereum, ("4", "2"), pending(1_000, 417)),
            Err("The replacement's priority fee is 500.4 gwei a gas, above the 500 gwei Spectra tips at most.".into())
        );
        assert!(Chain::EthereumClassic.evm_legacy_transactions());
        assert_eq!(
            drafted(Chain::EthereumClassic, ("1", "1"), pending(400, 400)),
            Ok(("480".into(), "480".into()))
        );
        assert_eq!(
            drafted(Chain::EthereumClassic, ("1", "1"), pending(417, 417)),
            Err("The replacement's gas price is 500.4 gwei, above the 500 gwei Spectra pays at most.".into())
        );
    }
}

mod shortcut_amount_tests {
    use super::{send_total, shortcut_amount};

    #[test]
    fn shares_are_cut_to_display_precision_and_the_maximum_is_exact() {
        let exact = "0.012490233065563998".to_string();
        assert_eq!(shortcut_amount(exact.clone(), 25, 18), "0.0124902");
        assert_eq!(shortcut_amount(exact.clone(), 100, 18), exact);
        // Dust has no display form; it stays exact rather than become zero.
        let dust = "0.000000000000000001".to_string();
        assert_eq!(shortcut_amount(dust.clone(), 25, 18), dust);
    }

    /// A coin's total is what leaves the wallet, exactly; a token's fee is
    /// another asset's, so it has none, and nor does an unknown fee.
    #[test]
    fn a_total_adds_the_fee_only_where_the_coin_pays_it() {
        assert_eq!(
            send_total(true, "0.001", Some("0.000021")),
            Some("0.001021".to_string())
        );
        assert_eq!(
            send_total(true, "1", Some("0.000000000000000001")),
            Some("1.000000000000000001".to_string())
        );
        assert_eq!(send_total(false, "20", Some("0.000021")), None);
        assert_eq!(send_total(true, "0.001", None), None);
    }
}

mod provisional_amount_tests {
    use super::provisional_amount;

    /// A tenth of the holding, cut to its precision; a holding too small for
    /// a tenth to count is quoted at its smallest unit.
    #[test]
    fn an_empty_amount_is_quoted_for_a_tenth_of_the_holding() {
        assert_eq!(provisional_amount("2.5", 8), "0.25");
        assert_eq!(provisional_amount("0.123456789", 8), "0.01234567");
        assert_eq!(provisional_amount("0.00000009", 8), "0.00000001");
        assert_eq!(provisional_amount("0", 6), "0.000001");
        assert_eq!(provisional_amount("7", 0), "1");
    }
}

mod watch_only_preview {
    //! Exercise app-facing adapters through protocol fixtures, not their decoders.
    use super::*;
    use wiremock::matchers::{body_partial_json, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn service(chain: crate::registry::Chain, server: &MockServer) -> Arc<WalletService> {
        WalletService::serving(vec![ChainEndpoints {
            capabilities: EndpointCapability::ALL.to_vec(),
            chain_id: chain,
            endpoints: vec![server.uri()],
        }])
        .unwrap()
    }

    #[tokio::test]
    async fn owned_non_evm_preview_needs_only_stored_watch_address_and_valid_input() {
        let server = MockServer::start().await;
        let svc = service(crate::registry::Chain::Solana, &server);
        let address = "11111111111111111111111111111111";
        let mut wallet = crate::store::state::WalletState::single_address(
            "watch",
            "Watch",
            crate::registry::Chain::Solana,
            address,
            None,
            true,
        );
        wallet
            .holdings
            .push(crate::store::wallet_domain::AssetHolding {
                name: "Solana".into(),
                symbol: "SOL".into(),
                chain_id: crate::registry::Chain::Solana,
                token_standard: None,
                amount: "2".into(),
                id: String::new(),
                coingecko_id: String::new(),
                contract_address: None,
            });
        svc.wallet_state.write().await.wallets.push(wallet);
        for (amount, nonce) in [("0.0000000001", None), ("NaN", None), ("1", Some(1))] {
            assert!(
                svc.preview_owned_send(
                    "watch".into(),
                    "solana:native".into(),
                    amount.into(),
                    "".into(),
                    nonce,
                    None,
                    None
                )
                .await
                .is_err()
            );
        }
        assert!(server.received_requests().await.unwrap().is_empty());
        Mock::given(method("POST"))
            .and(body_partial_json(
                json!({"method":"getBalance","params":[address]}),
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    json!({"jsonrpc":"2.0","id":1,"result":{"value":2_000_000_000u64}}),
                ),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                json!({"method":"getMinimumBalanceForRentExemption"}),
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"jsonrpc":"2.0","id":1,"result":890_880u64})),
            )
            .mount(&server)
            .await;
        let result = svc
            .preview_owned_send(
                "watch".into(),
                "solana:native".into(),
                "1".into(),
                "".into(),
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let quote = result.expect("quote");
        assert!(quote.shortcuts.contains_key(&100));
        assert_eq!(quote.chain_id, crate::registry::Chain::Solana);
        assert_eq!(quote.preview.max_sendable, "1.999995");
        svc.wallet_state.write().await.wallets[0].address = None;
        let count = server.received_requests().await.unwrap().len();
        assert!(
            svc.preview_owned_send(
                "watch".into(),
                "solana:native".into(),
                "1".into(),
                "".into(),
                None,
                None,
                None
            )
            .await
            .is_err()
        );
        assert_eq!(server.received_requests().await.unwrap().len(), count);
    }
}

/// A send can pick any other of the user's wallets on its network, at the
/// address that wallet's own: not the sending wallet, not a wallet on another
/// network that shares the address, and not a contact.
#[tokio::test]
async fn a_send_offers_the_users_other_wallets_on_its_network() {
    let elsewhere = format!("0x{}", "44".repeat(20));
    let (service, _database) = wallets(vec![], &elsewhere).await;
    service
        .apply_state_command(StateCommand::AddAddressBookEntry {
            name: "Alice".into(),
            chain_id: Chain::Ethereum,
            address: CONTACT.into(),
            note: String::new(),
        })
        .await
        .unwrap();
    let recipient = |id: &str, name: &str, address: &str| OwnWalletRecipient {
        wallet_id: id.into(),
        name: name.into(),
        address: address.into(),
    };
    assert_eq!(
        service
            .own_wallet_recipients("source".into(), Chain::Ethereum)
            .await
            .unwrap(),
        vec![recipient("other", "Other", OTHER)]
    );
    assert_eq!(
        service
            .own_wallet_recipients("elsewhere".into(), Chain::Arbitrum)
            .await
            .unwrap(),
        vec![]
    );
}

/// An account is offered at the address its receive screen hands out, the
/// same however often it is asked, and a send to it names the wallet. A
/// testnet wallet of the family is not offered on mainnet.
#[tokio::test]
async fn an_account_is_offered_at_its_reserved_receive_address() {
    const SEED: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
    let service = WalletService::new(Vec::new()).unwrap();
    let scratch = crate::test_support::temp_path("own-recipients.sqlite");
    let database = scratch.string();
    service.opened(database).await.unwrap();
    let account = |id: &str, name: &str, chain: Chain| {
        let base = chain
            .derivation_profile_path(chain.derivation_profiles()[0], 0)
            .unwrap();
        let context =
            crate::service::address_discovery::UtxoDerivation::new(chain, SEED, base.clone())
                .unwrap();
        let mut wallet = WalletState::single_address(
            id,
            name,
            chain,
            context.derive(0).unwrap().0,
            Some(base.clone()),
            false,
        );
        wallet.signing = crate::store::state::WalletSigning::SeedPhrase {
            password_protected: true,
        };
        wallet.xpub = Some(
            crate::service::address_discovery::UtxoDerivation::account_xpub(
                chain,
                SEED,
                &base,
                &Default::default(),
            )
            .unwrap(),
        );
        (wallet, context)
    };
    let (savings, context) = account("savings", "Savings", Chain::Bitcoin);
    let (test, _) = account("test", "Test", Chain::BitcoinTestnet);
    for wallet in [
        WalletState::single_address(
            "spending",
            "Spending",
            Chain::Bitcoin,
            "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu",
            None,
            true,
        ),
        savings,
        test,
    ] {
        service.upsert_wallet(wallet).await.unwrap();
    }
    let offered = || async {
        service
            .own_wallet_recipients("spending".into(), Chain::Bitcoin)
            .await
            .unwrap()
    };
    let first = offered().await;
    let receive = context.derive(1).unwrap().0;
    assert_eq!(
        first,
        vec![OwnWalletRecipient {
            wallet_id: "savings".into(),
            name: "Savings".into(),
            address: receive.clone(),
        }]
    );
    assert_eq!(offered().await, first);
    assert_eq!(
        service
            .receive_address("savings".into(), Chain::Bitcoin, false)
            .await
            .unwrap(),
        Some(receive.clone())
    );
    assert_eq!(
        service
            .address_holder("spending".into(), Chain::Bitcoin, receive)
            .await
            .unwrap(),
        Some(EndpointHolder::Wallet {
            name: "Savings".into()
        })
    );
}
