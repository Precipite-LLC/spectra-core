//! A real expired TON signature stays resolvable after a lost submission reply.
use super::*;
use crate::store::wallet_domain::TransactionStatus;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

fn replace_strings(value: &mut Value, replacements: &[(String, String)]) {
    match value {
        Value::String(text) => {
            if let Some((_, replacement)) = replacements.iter().find(|(source, _)| source == text) {
                *text = replacement.clone();
            }
        }
        Value::Array(values) => values
            .iter_mut()
            .for_each(|value| replace_strings(value, replacements)),
        Value::Object(values) => values
            .values_mut()
            .for_each(|value| replace_strings(value, replacements)),
        _ => {}
    }
}

/// The indexer's committed trace of the message `hash`, sent by the wallet
/// `owner` to `recipient`, applied or aborted.
fn trace_of(owner: &str, recipient: &str, hash: &str, applied: bool) -> Value {
    let mut trace: Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/ton-status-v3.json")).unwrap();
    let action = &trace["traces"][0]["actions"][0]["details"];
    let replacements = vec![
        (action["sender"].as_str().unwrap().into(), owner.into()),
        (
            action["sender_jetton_wallet"].as_str().unwrap().into(),
            recipient.into(),
        ),
        (
            trace["traces"][0]["external_hash"].as_str().unwrap().into(),
            hash.into(),
        ),
    ];
    replace_strings(&mut trace, &replacements);
    if !applied {
        let root = trace["traces"][0]["trace"]["tx_hash"]
            .as_str()
            .unwrap()
            .to_string();
        trace["traces"][0]["transactions"][root]["description"]["aborted"] = json!(true);
    }
    trace
}

/// A wallet account's data as its contract keeps it, at `seqno`.
fn wallet_data(version: crate::derivation::ton::TonWalletVersion, seqno: u32) -> Vec<u8> {
    let mut data = crate::derivation::ton_cell::Cell::default();
    if version == crate::derivation::ton::TonWalletVersion::W5 {
        data.uint(1, 1).unwrap();
    }
    data.uint(u64::from(seqno), 32)
        .unwrap()
        .uint(u64::from(version.wallet_id(Chain::Ton).unwrap()), 32)
        .unwrap()
        .bytes(&[7; 32])
        .unwrap()
        .uint(0, 1)
        .unwrap();
    data.to_boc().unwrap()
}

/// The seqno is read where each contract keeps it, 0 before deployment,
/// and from nothing else.
#[test]
fn a_wallets_seqno_is_read_from_its_data() {
    use crate::api::toncenter_v2::TonAccountState;
    use crate::derivation::ton::TonWalletVersion;
    let read = |state: &str, data: Vec<u8>| {
        wallet_seqno(&TonAccountState {
            state: state.into(),
            nanotons: 1,
            code: Vec::new(),
            data,
        })
    };
    for version in TonWalletVersion::ALL {
        for seqno in [0, 7, u32::MAX] {
            assert_eq!(read("active", wallet_data(version, seqno)), Ok(seqno));
        }
    }
    assert_eq!(read("uninitialized", Vec::new()), Ok(0));
    assert!(read("frozen", wallet_data(TonWalletVersion::W5, 7)).is_err());
    assert!(read("active", Vec::new()).is_err());
    let mut other = crate::derivation::ton_cell::Cell::default();
    other.uint(7, 32).unwrap();
    assert!(read("active", other.to_boc().unwrap()).is_err());
}

