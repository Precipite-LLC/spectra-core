use super::*;

/// EIP-137's own namehash vectors.
#[test]
fn namehash_is_eip137s() {
    let hash = |name| hex::encode(crate::api::evm_json_rpc::ens_namehash(name));
    assert_eq!(hash(""), "0".repeat(64));
    assert_eq!(
        hash("eth"),
        "93cdeb708b7545dc668eb9280176169d1c33cfd8ed6f04690a0bcc88a93fc4ae"
    );
    assert_eq!(
        hash("foo.eth"),
        "de9b09fd7c5f901e23a3f19fecc54828e9c848539801e86591bd9801b019f84f"
    );
}

/// Neither a network without EVM approvals nor a wallet that is gone is
/// asked anything.
#[tokio::test]
async fn only_an_evm_wallet_has_approvals() {
    let (service, _database) = crate::derivation::setup::tests::service().await;
    let wallet = service
        .import_wallets(crate::derivation::setup::tests::fixture(
            Chain::Solana,
            crate::derivation::setup::WalletSetupMethod::ImportPhrase,
        ))
        .await
        .unwrap()
        .wallets[0]
        .id
        .clone();
    assert!(matches!(
        service.wallet_token_approvals(wallet.clone()).await,
        Err(SpectraBridgeError::InvalidInput { .. })
    ));
    assert!(service.wallet_ens_name("missing".into()).await.is_err());
}

const OWNER: &str = "0x9858effd232b4033e47d90003d41ec34ecaeda94";
const TOKEN: &str = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const COLLECTION: &str = "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const UNLIMITED: &str = "0x1111111111111111111111111111111111111111";
const SPENT: &str = "0x2222222222222222222222222222222222222222";
const OPERATOR: &str = "0x3333333333333333333333333333333333333333";
const RESOLVER: &str = "0x4444444444444444444444444444444444444444";
const PERMIT2: &str = "0x000000000022d473030f116ddee9f6b43ac78ba3";
/// The time of the node's latest block.
const NOW: u64 = 1_700_000_000;

/// One 32-byte ABI word holding `hex`.
fn word(hex: &str) -> String {
    format!("0x{:0>64}", hex.trim_start_matches("0x"))
}

/// An ABI-encoded string.
fn abi_string(text: &str) -> String {
    format!("0x{:064x}{:064x}{:0<64}", 32, text.len(), hex::encode(text))
}

/// What the node and indexer answer, and what they were sent.
#[derive(Default)]
struct Approvals {
    /// The address the wallet's ENS name resolves to.
    ens_address: String,
    submitted: Vec<String>,
    /// How many more times the allowance read of the `UNLIMITED` spender
    /// answers with an error.
    unlimited_read_failures: u32,
}

