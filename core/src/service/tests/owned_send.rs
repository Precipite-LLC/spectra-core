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

/// The abandon phrase's first Ethereum account, which signed the
/// transactions in the signed-transaction vectors.
const SOURCE: &str = "0x9858EfFD232B4033E47d90003D41EC34EcaEda94";
const OTHER: &str = "0x2222222222222222222222222222222222222222";
const CONTACT: &str = "0x3333333333333333333333333333333333333333";
const HOLDING: &str = "ethereum:native";

/// A transaction of the signed-transaction vectors, as ethers.js signed it:
/// from Source on Ethereum at nonce 7, an EIP-1559 transfer to Other
/// offering 10 gwei and a 3 gwei tip, unless its name says otherwise.
fn vector(name: &str) -> Value {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/evm-signed-transactions.json"
    ))
    .unwrap();
    fixture["transactions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["name"] == name)
        .unwrap()
        .clone()
}

/// What a node answers about a pending transaction: the fields
/// `eth_getTransactionByHash` gives, and the bytes
/// `eth_getRawTransactionByHash` gives, or `None` where it does not serve
/// that method.
type Pending = Arc<std::sync::Mutex<(Value, Option<Value>)>>;

fn pending_answer(fields: Value, raw: Option<Value>) -> Pending {
    Arc::new(std::sync::Mutex::new((fields, raw)))
}

/// An Ethereum node that answers every read an owned send makes. Asked
/// about a pending transaction, it gives the fields of the vectors'
/// EIP-1559 transfer, and does not serve its bytes.
async fn node() -> MockServer {
    node_answering(pending_answer(vector("eip1559")["fields"].clone(), None)).await
}

/// [`node`], answering about a pending transaction as `pending` says.
async fn node_answering(pending: Pending) -> MockServer {
    node_answering_after(pending, std::time::Duration::ZERO).await
}