/// A transfer no status read finds closes as failed for its expiry once its
/// `valid_until` is a minute behind this device's clock and behind the
/// block a node's state of the wallet is of, the wallet's seqno there still
/// the transfer's. Not before, and not while the seqno has moved on. The
/// store that closes it is one moved to another device.
#[tokio::test]
async fn a_transfer_closes_as_expired_only_on_the_whole_proof() {
    use crate::derivation::ton::TonWalletVersion;
    use crate::service::send_stage_support::{Secret, Wallet, node_at};
    use crate::store::persistence_models::TransactionFailure;
    use std::sync::Mutex;
    /// The wallet's seqno and the time of the block it is read at.
    struct Ledger {
        seqno: u32,
        time: u64,
    }
    let chain = Chain::Ton;
    let recipient = format!("0:{}", "33".repeat(32));
    let ledger = Arc::new(Mutex::new(Ledger {
        seqno: 7,
        time: u64::MAX,
    }));
    let held = ledger.clone();
    let server = node_at(move |url, body| {
        let ledger = held.lock().unwrap();
        Some(match url.path() {
            "/getMasterchainInfo" => {
                let (root, file) = chain.ton_zero_state().unwrap();
                json!({"ok": true, "result": {"init": {"workchain": -1, "seqno": 0,
                    "root_hash": root, "file_hash": file}}})
            }
            "/v3/masterchainInfo" => {
                let (id, root, file) = chain.ton_first_block().unwrap();
                json!({"first": {"workchain": -1, "shard": "8000000000000000", "seqno": 1,
                    "global_id": id, "root_hash": root, "file_hash": file}})
            }
            "/getAddressBalance" => json!({"ok": true, "result": "1000000000"}),
            "/getAddressInformation" => json!({"ok": true, "result": {
                "state": "active", "balance": "1000000000", "code": "",
                "data": STANDARD.encode(wallet_data(TonWalletVersion::W5, ledger.seqno)),
                "sync_utime": ledger.time,
            }}),
            "/runGetMethod" => json!({"ok": true, "result": {"exit_code": 0,
                "stack": [["num", format!("0x{:x}", ledger.seqno)]]}}),
            "/v3/traces" => json!({"traces": []}),
            "/sendBocReturnHash" => {
                let raw = STANDARD.decode(body["boc"].as_str().unwrap()).unwrap();
                let hash = crate::derivation::ton::boc_root_hash(&raw).unwrap();
                json!({"ok": true, "result": {"hash": STANDARD.encode(hash)}})
            }
            other => panic!("unexpected TON request {other}"),
        })
    })
    .await;
    let wallet = Wallet::import(chain, &server.uri(), Secret::Key(&"01".repeat(32))).await;
    wallet
        .add_endpoint("toncenter-v3", &format!("{}/v3", server.uri()))
        .await;
    let built = wallet
        .build(wallet.request(&recipient, "0.05"))
        .await
        .unwrap();
    let signed = wallet.sign(&built).await.unwrap();
    wallet.broadcast(&signed).await.unwrap();
    let service = &wallet.service;
    // The transfer as if its expiry had been `seconds` ago.
    let expired = |seconds: u32| {
        let id = signed.id.clone();
        async move {
            let mut stored = service.load_send_artifact(id).await.unwrap();
            let at = crate::store::now_unix() as u32 - seconds;
            let PreparedPayload::Ton { valid_until, .. } = &mut stored.prepared else {
                panic!("not a TON transfer");
            };
            *valid_until = at;
            stored.view.review_digest = stored.digest().unwrap();
            stored.view.revision += 1;
            service.save_send_artifact(&stored, &[]).await.unwrap();
            u64::from(at)
        }
    };
    let poll = || async {
        for tracker in service.status_trackers.write().await.values_mut() {
            tracker.next_check_at_unix = 0.0;
        }
        service.poll_pending_transactions(chain).await.unwrap()
    };
    let record = || async {
        service
            .transaction(built.id.clone())
            .await
            .unwrap()
            .unwrap()
    };
    // Not a minute past on this device's clock, whatever the node says.
    expired(50).await;
    assert!(poll().await.is_empty());
    assert_eq!(record().await.status, TransactionStatus::Pending);
    let expiry = expired(600).await;
    wallet.move_to_another_device();
    for (seqno, time) in [(7, expiry + 59), (8, expiry + 60)] {
        *ledger.lock().unwrap() = Ledger { seqno, time };
        assert!(poll().await.is_empty(), "{seqno} {time}");
        assert_eq!(record().await.status, TransactionStatus::Pending);
    }
    *ledger.lock().unwrap() = Ledger {
        seqno: 7,
        time: expiry + 60,
    };
    assert_eq!(poll().await.len(), 1);
    let closed = record().await;
    assert_eq!(closed.status, TransactionStatus::Failed);
    assert_eq!(closed.failure_reason, Some(TransactionFailure::Expired));
}