/// An Ethereum node at `/rpc` and a Blockscout-compatible indexer at
/// `/scout`. The wallet logged ERC-20 approvals to one spender twice and to
/// one whose allowance it has since spent, one of NFT 7 and one of NFT 8,
/// which it has since given away, an operator of their collection, and Permit2
/// allowances to a spender whose time has passed and to one whose has not.
async fn approvals_node(state: Arc<std::sync::Mutex<Approvals>>) -> wiremock::MockServer {
    use serde_json::{Value, json};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(move |request: &Request| {
            if request.url.path().starts_with("/scout") {
                let query: HashMap<String, String> =
                    request.url.query_pairs().into_owned().collect();
                if query.get("module").map(String::as_str) != Some("logs")
                    || query.get("topic1") != Some(&word(OWNER))
                {
                    return ResponseTemplate::new(400);
                }
                use crate::api::blockscout::{
                    APPROVAL_FOR_ALL_TOPIC, APPROVAL_TOPIC, PERMIT2_APPROVAL_TOPIC,
                };
                let log = |index: u64, address: &str, event: &str, third: &str, fourth: Value| {
                    json!({"address": address, "blockNumber": "0x10", "data": word("0"),
                        "logIndex": format!("0x{index:x}"),
                        "transactionHash": format!("0x{index:064x}"), "timeStamp": "0x1",
                        "topics": [event, word(OWNER), word(third), fourth]})
                };
                let mut rows = vec![
                    log(1, TOKEN, APPROVAL_TOPIC, UNLIMITED, Value::Null),
                    log(2, TOKEN, APPROVAL_TOPIC, SPENT, Value::Null),
                    log(3, COLLECTION, APPROVAL_TOPIC, OPERATOR, json!(word("7"))),
                    log(4, TOKEN, APPROVAL_TOPIC, UNLIMITED, Value::Null),
                    log(5, COLLECTION, APPROVAL_FOR_ALL_TOPIC, OPERATOR, Value::Null),
                    log(
                        6,
                        PERMIT2,
                        PERMIT2_APPROVAL_TOPIC,
                        TOKEN,
                        json!(word(SPENT)),
                    ),
                    log(
                        7,
                        PERMIT2,
                        PERMIT2_APPROVAL_TOPIC,
                        TOKEN,
                        json!(word(OPERATOR)),
                    ),
                    log(8, COLLECTION, APPROVAL_TOPIC, OPERATOR, json!(word("8"))),
                ];
                rows.retain(|row| row["topics"][0] == query["topic0"].as_str());
                return ResponseTemplate::new(200)
                    .set_body_json(json!({"status": "1", "message": "OK", "result": rows}));
            }
            let mut state = state.lock().unwrap();
            let mut answer = |call: &Value| {
                let result = match call["method"].as_str().unwrap_or_default() {
                    "eth_call" => {
                        let data = call["params"][0]["data"].as_str().unwrap_or_default();
                        let to = call["params"][0]["to"].as_str().unwrap_or_default();
                        match &data[2..10] {
                            // allowance(owner, spender)
                            "dd62ed3e"
                                if data.ends_with(&UNLIMITED[2..])
                                    && state.unlimited_read_failures > 0 =>
                            {
                                state.unlimited_read_failures -= 1;
                                Value::Null
                            }
                            "dd62ed3e" if data.ends_with(&UNLIMITED[2..]) => {
                                json!(word(&"f".repeat(64)))
                            }
                            "dd62ed3e" => json!(word("0")),
                            // Permit2's allowance(owner, token, spender): an
                            // amount, an expiration and a nonce.
                            "927da105" => {
                                assert_eq!(to, PERMIT2);
                                let expiration = if data.ends_with(&SPENT[2..]) {
                                    NOW - 1
                                } else {
                                    NOW
                                };
                                json!(format!("0x{:064x}{expiration:064x}{:064x}", 5_000_000, 3))
                            }
                            // isApprovedForAll(owner, operator)
                            "e985e9c5" => json!(word(if to == COLLECTION { "1" } else { "0" })),
                            // getApproved(tokenId) and ownerOf(tokenId)
                            "081812fc" if data.ends_with('7') => json!(word(OPERATOR)),
                            "081812fc" => json!(word("0")),
                            "6352211e" if data.ends_with('7') => json!(word(OWNER)),
                            "6352211e" => json!(word(SPENT)),
                            "313ce567" => json!(word("12")),
                            "95d89b41" if to == COLLECTION => json!(abi_string("NFT")),
                            "95d89b41" => json!(abi_string("TKA")),
                            "01ffc9a7" => json!(word("0")),
                            // ENS: the registry's resolver, the reverse
                            // record's name, and the name's address.
                            "0178b8bf" => json!(word(RESOLVER)),
                            "691f3431" if to == RESOLVER => json!(abi_string("spectra.eth")),
                            "3b3b57de" if to == RESOLVER => json!(word(&state.ens_address)),
                            _ => Value::Null,
                        }
                    }
                    "eth_sendRawTransaction" => {
                        use sha3::Digest;
                        let raw = call["params"][0].as_str().unwrap_or_default().to_string();
                        let bytes = hex::decode(raw.trim_start_matches("0x")).unwrap();
                        state.submitted.push(raw);
                        json!(format!("0x{}", hex::encode(sha3::Keccak256::digest(bytes))))
                    }
                    "eth_chainId" => json!("0x1"),
                    "eth_getBalance" => json!(format!("0x{:x}", 10u128.pow(19))),
                    "eth_getCode" => json!("0x"),
                    "eth_getTransactionCount" => json!("0x3"),
                    "eth_estimateGas" => json!("0xb000"),
                    "eth_gasPrice" => json!("0xb2d05e00"),
                    "eth_blockNumber" => json!("0x20"),
                    "eth_getBlockByNumber" => json!({"timestamp": format!("0x{NOW:x}")}),
                    "eth_feeHistory" => {
                        json!({"baseFeePerGas": ["0x3b9aca00"], "reward": [["0x77359400"]]})
                    }
                    _ => Value::Null,
                };
                if result.is_null() {
                    json!({"jsonrpc": "2.0", "id": call["id"],
                        "error": {"code": -32601, "message": "unexpected call"}})
                } else {
                    json!({"jsonrpc": "2.0", "id": call["id"], "result": result})
                }
            };
            let body: Value = request.body_json().unwrap();
            ResponseTemplate::new(200).set_body_json(match &body {
                Value::Array(calls) => Value::Array(calls.iter().map(&mut answer).collect()),
                call => answer(call),
            })
        })
        .mount(&server)
        .await;
    server
}