/// [`node_answering`], each answer `delay` late.
async fn node_answering_after(pending: Pending, delay: std::time::Duration) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(move |request: &Request| {
            let body: Value = request.body_json().unwrap();
            let answer = |call: &Value| {
                let (fields, raw) = pending.lock().unwrap().clone();
                let result = match call["method"].as_str().unwrap() {
                    "eth_chainId" => json!("0x1"),
                    "eth_getTransactionCount" => json!("0x7"),
                    "eth_getBalance" => json!("0x8ac7230489e80000"),
                    "eth_estimateGas" => json!("0x5208"),
                    "eth_getCode" => json!("0x"),
                    "eth_feeHistory" => {
                        json!({"baseFeePerGas":["0x3b9aca00"],"reward":[["0x77359400"]]})
                    }
                    "eth_getTransactionByHash" => fields,
                    "eth_getRawTransactionByHash" => match raw {
                        Some(raw) => raw,
                        None => {
                            return json!({"jsonrpc":"2.0","id":call["id"],"error":{
                                "code":-32601,
                                "message":"the method eth_getRawTransactionByHash does not exist/is not available"
                            }});
                        }
                    },
                    other => panic!("unexpected RPC {other}"),
                };
                json!({"jsonrpc":"2.0","id":call["id"],"result":result})
            };
            ResponseTemplate::new(200)
                .set_delay(delay)
                .set_body_json(match body.as_array() {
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
        expires_at: None,
        references: Vec::new(),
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
            vector("eip1559")["hash"].as_str().unwrap(),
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
/// its nonce and fees are known here, so a node that answers for its hash
/// with another of the wallet's transactions, at nonce 9, does not set the
/// replacement's, for a speed-up or a cancellation. It signed at the
/// network's 4 gwei and 2 gwei tip; the replacement raises both 20%.
#[tokio::test]
async fn a_send_signed_here_is_replaced_from_its_own_signed_bytes() {
    let other = vector("eip1559-nonce-9");
    let server = node_answering(pending_answer(
        other["fields"].clone(),
        Some(other["raw"].clone()),
    ))
    .await;
    let (service, _database) = wallets(vec![server.uri()], &format!("0x{}", "44".repeat(20))).await;
    let secrets = Arc::new(crate::secrets::backends::InMemorySecretStore::new());
    service.set_secret_store(secrets.clone());
    crate::secrets::wallet::store_seed_phrase(
        &*secrets,
        "source",
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
        &Default::default(),
        None,
    )
    .unwrap();
    let mut source = WalletState::single_address(
        "source",
        "Source",
        Chain::Ethereum,
        SOURCE,
        Some("m/44'/60'/0'/0/0".into()),
        false,
    );
    let mut ether = Chain::Ethereum.native_holding_template();
    ether.amount = "10".into();
    source.holdings.push(ether);
    service.upsert_wallet(source).await.unwrap();
    let built = service.build_owned_send(input(OTHER, "0.5")).await.unwrap();
    let signed = service
        .sign_send(built.id.clone(), built.review_digest.clone(), None, None)
        .await
        .unwrap();
    service
        .upsert_history_records(vec![pending_send(
            &signed.id,
            OTHER,
            "0.5",
            signed.transaction_hash.as_deref().unwrap(),
        )])
        .await
        .unwrap();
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

/// A pending send signed elsewhere is replaced only at the nonce and fees
/// its signed bytes prove: the bytes a node serves for its hash, or those
/// rebuilt from the fields it gives, must hash to it, be signed for
/// Ethereum, and recover to the wallet's own address. Fields naming another
/// nonce, or another of the wallet's transactions offered for the hash, are
/// refused, unless the bytes the node also serves prove the real ones; so
/// are a transaction another key signed, one for another network, one
/// signed without a chain id and a blob transaction. A legacy or EIP-2930
/// transaction's one 10 gwei gas price is raised 20% as both fees.
#[tokio::test]
async fn a_send_signed_elsewhere_is_replaced_only_as_its_signed_bytes_prove() {
    let pending = pending_answer(Value::Null, None);
    let server = node_answering(pending.clone()).await;
    let (service, _database) = wallets(vec![server.uri()], &format!("0x{}", "44".repeat(20))).await;
    let unproven = |hash: &str| {
        Err(format!(
            "What the network answers for transaction {hash} does not prove its nonce and fees, so it is not replaced."
        ))
    };
    let renonced = |name: &str| {
        let mut fields = vector(name)["fields"].clone();
        fields["nonce"] = json!("0x9");
        fields
    };
    let fields = |name: &str| vector(name)["fields"].clone();
    let raw = |name: &str| Some(vector(name)["raw"].clone());
    for (name, answer, raw, drafted) in [
        // Rebuilt from its fields, where the node does not serve its bytes.
        ("legacy", fields("legacy"), None, Ok((7, "12", "12"))),
        (
            "access-list",
            fields("access-list"),
            None,
            Ok((7, "12", "12")),
        ),
        // Its bytes prove it, whatever its fields say.
        (
            "eip1559",
            renonced("eip1559"),
            raw("eip1559"),
            Ok((7, "12", "3.6")),
        ),
        ("eip1559", renonced("eip1559"), None, Err(())),
        (
            "eip1559-creation",
            fields("eip1559-nonce-9"),
            raw("eip1559-nonce-9"),
            Err(()),
        ),
        (
            "eip1559-other-signer",
            fields("eip1559-other-signer"),
            raw("eip1559-other-signer"),
            Err(()),
        ),
        (
            "eip1559-op-mainnet",
            fields("eip1559-op-mainnet"),
            raw("eip1559-op-mainnet"),
            Err(()),
        ),
        (
            "legacy-without-chain-id",
            fields("legacy-without-chain-id"),
            raw("legacy-without-chain-id"),
            Err(()),
        ),
        ("blob", fields("blob"), raw("blob"), Err(())),
    ] {
        let hash = vector(name)["hash"].as_str().unwrap().to_string();
        service
            .upsert_history_records(vec![pending_send(name, OTHER, "1", &hash)])
            .await
            .unwrap();
        *pending.lock().unwrap() = (answer, raw);
        let draft = service
            .replacement_draft(name.into(), false)
            .await
            .map(|draft| (draft.nonce, draft.max_fee_gwei, draft.priority_fee_gwei))
            .map_err(|error| error.to_string());
        let expected = match drafted {
            Ok((nonce, max_fee, tip)) => Ok((nonce, max_fee.to_string(), tip.to_string())),
            Err(()) if name == "eip1559-other-signer" => Err(format!(
                "Transaction {hash} was not signed by this wallet's address, so it is not replaced."
            )),
            Err(()) => unproven(&hash),
        };
        assert_eq!(draft, expected, "{name}");
    }
}

/// A node answering another transaction's bytes for the hash, before an
/// honest node answers, loses rather than costing the replacement: the
/// bytes the honest node serves set its nonce and fees.
#[tokio::test]
async fn bytes_a_node_serves_for_another_transaction_lose_to_an_honest_nodes() {
    let lying = node_answering(pending_answer(
        vector("eip1559-nonce-9")["fields"].clone(),
        Some(vector("eip1559-nonce-9")["raw"].clone()),
    ))
    .await;
    let honest = node_answering_after(
        pending_answer(
            vector("eip1559")["fields"].clone(),
            Some(vector("eip1559")["raw"].clone()),
        ),
        std::time::Duration::from_millis(300),
    )
    .await;
    let (service, _database) = wallets(
        vec![lying.uri(), honest.uri()],
        &format!("0x{}", "44".repeat(20)),
    )
    .await;
    let hash = vector("eip1559")["hash"].as_str().unwrap().to_string();
    service
        .upsert_history_records(vec![pending_send("pending", OTHER, "1", &hash)])
        .await
        .unwrap();
    let draft = service
        .replacement_draft("pending".into(), false)
        .await
        .unwrap();
    assert_eq!(
        (
            draft.nonce,
            draft.max_fee_gwei.as_str(),
            draft.priority_fee_gwei.as_str()
        ),
        (7, "12", "3.6")
    );
}

/// A pending send signed elsewhere is replaced from the fees it was signed
/// with only within the ceilings the network's suggested fees are held to:
/// a max fee whose raise passes twice the base-fee ceiling and the tip
/// ceiling (200,500 gwei on Ethereum), or a tip whose raise passes the tip
/// ceiling (500 gwei), is refused rather than drafted.
#[tokio::test]
async fn a_signed_fee_a_replacement_would_raise_past_its_ceiling_is_refused() {
    let pending = pending_answer(Value::Null, None);
    let server = node_answering(pending.clone()).await;
    let (service, _database) = wallets(vec![server.uri()], &format!("0x{}", "44".repeat(20))).await;
    for (name, refusal) in [
        (
            "eip1559-max-fee-170000-gwei",
            "The replacement's max fee is 204000 gwei a gas, above the 200500 gwei Spectra pays at most.",
        ),
        (
            "eip1559-tip-450-gwei",
            "The replacement's priority fee is 540 gwei a gas, above the 500 gwei Spectra tips at most.",
        ),
    ] {
        let signed = vector(name);
        *pending.lock().unwrap() = (signed["fields"].clone(), Some(signed["raw"].clone()));
        service
            .upsert_history_records(vec![pending_send(
                name,
                OTHER,
                "1",
                signed["hash"].as_str().unwrap(),
            )])
            .await
            .unwrap();
        for cancel in [false, true] {
            let error = service
                .replacement_draft(name.into(), cancel)
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(error, refusal);
        }
    }
}

/// A speed-up pays again what the pending transaction pays, so one that does
/// anything else is not sped up, whatever its record says of it: an NFT
/// contract called to move a token, a contract created, an EIP-7702
/// transaction setting an account's code. Each is still cancelled, by a
/// transfer of nothing home at its nonce. A plain transfer whose record
/// names another recipient and amount is sped up as it was signed.
#[tokio::test]
async fn a_speed_up_of_anything_but_a_plain_transfer_is_refused_and_a_cancel_is_not() {
    let nft: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/nft-transfer-vectors.json"
    ))
    .unwrap();
    let caller = nft["signed"]["signer"].as_str().unwrap();
    let pending = pending_answer(Value::Null, None);
    let server = node_answering(pending.clone()).await;
    let (service, _database) = wallets(vec![server.uri()], &format!("0x{}", "44".repeat(20))).await;
    let mut wallet =
        WalletState::single_address("caller", "Caller", Chain::Ethereum, caller, None, true);
    let mut ether = Chain::Ethereum.native_holding_template();
    ether.amount = "10".into();
    wallet.holdings.push(ether);
    service.upsert_wallet(wallet).await.unwrap();
    for (name, wallet, home, signed) in [
        ("call", "caller", caller, nft["signed"]["erc721"].clone()),
        ("creation", "source", SOURCE, vector("eip1559-creation")),
        ("set-code", "source", SOURCE, vector("set-code")),
    ] {
        *pending.lock().unwrap() = (Value::Null, Some(signed["raw"].clone()));
        let hash = signed["hash"].as_str().unwrap();
        let mut record = pending_send(name, OTHER, "1", hash);
        record.wallet_id = Some(wallet.into());
        service.upsert_history_records(vec![record]).await.unwrap();
        assert_eq!(
            service
                .replacement_draft(name.into(), false)
                .await
                .unwrap_err()
                .to_string(),
            format!(
                "Transaction {hash} does more than pay its recipient, so it cannot be sped up; cancel it instead."
            ),
        );
        let cancel = service.replacement_draft(name.into(), true).await.unwrap();
        assert_eq!(
            (
                cancel.destination.as_str(),
                cancel.amount.as_str(),
                cancel.nonce
            ),
            (home, "0", signed["nonce"].as_i64().unwrap()),
            "{name}"
        );
    }
    let signed = vector("eip1559");
    *pending.lock().unwrap() = (Value::Null, Some(signed["raw"].clone()));
    service
        .upsert_history_records(vec![pending_send(
            "transfer",
            CONTACT,
            "5",
            signed["hash"].as_str().unwrap(),
        )])
        .await
        .unwrap();
    let draft = service
        .replacement_draft("transfer".into(), false)
        .await
        .unwrap();
    assert_eq!(
        (draft.destination.as_str(), draft.amount.as_str()),
        (OTHER, "0.123456789012")
    );
}

mod replacement_tests {
    use super::super::replacement_fees;
    use crate::api::evm_json_rpc::EvmFeeEstimate;
    use crate::registry::Chain;

    const GWEI: u128 = 1_000_000_000;

    fn pending(max_fee_gwei: u128, tip_gwei: u128) -> EvmFeeEstimate {
        EvmFeeEstimate {
            max_fee_per_gas_wei: max_fee_gwei * GWEI,
            priority_fee_wei: tip_gwei * GWEI,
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

/// A new address with the ends of one the user knows is named with it, by
/// what they know best: a contact, then their own wallet, then an address
/// they have paid. The address itself is not its own lookalike, and what
/// anyone can put in the history, a payment received, makes no address known.
#[tokio::test]
async fn a_recipient_is_held_against_every_address_the_user_knows() {
    use crate::send::flow::HighRiskSendWarning;
    use crate::send::lookalike::{KnownAddress, KnownAddressHolder};
    const CONTACT: &str = "0x5aAeb6053F3E94C9b9A09f33669435E7Ef1BeAed";
    const PAID: &str = "0x742d35Cc6634C0532925a3b844Bc454e4438f44e";
    // The middle of an address changed, its ends kept.
    let imitate = |address: &str| {
        format!("{}{}{}", &address[..6], "5a".repeat(16), &address[38..]).to_lowercase()
    };
    let (service, _database) = wallets(vec![], &format!("0x{}", "44".repeat(20))).await;
    service
        .apply_state_command(StateCommand::AddAddressBookEntry {
            name: "Alice".into(),
            chain_id: Chain::Ethereum,
            address: CONTACT.into(),
            note: String::new(),
        })
        .await
        .unwrap();
    let received = "0x1234567890123456789012345678901234567890";
    let mut poison = pending_send("in", received, "1", "0x02");
    poison.kind = crate::store::wallet_domain::TransactionKind::Receive;
    service
        .upsert_history_records(vec![pending_send("out", PAID, "1", "0x01"), poison])
        .await
        .unwrap();
    let warned = async |address: String| {
        service
            .high_risk_send_reasons(
                "source".into(),
                HOLDING.into(),
                "1".into(),
                address.clone(),
                address,
                false,
            )
            .await
    };
    for (known, holder) in [
        (
            crate::send::flow::normalize_address(Chain::Ethereum, CONTACT),
            KnownAddressHolder::Contact {
                name: "Alice".into(),
            },
        ),
        (
            OTHER.to_string(),
            KnownAddressHolder::Wallet {
                name: "Other".into(),
            },
        ),
        (PAID.to_string(), KnownAddressHolder::PaidBefore),
    ] {
        let address = imitate(&known);
        assert_eq!(
            warned(address.clone()).await,
            [HighRiskSendWarning::Lookalike {
                address,
                known: KnownAddress {
                    address: known.clone(),
                    holder,
                },
            }],
        );
        assert!(
            !warned(known.clone())
                .await
                .iter()
                .any(|warning| matches!(warning, HighRiskSendWarning::Lookalike { .. })),
            "{known}"
        );
    }
    assert_eq!(
        warned(imitate(received)).await,
        [HighRiskSendWarning::NewAddress]
    );
    // Every EVM network shares one address, so a wallet on another is known
    // here by it.
    let elsewhere = format!("0x{}", "44".repeat(20));
    assert!(matches!(
        warned(imitate(&elsewhere)).await.as_slice(),
        [HighRiskSendWarning::Lookalike { known, .. }]
            if known.address == elsewhere
                && known.holder == KnownAddressHolder::Wallet { name: "Elsewhere".into() }
    ));
}

/// The recipient check says a large part of the holding goes to an address
/// never sent to, before anything is built; not for a small part, for the
/// user's own wallet, nor for coins of a test network.
#[test]
fn a_large_first_payment_is_told_from_an_ordinary_one() {
    use super::super::owned_send::{LargeFirstPayment, RecipientCheck};
    use crate::send::flow::HighRiskSendWarning;
    let large = HighRiskSendWarning::LargeSend {
        percent: 82,
        symbol: "ETH".into(),
    };
    let check = |chain, warnings: &[HighRiskSendWarning]| {
        RecipientCheck::of_stranger(chain, warnings.to_vec())
    };
    let first = check(
        Chain::Ethereum,
        &[large.clone(), HighRiskSendWarning::NewAddress],
    );
    assert!(first.is_new_to_wallet);
    assert_eq!(
        first.large_first_payment,
        Some(LargeFirstPayment {
            percent: 82,
            symbol: "ETH".into()
        })
    );
    for (chain, warnings) in [
        (Chain::Ethereum, vec![HighRiskSendWarning::NewAddress]),
        (Chain::Ethereum, vec![large.clone()]),
        (
            Chain::EthereumSepolia,
            vec![large, HighRiskSendWarning::NewAddress],
        ),
    ] {
        assert_eq!(check(chain, &warnings).large_first_payment, None);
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

impl WalletService {
    /// Give the wallet `amount` of its network's coin beside what it holds,
    /// as a refresh would have: what a quote pays the fee from. Returns the
    /// holding's key.
    pub(crate) async fn hold_coin(&self, wallet_id: &str, amount: &str) -> String {
        let mut wallet = self.stored_wallet(wallet_id).await.unwrap();
        let mut coin = wallet.chain_id.native_holding_template();
        coin.amount = amount.into();
        let key = coin.deployment_id();
        wallet.holdings.retain(|held| held.deployment_id() != key);
        wallet.holdings.push(coin);
        self.upsert_wallet(wallet).await.unwrap();
        key
    }

    /// The request a quote of `amount` to `to` ends in: what a build made
    /// from it is held to.
    pub(crate) async fn quoted_request(
        &self,
        wallet_id: &str,
        holding: &str,
        amount: &str,
        to: &str,
    ) -> Result<crate::send::SendExecutionRequest, SpectraBridgeError> {
        Ok(self
            .quote_owned_send(super::super::send_review::SendReviewInput {
                wallet_id: wallet_id.into(),
                holding_key: holding.into(),
                ..input(to, amount)
            })
            .await?
            .request)
    }
}