/// A send that pays a scanned code is over when the code is: its message
/// says so where the code ends before core's own lifetime, and past it the
/// send is neither built nor signed.
#[tokio::test]
async fn a_send_ends_with_the_code_it_pays() {
    use crate::service::send_stage_support::{Secret, Wallet, node_at};
    let chain = Chain::Ton;
    let server = node_at(move |url, _| {
        Some(match url.path() {
            "/getMasterchainInfo" => {
                let (root, file) = chain.ton_zero_state().unwrap();
                json!({"ok": true, "result": {"init": {"workchain": -1, "seqno": 0,
                    "root_hash": root, "file_hash": file}}})
            }
            "/getAddressBalance" => json!({"ok": true, "result": "1000000000"}),
            "/getAddressInformation" => json!({"ok": true, "result": {"state": "active"}}),
            "/runGetMethod" => json!({"ok": true, "result": {"exit_code": 0,
                "stack": [["num", "0x7"]]}}),
            other => panic!("unexpected TON request {other}"),
        })
    })
    .await;
    let wallet = Wallet::import(chain, &server.uri(), Secret::Key(&"01".repeat(32))).await;
    let build = |expires_at: u64| {
        wallet.build(crate::send::SendExecutionRequest {
            expires_at: Some(expires_at),
            references: Vec::new(),
            ..wallet.request(&format!("0:{}", "33".repeat(32)), "0.05")
        })
    };
    let now = crate::store::now_unix() as u64;
    let error = build(now).await.unwrap_err().to_string();
    assert!(error.contains("expired"), "{error}");
    let valid_until = |details: Value| details["Ton"]["valid_until"].as_u64().unwrap();
    let distant = build(now + 3_600).await.unwrap();
    assert!(valid_until(wallet.service.prepared_json(&distant).await) <= now + 120);
    let sooner = build(now + 40).await.unwrap();
    assert_eq!(
        valid_until(wallet.service.prepared_json(&sooner).await),
        now + 40
    );

    // The same send, its code since expired.
    let mut stored = wallet
        .service
        .load_send_artifact(sooner.id.clone())
        .await
        .unwrap();
    let PreparedPayload::Ton { valid_until, .. } = &mut stored.prepared else {
        panic!("not a TON transfer");
    };
    *valid_until = now as u32;
    stored.request.expires_at = Some(now);
    stored.view.review_digest = stored.digest().unwrap();
    stored.view.revision += 1;
    wallet
        .service
        .save_send_artifact(&stored, &[])
        .await
        .unwrap();
    let error = wallet.sign(&stored.view).await.unwrap_err().to_string();
    assert!(error.contains("scanned code has expired"), "{error}");
}

#[tokio::test]
async fn ton_prepared_expiry_matches_the_signed_deployment_and_active_wallet_message() {
    use crate::derivation::ton::TonWalletVersion;
    for (version, seqno) in TonWalletVersion::ALL
        .into_iter()
        .flat_map(|version| [(version, 0), (version, 7)])
    {
        let chain = Chain::Ton;
        let public = ed25519_dalek::SigningKey::from_bytes(&[1; 32])
            .verifying_key()
            .to_bytes();
        let sender = version.address(&public, chain).unwrap();
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(move |request: &Request| {
                let response = match request.url.path() {
                    "/getMasterchainInfo" => {
                        let (root, file) = chain.ton_zero_state().unwrap();
                        json!({"ok":true,"result":{"init":{"workchain":-1,"seqno":0,"root_hash":root,"file_hash":file}}})
                    }
                    "/getAddressBalance" => json!({"ok":true,"result":"1000000000"}),
                    "/getAddressInformation" => {
                        json!({"ok":true,"result":{"state":if seqno == 0 {"uninitialized"} else {"active"}}})
                    }
                    "/runGetMethod" => {
                        json!({"ok":true,"result":{"exit_code":0,"stack":[["num",format!("0x{seqno:x}")]]}})
                    }
                    other => panic!("Build and sign must never broadcast: {other}"),
                };
                ResponseTemplate::new(200).set_body_json(response)
            })
            .mount(&server)
            .await;
        let service = WalletService::serving(vec![ChainEndpoints {
            chain_id: chain,
            capabilities: EndpointCapability::ALL.to_vec(),
            endpoints: vec![server.uri()],
        }])
        .unwrap();
        let secrets = Arc::new(crate::secrets::backends::InMemorySecretStore::new());
        service.set_secret_store(secrets.clone());
        let database = crate::test_support::temp_path("ton-expiry.sqlite");
        service.opened(database.string()).await.unwrap();
        service
            .upsert_wallet(crate::store::state::WalletState::single_address(
                "w", "TON", chain, &sender, None, false,
            ))
            .await
            .unwrap();
        crate::secrets::wallet::store_private_key(&*secrets, "w", &hex::encode([1; 32]), None)
            .unwrap();
        let artifact = service
            .build_send(crate::send::SendExecutionRequest {
                chain_id: chain,
                wallet_id: "w".into(),
                to_address: format!("0:{}", "33".repeat(32)),
                amount_str: "0.05".into(),
                contract_address: None,
                token_standard: None,
                token_decimals: None,
                fee_rate_svb: None,
                fee_sat: None,
                gas_budget: None,
                fee_amount: None,
                evm_overrides: None,
                memo: None,
                coins: Vec::new(),
                additional_payments: Vec::new(),
                fee_priority: None,
                expires_at: None,
                references: Vec::new(),
            })
            .await
            .unwrap();
        let details = service.prepared_json(&artifact).await;
        let declared = details["Ton"]["valid_until"].as_u64().unwrap() as u32;
        // A wallet's first message expires like any other: one with the
        // all-ones expiry could be delivered for as long as the wallet had
        // sent nothing.
        assert!(
            (crate::store::now_unix() as u32 + 30..=crate::store::now_unix() as u32 + 60)
                .contains(&declared),
            "seqno {seqno}: {declared}"
        );
        let signed = service
            .sign_send(artifact.id, artifact.review_digest, None, None)
            .await
            .unwrap();
        let boc = STANDARD
            .decode(signed.signed_payload.as_ref().unwrap())
            .unwrap();
        // Independently read the emitted BOC's signed body, including its
        // expiry bytes; comparing two calls to the builder could hide an override.
        assert_eq!(&boc[..6], &[0xb5, 0xee, 0x9c, 0x72, 2, 4]);
        let count = u16::from_be_bytes(boc[6..8].try_into().unwrap());
        let mut offset = 18;
        let mut cells = Vec::new();
        for _ in 0..count {
            let refs = usize::from(boc[offset] & 7);
            let length = usize::from(boc[offset + 1]).div_ceil(2);
            let start = offset + 2;
            let data = &boc[start..start + length];
            let children: Vec<_> = boc[start + length..start + length + refs * 2]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|bytes| usize::from(u16::from_be_bytes(*bytes)))
                .collect();
            cells.push((data, children));
            offset = start + length + refs * 2;
        }
        let body = cells[*cells[0].1.last().unwrap()].0;
        let word = |at: usize| u32::from_be_bytes(body[at..at + 4].try_into().unwrap());
        // The wallet's own layout: v4R2 signs in front of its wallet id; W5
        // opens with the signed-external opcode and signs at the tail.
        let expiry_at = match version {
            TonWalletVersion::V4R2 => 68,
            TonWalletVersion::W5 => {
                assert_eq!(word(0), 0x7369_676e);
                assert_eq!(word(4), version.wallet_id(chain).unwrap());
                8
            }
        };
        assert_eq!(word(expiry_at), declared, "{version:?}");
        assert_eq!(word(expiry_at + 4), seqno, "{version:?}");
    }
}