/// An allowance read that fails is asked again; one that fails again leaves
/// its approval unshown and the list incomplete, since that approval may
/// stand unlimited.
#[tokio::test]
async fn a_failed_allowance_read_leaves_the_list_incomplete() {
    use crate::derivation::setup::{WalletSetupMethod, tests::fixture};
    use crate::store::state::{AppSettingUpdate, StateCommand};
    let state = Arc::new(std::sync::Mutex::new(Approvals::default()));
    let server = approvals_node(state.clone()).await;
    let service = WalletService::serving(vec![ChainEndpoints {
        capabilities: EndpointCapability::ALL.to_vec(),
        chain_id: Chain::Ethereum,
        endpoints: vec![format!("{}/rpc", server.uri())],
    }])
    .unwrap();
    service.set_secret_store(Arc::new(
        crate::secrets::backends::InMemorySecretStore::new(),
    ));
    let database = crate::test_support::temp_path("approvals-unread.sqlite");
    service.opened(database.string()).await.unwrap();
    let approver = service
        .import_wallets(fixture(Chain::Ethereum, WalletSetupMethod::ImportPhrase))
        .await
        .unwrap()
        .wallets
        .remove(0);
    service
        .apply_state_command(StateCommand::SetAppSetting {
            update: AppSettingUpdate::AddCustomEndpoint {
                capabilities: vec![EndpointCapability::History],
                chain_id: Chain::Ethereum,
                api: crate::api::endpoint::EndpointApi::Blockscout,
                endpoint: format!("{}/scout", server.uri()),
            },
        })
        .await
        .unwrap();
    let read = |failures| {
        state.lock().unwrap().unlimited_read_failures = failures;
        service.wallet_token_approvals(approver.id.clone())
    };

    let once = read(1).await.unwrap();
    assert!(once.complete);
    assert_eq!(
        once.approvals
            .iter()
            .map(|a| (a.spender.as_str(), a.unlimited))
            .collect::<Vec<_>>(),
        [
            (UNLIMITED, true),
            (OPERATOR, false),
            (OPERATOR, true),
            (OPERATOR, false)
        ]
    );

    let twice = read(2).await.unwrap();
    assert!(!twice.complete);
    assert!(twice.approvals.iter().all(|a| a.spender != UNLIMITED));
}