#[tokio::test]
async fn expired_uncertain_submission_queries_execution_before_refusing_rebroadcast() {
    for status in ["pending", "confirmed", "failed"] {
        let chain = Chain::Ton;
        let public = ed25519_dalek::SigningKey::from_bytes(&[1; 32])
            .verifying_key()
            .to_bytes();
        let version = crate::derivation::ton::TonWalletVersion::default();
        let sender = version.address(&public, chain).unwrap();
        let parsed = crate::derivation::ton::parse_ton_address(&sender).unwrap();
        let owner_raw = format!("{}:{}", parsed.workchain, hex::encode(parsed.account_id));
        let recipient = format!("0:{}", "33".repeat(32));
        let expiry = crate::store::now_unix() as u32 - 60;
        let raw = crate::send::ton::build_transfer_for_address(
            &crate::send::ton::TonSigner {
                version,
                chain,
                private_key: &[1; 32],
                public_key: &public,
            },
            crate::derivation::ton::parse_ton_address(&recipient).unwrap(),
            50_000_000,
            7,
            None,
            expiry,
            3,
        )
        .unwrap();
        let hash = STANDARD.encode(crate::derivation::ton::boc_root_hash(&raw).unwrap());
        let payload = crate::send::payload::SignedPayload::Base64(STANDARD.encode(&raw));
        let trace = match status {
            "pending" => json!({"traces":[]}),
            _ => trace_of(&owner_raw, &recipient, &hash, status == "confirmed"),
        };
        let server = MockServer::start().await;
        Mock::given(any()).respond_with(move |request: &Request| {
            let response = match request.url.path() {
                "/getMasterchainInfo" => { let (root,file)=chain.ton_zero_state().unwrap(); json!({"ok":true,"result":{"init":{"workchain":-1,"seqno":0,"root_hash":root,"file_hash":file}}}) },
                "/v3/masterchainInfo" => { let (id,root,file)=chain.ton_first_block().unwrap(); json!({"first":{"workchain":-1,"shard":"8000000000000000","seqno":1,"global_id":id,"root_hash":root,"file_hash":file}}) },
                "/v3/traces" => trace.clone(),
                other => panic!("Expired recovery must never submit or read fresh funds: {other}"),
            };
            ResponseTemplate::new(200).set_body_json(response)
        }).mount(&server).await;
        let service = WalletService::serving(vec![ChainEndpoints {
            chain_id: chain,
            capabilities: EndpointCapability::ALL.to_vec(),
            endpoints: vec![server.uri()],
        }])
        .unwrap();
        let path = crate::test_support::temp_path("ton-expired-recovery.sqlite");
        service.opened(path.to_string_lossy().into()).await.unwrap();
        service
            .upsert_wallet(crate::store::state::WalletState::single_address(
                "w", "TON", chain, &sender, None, false,
            ))
            .await
            .unwrap();
        service
            .apply_state_command(crate::store::state::StateCommand::SetAppSetting {
                update: crate::store::state::AppSettingUpdate::AddCustomEndpoint {
                    chain_id: chain,
                    api: crate::api::endpoint::EndpointApi::ToncenterV3,
                    endpoint: format!("{}/v3", server.uri()),
                    capabilities: vec![EndpointCapability::Verification],
                },
            })
            .await
            .unwrap();
        let request = crate::send::SendExecutionRequest {
            chain_id: chain,
            wallet_id: "w".into(),
            to_address: recipient.clone(),
            amount_str: "0.05".into(),
            contract_address: None,
            token_standard: None,
            token_decimals: None,
            fee_rate_svb: None,
            fee_sat: None,
            gas_budget: None,
            fee_amount: Some("0.007".into()),
            evm_overrides: None,
            memo: None,
            coins: Vec::new(),
            additional_payments: Vec::new(),
            fee_priority: None,
            expires_at: None,
            references: Vec::new(),
        };
        let prepared = PreparedPayload::Ton {
            seqno: 7,
            amount: 50_000_000,
            valid_until: expiry,
            jetton: None,
        };
        let id = crate::store::new_id();
        let mut stored = StoredSend {
            view: SendArtifact {
                id: id.clone(),
                revision: 0,
                stage: SendStage::Signed,
                wallet_id: "w".into(),
                chain_id: chain,
                sender: sender.clone(),
                recipient,
                amount: "0.05".into(),
                asset: chain.coin_symbol().into(),
                symbol: chain.coin_symbol().into(),
                staking: None,
                operation: None,
                created_at: f64::from(expiry) - 60.0,
                review_digest: String::new(),
                review: SendArtifactReview {
                    network_fee: Some(NetworkFee::of_units(chain, 7_000_000, FeeBound::Estimate)),
                    ..SendArtifactReview::default()
                },
                prepared_fields: crate::send::prepared_fields::prepared_fields(&prepared).unwrap(),
                signing_payload_hex: String::new(),
                signed_payload: Some(payload.to_string()),
                transaction_hash: Some(hash.clone()),
                attempts: vec![BroadcastAttempt {
                    endpoint: server.uri(),
                    attempted_at: f64::from(expiry) - 30.0,
                    outcome: SubmissionOutcome::Uncertain,
                    transaction_hash: None,
                    detail: "Response lost".into(),
                }],
                selected_endpoints: vec![server.uri()],
                memo: None,
                additional_payments: Vec::new(),
            },
            request: request.clone(),
            prepared,
            submission: Some(crate::send::payload::PreparedSubmission {
                payload,
                transaction_hash: Some(hash.clone()),
                nonce: Some(7),
            }),
            icp_staking_receipts: vec![],
        };
        stored.view.review_digest = stored.digest().unwrap();
        service.save_send_artifact(&stored, &[]).await.unwrap();
        let mut record = service
            .begin_send_record(chain, &request, &sender)
            .await
            .unwrap();
        record.id = id.clone();
        record.transaction_hash = Some(hash);
        record.nonce = Some(7);
        service.save_send_record(record).await.unwrap();
        let error = service
            .broadcast_send(id.clone(), vec![server.uri()])
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains(if status == "pending" {
                "expired"
            } else if status == "confirmed" {
                "already confirmed"
            } else {
                "execution failed"
            }),
            "{status}: {error}"
        );
        let record = service
            .fetch_all_history_records()
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.id == id)
            .unwrap();
        assert_eq!(
            record.status,
            match status {
                "pending" => TransactionStatus::Pending,
                "confirmed" => TransactionStatus::Confirmed,
                _ => TransactionStatus::Failed,
            }
        );
        assert_eq!(
            service
                .load_send_artifact(id)
                .await
                .unwrap()
                .view
                .signed_payload,
            stored.view.signed_payload
        );
        let requests = server.received_requests().await.unwrap();
        assert!(
            requests
                .iter()
                .any(|request| request.url.path() == "/v3/traces")
        );
        assert!(requests.iter().all(|request| request.method == "GET"));
    }
}