/// The wallet's approvals are its logged ones that a live read of the
/// contract keeping each says still stand: a spent one, one of an NFT the
/// wallet gave away and a lapsed Permit2 allowance are left out, and a network
/// with no indexer is refused rather than answered with none. A revocation of
/// one that no longer stands is refused; one that stands is built on that
/// contract, priced from the node's fee history, signed and broadcast as a
/// send, and recorded as the revocation of its token. The ENS name shows only
/// while it resolves back to the wallet.
#[tokio::test]
async fn standing_approvals_are_found_revoked_and_named() {
    use crate::derivation::setup::{WalletSetupMethod, tests::fixture};
    use crate::store::state::{AppSettingUpdate, StateCommand};
    let state = Arc::new(std::sync::Mutex::new(Approvals {
        ens_address: OWNER.into(),
        ..Default::default()
    }));
    let server = approvals_node(state.clone()).await;
    let rpc = format!("{}/rpc", server.uri());
    let endpoints = |chain_id| ChainEndpoints {
        capabilities: EndpointCapability::ALL.to_vec(),
        chain_id,
        endpoints: vec![rpc.clone()],
    };
    let service =
        WalletService::serving(vec![endpoints(Chain::Ethereum), endpoints(Chain::BnbChain)])
            .unwrap();
    service.set_secret_store(Arc::new(
        crate::secrets::backends::InMemorySecretStore::new(),
    ));
    let database = crate::test_support::temp_path("approvals.sqlite");
    service.opened(database.string()).await.unwrap();
    let set = |update| StateCommand::SetAppSetting { update };
    let import = |chain| service.import_wallets(fixture(chain, WalletSetupMethod::ImportPhrase));
    let approver = import(Chain::Ethereum).await.unwrap().wallets.remove(0);
    assert_eq!(approver.address.as_deref(), Some(OWNER));
    let unindexed = import(Chain::BnbChain).await.unwrap().wallets.remove(0);
    let refused = service
        .wallet_token_approvals(unindexed.id.clone())
        .await
        .unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("needs an address indexer to find token approvals"),
        "{refused}"
    );
    service
        .apply_state_command(set(AppSettingUpdate::AddCustomEndpoint {
            capabilities: vec![EndpointCapability::History],
            chain_id: Chain::Ethereum,
            api: crate::api::endpoint::EndpointApi::Blockscout,
            endpoint: format!("{}/scout", server.uri()),
        }))
        .await
        .unwrap();

    let approvals = service
        .wallet_token_approvals(approver.id.clone())
        .await
        .unwrap();
    assert!(approvals.complete);
    let found: Vec<_> = approvals
        .approvals
        .iter()
        .map(|a| {
            (
                a.kind.clone(),
                a.token.as_str(),
                a.spender.as_str(),
                a.symbol.as_str(),
                a.unlimited,
                a.expires_at,
            )
        })
        .collect();
    let nft = |id: &str| ApprovalKind::Nft {
        token_id: id.into(),
    };
    assert_eq!(
        found,
        [
            (ApprovalKind::Allowance, TOKEN, UNLIMITED, "TKA", true, None),
            (
                ApprovalKind::Permit2,
                TOKEN,
                OPERATOR,
                "TKA",
                false,
                Some(NOW)
            ),
            (
                ApprovalKind::Operator,
                COLLECTION,
                OPERATOR,
                "NFT",
                true,
                None
            ),
            (nft("7"), COLLECTION, OPERATOR, "NFT", false, None),
        ]
    );
    // 5,000,000 units of a token of 18 places, and no amount for an operator
    // or one NFT.
    assert_eq!(
        [1, 2, 3].map(|index| approvals.approvals[index].allowance.as_deref()),
        [Some("0.000000000005"), None, None]
    );

    for (kind, token, spender) in [
        (ApprovalKind::Allowance, TOKEN, SPENT),
        (ApprovalKind::Permit2, TOKEN, SPENT),
        (nft("8"), COLLECTION, OPERATOR),
    ] {
        let spent = service
            .build_approval_revocation(approver.id.clone(), token.into(), spender.into(), kind)
            .await
            .unwrap_err();
        assert_eq!(
            spent.to_string(),
            "Nothing to revoke: this approval no longer stands."
        );
    }
    // Permit2's is revoked on Permit2, and one NFT's and an operator's on
    // their collection.
    for (kind, token, contract) in [
        (ApprovalKind::Permit2, TOKEN, PERMIT2),
        (nft("7"), COLLECTION, COLLECTION),
        (ApprovalKind::Operator, COLLECTION, COLLECTION),
    ] {
        let built = service
            .build_approval_revocation(
                approver.id.clone(),
                token.into(),
                OPERATOR.into(),
                kind.clone(),
            )
            .await
            .unwrap();
        let PreparedPayload::Evm(call) = service.prepared_payload(&built).await else {
            panic!("an EVM call: {:?}", built.prepared_fields);
        };
        assert_eq!(
            (built.asset.as_str(), built.recipient.as_str()),
            (token, contract)
        );
        assert_eq!((call.to.as_str(), call.value_wei), (contract, 0));
        assert_eq!(call.data, kind.revocation_call(token, OPERATOR).unwrap());
    }
    let built = service
        .build_approval_revocation(
            approver.id.clone(),
            TOKEN.into(),
            UNLIMITED.into(),
            ApprovalKind::Allowance,
        )
        .await
        .unwrap();
    assert_eq!(
        built.operation,
        Some(WalletOperation::RevokeApproval {
            token: TOKEN.into(),
            spender: UNLIMITED.into(),
            approval: ApprovalKind::Allowance,
        })
    );
    // 0xb000 gas and Ethereum's 20% margin, 54068, at twice the 1 gwei base
    // fee plus the 2 gwei tip: the most the call can cost.
    let fee = built.review.network_fee.clone().unwrap();
    assert_eq!(
        (fee.amount.as_str(), fee.bound),
        ("0.000216272", crate::send::stages::FeeBound::AtMost)
    );
    let PreparedPayload::Evm(call) = service.prepared_payload(&built).await else {
        panic!("an EVM call: {:?}", built.prepared_fields);
    };
    assert_eq!((call.to.as_str(), call.value_wei), (TOKEN, 0));
    assert_eq!(
        call.data,
        ApprovalKind::Allowance
            .revocation_call(TOKEN, UNLIMITED)
            .unwrap()
    );

    let signed = service
        .sign_send(built.id.clone(), built.review_digest.clone(), None, None)
        .await
        .unwrap();
    service
        .broadcast_send(signed.id.clone(), vec![rpc.clone()])
        .await
        .unwrap();
    assert_eq!(
        state.lock().unwrap().submitted,
        [signed.signed_payload.clone().unwrap()]
    );
    let records = service.transactions().await.unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(
        records[0].kind,
        crate::store::wallet_domain::TransactionKind::RevokeApproval
    );
    assert_eq!(
        (records[0].symbol.as_str(), records[0].deployment_id.clone()),
        (
            TOKEN,
            crate::catalog::tokens::deployment_id_for(Chain::Ethereum, Some(TOKEN))
        )
    );

    assert_eq!(
        service.wallet_ens_name(approver.id.clone()).await.unwrap(),
        Some("spectra.eth".into())
    );
    state.lock().unwrap().ens_address = format!("0x{}", "55".repeat(20));
    assert_eq!(service.wallet_ens_name(approver.id).await.unwrap(), None);
}
