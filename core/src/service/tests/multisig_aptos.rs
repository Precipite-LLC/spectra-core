//! An Aptos MultiKey account watched from its policy (`aptos-multikey.json`):
//! the sequence a session takes, and the account read again before a
//! signature and a submission.

use super::*;
use crate::secrets::backends::InMemorySecretStore;
use crate::secrets::wallet::store_seed_phrase;
use crate::service::multisig::record_tests::poll;
use crate::store::wallet_domain::TransactionStatus;
use serde_json::Value;
use std::sync::Mutex;
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

const CHAIN: Chain = Chain::AptosTestnet;

fn fixture() -> Value {
    serde_json::from_str(include_str!("../../../tests/fixtures/aptos-multikey.json")).unwrap()
}

/// What the loopback node holds: the account's sequence and authentication
/// key, what it has of every token and the decimals each states, its gas unit price, what a simulation of a transfer uses and
/// whether it executes, every request made, as `METHOD path`, every
/// simulation asked for, as its BCS, the hash a submission is accepted as,
/// unanswered without one, the hash and success of the transaction it
/// committed, and its ledger's time.
struct Node {
    sequence: u64,
    key: String,
    tokens: u64,
    decimals: u8,
    gas_price: u64,
    gas_used: u64,
    executes: bool,
    requests: Vec<String>,
    simulations: Vec<Vec<u8>>,
    accepted: Option<String>,
    committed: Option<(String, bool)>,
    ledger_micros: u64,
}

async fn node() -> (MockServer, Arc<Mutex<Node>>) {
    let fixture = fixture();
    let live = Arc::new(Mutex::new(Node {
        sequence: 5,
        key: fixture["multi_key"]["authentication_key"]
            .as_str()
            .unwrap()
            .into(),
        tokens: 3_000_000,
        decimals: 6,
        gas_price: 100,
        gas_used: 1_000,
        executes: true,
        requests: Vec::new(),
        simulations: Vec::new(),
        accepted: None,
        committed: None,
        ledger_micros: 0,
    }));
    let state = live.clone();
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(move |request: &Request| {
            let mut live = state.lock().unwrap();
            let path = request.url.path().to_string();
            live.requests.push(format!("{} {path}", request.method));
            let body = match path.as_str() {
                "/" => json!({"chain_id": 2, "ledger_version": "9"}),
                "/estimate_gas_price" => json!({"gas_estimate": live.gas_price}),
                "/view" => {
                    let call: Value = serde_json::from_slice(&request.body).unwrap();
                    let function = call["function"].as_str().unwrap();
                    if function.ends_with("::decimals") {
                        json!([live.decimals])
                    } else if call["type_arguments"][0] == crate::send::aptos_multikey::APT {
                        json!(["10000000000"])
                    } else {
                        json!([live.tokens.to_string()])
                    }
                }
                "/transactions/simulate" => {
                    assert_eq!(request.url.query(), None, "no estimate replaces its terms");
                    live.simulations.push(request.body.clone());
                    json!([{"success": live.executes,
                        "vm_status": if live.executes { "Executed successfully" } else { "Move abort" },
                        "gas_used": live.gas_used.to_string()}])
                }
                path if path.starts_with("/accounts/") => json!({
                    "sequence_number": live.sequence.to_string(),
                    "authentication_key": live.key}),
                "/transactions" => match &live.accepted {
                    Some(hash) => json!({"hash": hash}),
                    None => return ResponseTemplate::new(400),
                },
                path if path.starts_with("/transactions/by_hash/") => match &live.committed {
                    Some((hash, success)) if path.ends_with(hash.as_str()) => json!({"hash": hash,
                        "type": "user_transaction", "version": "1010", "success": success}),
                    _ => return ResponseTemplate::new(404),
                },
                other => panic!("unexpected {other}"),
            };
            ResponseTemplate::new(200)
                .insert_header(
                    "x-aptos-ledger-timestampusec",
                    live.ledger_micros.to_string(),
                )
                .set_body_json(body)
        })
        .mount(&server)
        .await;
    (server, live)
}

/// The transfer a session holds.
fn transfer_of(session: &MultisigSession) -> crate::send::aptos_multikey::AptosTransfer {
    let data: Value = serde_json::from_str(&session.data).unwrap();
    crate::send::aptos_multikey::decode(
        &hex::decode(
            data["transaction"]
                .as_str()
                .unwrap()
                .trim_start_matches("0x"),
        )
        .unwrap(),
    )
    .unwrap()
}

/// The fixture's 2-of-3 policy, as a wallet holds it.
fn multi_key_policy() -> String {
    json!({"signaturesRequired": 2, "publicKeys": fixture()["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|key| format!("{}-pub-0x{}", key["scheme"].as_str().unwrap(),
            key["public_key"].as_str().unwrap()))
        .collect::<Vec<_>>()})
    .to_string()
}

/// The watched account and the wallets of its two Ed25519 members.
async fn wallets(endpoint: String) -> (Arc<WalletService>, crate::test_support::TempPath) {
    let service = WalletService::serving(vec![ChainEndpoints {
        capabilities: EndpointCapability::ALL.to_vec(),
        chain_id: CHAIN,
        endpoints: vec![endpoint],
    }])
    .unwrap();
    let db = crate::test_support::temp_path("aptos-multikey.sqlite");
    service.opened(db.to_string_lossy().into()).await.unwrap();
    let secrets = Arc::new(InMemorySecretStore::new());
    service.set_secret_store(secrets.clone());
    let fixture = fixture();
    let keys = fixture["keys"].as_array().unwrap();
    let mut vault = WalletState::single_address(
        "vault",
        "Shared",
        CHAIN,
        fixture["multi_key"]["address"].as_str().unwrap(),
        None,
        true,
    );
    vault.multisig_policy = Some(multi_key_policy());
    service.upsert_wallet(vault).await.unwrap();
    for (id, key) in [("signer0", &keys[0]), ("signer1", &keys[1])] {
        let (phrase, path) = (
            key["phrase"].as_str().unwrap(),
            key["path"].as_str().unwrap(),
        );
        let address = crate::derivation::dispatch::derive_for_chain(
            CHAIN,
            phrase,
            path,
            None,
            None,
            None,
            crate::derivation::types::Wants::ADDRESS,
        )
        .unwrap()
        .address
        .unwrap();
        service
            .upsert_wallet(WalletState::single_address(
                id,
                id,
                CHAIN,
                address,
                Some(path.into()),
                false,
            ))
            .await
            .unwrap();
        store_seed_phrase(&*secrets, id, phrase, &Default::default(), None).unwrap();
    }
    (service, db)
}

fn spend() -> MultisigSpend {
    MultisigSpend {
        asset: None,
        to_address: fixture()["transaction"]["recipient"]
            .as_str()
            .unwrap()
            .into(),
        amount: "0.01".into(),
        fee_rate: None,
        expires_in_secs: None,
        memo: None,
    }
}

async fn sign(
    service: &WalletService,
    session: &MultisigSession,
    signer: &str,
) -> Result<MultisigSession, SpectraBridgeError> {
    service
        .sign_multisig(
            session.id.clone(),
            session.review_digest.clone(),
            Some(signer.into()),
            None,
        )
        .await
}

#[tokio::test]
async fn a_session_takes_the_accounts_next_sequence_and_an_hour_to_expire() {
    let (server, live) = node().await;
    let (service, _database) = wallets(server.uri()).await;
    let created = service
        .create_multisig("vault".into(), spend())
        .await
        .unwrap();
    assert_eq!(created.scheme, MultisigScheme::AptosMultiKey);
    assert_eq!(created.sequence.as_deref(), Some("5"));
    assert_eq!(created.threshold, 2);
    let now = crate::store::now_unix() as u64;
    let expires = created.expires_at.unwrap();
    assert!((now + 3_590..=now + 3_600).contains(&expires), "{expires}");
    live.lock().unwrap().sequence = 9;
    let later = service
        .create_multisig("vault".into(), spend())
        .await
        .unwrap();
    assert_eq!(later.sequence.as_deref(), Some("9"));
}

#[tokio::test]
async fn a_session_is_refused_once_the_key_rotated_or_the_sequence_moved_on() {
    let (server, live) = node().await;
    let (service, _database) = wallets(server.uri()).await;
    let created = service
        .create_multisig("vault".into(), spend())
        .await
        .unwrap();
    let by_p0 = sign(&service, &created, "signer0").await.unwrap();
    let authentication_key = live.lock().unwrap().key.clone();
    let rotated = format!("0x{}", "77".repeat(32));
    live.lock().unwrap().key = rotated.clone();
    let refusal = sign(&service, &by_p0, "signer1")
        .await
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("rotated"), "{refusal}");
    live.lock().unwrap().key = authentication_key.clone();
    let complete = sign(&service, &by_p0, "signer1").await.unwrap();
    assert!(complete.complete);

    live.lock().unwrap().key = rotated;
    let refusal = service
        .submit_multisig(created.id.clone())
        .await
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("rotated"), "{refusal}");
    live.lock().unwrap().key = authentication_key;
    live.lock().unwrap().sequence = 6;
    let refusal = service
        .submit_multisig(created.id.clone())
        .await
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("sequence moved on"), "{refusal}");
    assert!(
        !live
            .lock()
            .unwrap()
            .requests
            .iter()
            .any(|request| request == "POST /transactions")
    );
    let stored = service.multisig_session(created.id).await.unwrap();
    assert_eq!(stored.submitted_txid, None);
}

/// A session read from elsewhere is refused when its transaction names
/// another Aptos network: the chain id is in the signed bytes and in no
/// line of the review, and the account and its sequence number are the same
/// on every network, so a member would sign a mainnet payment while
/// reviewing a testnet one.
#[tokio::test]
async fn a_session_for_another_network_is_refused() {
    let (server, _live) = node().await;
    let (service, _database) = wallets(server.uri()).await;
    let created = service
        .create_multisig("vault".into(), spend())
        .await
        .unwrap();
    let session: Value = serde_json::from_str(&created.data).unwrap();
    let raw = hex::decode(
        session["transaction"]
            .as_str()
            .unwrap()
            .trim_start_matches("0x"),
    )
    .unwrap();
    let mut transfer = crate::send::aptos_multikey::decode(&raw).unwrap();
    assert_eq!(transfer.chain_id, CHAIN.aptos_chain_id().unwrap());
    transfer.chain_id = Chain::Aptos.aptos_chain_id().unwrap();
    let elsewhere = serde_json::json!({
        "transaction": format!("0x{}", hex::encode(transfer.raw().unwrap())),
        "signatures": [],
    });
    let refusal = service
        .import_multisig("vault".into(), elsewhere.to_string())
        .await
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("another network"), "{refusal}");
    // Its own network's is read.
    service
        .import_multisig("vault".into(), created.data.clone())
        .await
        .unwrap();
}

/// A session's transfer is signed for the gas a node's simulation of it
/// measures, with no account paying, half as much again and at most 20,000
/// units, at the node's gas unit price; the review states that budget. The
/// measuring simulation carries the ceiling and the account's MultiKey with
/// every member signing nothing, as a fee payer `0x0` transaction, and the
/// transfer as it is signed is simulated again paying its own gas.
#[tokio::test]
async fn a_session_signs_the_gas_its_simulation_measures() {
    let policy =
        crate::derivation::aptos_multikey::AptosMultiKey::parse(&multi_key_policy()).unwrap();
    for (used, signed) in [(1_000, 1_500), (15_000, 20_000)] {
        let (server, live) = node().await;
        live.lock().unwrap().gas_used = used;
        let (service, _database) = wallets(server.uri()).await;
        let created = service
            .create_multisig("vault".into(), spend())
            .await
            .unwrap();
        let transfer = transfer_of(&created);
        assert_eq!((transfer.max_gas, transfer.gas_price), (signed, 100));
        assert_eq!(created.fee, (signed * 100).to_string());
        let measured = crate::send::aptos_multikey::AptosTransfer {
            max_gas: 20_000,
            ..transfer.clone()
        };
        assert_eq!(
            live.lock().unwrap().simulations,
            [
                crate::send::aptos_multikey::sponsored_simulation(&policy, &measured).unwrap(),
                crate::send::aptos_multikey::simulation(&policy, &transfer).unwrap(),
            ]
        );
    }
}

/// A node's gas unit price above 10,000 octas, or of zero, is refused before
/// a session is made; 10,000 is signed at.
#[tokio::test]
async fn a_session_is_refused_a_gas_unit_price_above_its_ceiling() {
    let (server, live) = node().await;
    let (service, _database) = wallets(server.uri()).await;
    for (price, refusal) in [
        (
            10_001,
            "Aptos asks a gas unit price of 10001 octas, above the 10000 octas Spectra pays at most.",
        ),
        (0, "Invalid fee"),
    ] {
        live.lock().unwrap().gas_price = price;
        let error = service
            .create_multisig("vault".into(), spend())
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(error, refusal);
    }
    assert!(live.lock().unwrap().simulations.is_empty());
    assert!(
        service
            .multisig_sessions("vault".into())
            .await
            .unwrap()
            .is_empty()
    );
    live.lock().unwrap().gas_price = 10_000;
    let created = service
        .create_multisig("vault".into(), spend())
        .await
        .unwrap();
    assert_eq!(transfer_of(&created).gas_price, 10_000);
    assert_eq!(created.fee, (1_500 * 10_000).to_string());
}

/// A transfer whose simulation does not execute is refused when it is
/// made, before a member signs it and before it is submitted.
#[tokio::test]
async fn a_transfer_that_would_not_execute_is_neither_made_signed_nor_submitted() {
    let (server, live) = node().await;
    let (service, _database) = wallets(server.uri()).await;
    live.lock().unwrap().executes = false;
    let refusal = service
        .create_multisig("vault".into(), spend())
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(
        refusal,
        "The node's simulation of this transfer failed: Move abort"
    );
    live.lock().unwrap().executes = true;
    let created = service
        .create_multisig("vault".into(), spend())
        .await
        .unwrap();
    live.lock().unwrap().executes = false;
    let refusal = sign(&service, &created, "signer0")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        refusal.contains("simulation of this transfer failed"),
        "{refusal}"
    );
    live.lock().unwrap().executes = true;
    let by_p0 = sign(&service, &created, "signer0").await.unwrap();
    assert!(sign(&service, &by_p0, "signer1").await.unwrap().complete);
    live.lock().unwrap().executes = false;
    let refusal = service
        .submit_multisig(created.id.clone())
        .await
        .unwrap_err()
        .to_string();
    assert!(
        refusal.contains("simulation of this transfer failed"),
        "{refusal}"
    );
    assert!(
        !live
            .lock()
            .unwrap()
            .requests
            .iter()
            .any(|request| request == "POST /transactions")
    );
}

/// A session another member built is held to the gas ceilings a session
/// built here is before this wallet takes it: every member signs the gas
/// terms, and the account pays up to their product. More than 20,000 gas
/// units, or more than 10,000 octas a unit, is refused and nothing stored;
/// both ceilings exactly are taken, and the review states their product.
#[tokio::test]
async fn a_session_from_elsewhere_above_a_gas_ceiling_is_refused() {
    let (server, _live) = node().await;
    let (service, _database) = wallets(server.uri()).await;
    let created = service
        .create_multisig("vault".into(), spend())
        .await
        .unwrap();
    service.discard_multisig(created.id.clone()).await.unwrap();
    let elsewhere = |max_gas, gas_price| {
        let transfer = crate::send::aptos_multikey::AptosTransfer {
            max_gas,
            gas_price,
            ..transfer_of(&created)
        };
        json!({
            "transaction": format!("0x{}", hex::encode(transfer.raw().unwrap())),
            "signatures": [],
        })
        .to_string()
    };
    for (max_gas, gas_price, refusal) in [
        (
            20_001,
            100,
            "This transaction pays for up to 20001 gas units, above the 20000 Spectra signs for at most.",
        ),
        (
            1_500,
            10_001,
            "This transaction pays 10001 octas a gas unit, above the 10000 octas Spectra pays at most.",
        ),
    ] {
        let error = service
            .import_multisig("vault".into(), elsewhere(max_gas, gas_price))
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(error, refusal);
    }
    assert!(
        service
            .multisig_sessions("vault".into())
            .await
            .unwrap()
            .is_empty()
    );
    let imported = service
        .import_multisig("vault".into(), elsewhere(20_000, 10_000))
        .await
        .unwrap();
    assert_eq!(imported.fee, (20_000u64 * 10_000).to_string());
}

/// A submission is recorded before it is sent and followed to its end: its
/// commitment, or its expiration, once the node's ledger is past it with the
/// account's sequence number unused. Until a submission nobody took is
/// known to be out or over, the session takes no more signatures.
#[tokio::test]
async fn a_submission_is_recorded_and_followed_to_its_end() {
    use crate::store::persistence_models::TransactionFailure;
    for landed in [Some(true), Some(false), None] {
        let (server, live) = node().await;
        let (service, _database) = wallets(server.uri()).await;
        let created = service
            .create_multisig("vault".into(), spend())
            .await
            .unwrap();
        let by_p0 = sign(&service, &created, "signer0").await.unwrap();
        let session = sign(&service, &by_p0, "signer1").await.unwrap();
        let id = session.transaction_id.clone();
        let record = || async { service.history_record(&session.id).await.unwrap().unwrap() };
        service
            .submit_multisig(session.id.clone())
            .await
            .unwrap_err();
        let pending = record().await;
        assert_eq!(pending.transaction_hash.as_ref(), Some(&id));
        assert_eq!(
            pending.failure_reason,
            Some(TransactionFailure::SubmissionOutcomeUnknown)
        );
        let shown = service.multisig_session(session.id.clone()).await.unwrap();
        assert!(shown.notice.is_some() && !shown.takes_signatures);
        assert!(poll(&service, CHAIN).await.is_empty());

        let Some(success) = landed else {
            // Its window passed, by this device's clock and the node's.
            let mut stored = service.multisig_load(&session.id).await.unwrap();
            let expiration = crate::store::now_unix() as u64 - 600;
            resign(&service, &mut stored, expiration).await;
            let whole = |live: &mut Node| {
                live.sequence = 5;
                live.ledger_micros = expiration * 1_000_000;
            };
            let gaps: [fn(&mut Node); 2] =
                [|live| live.ledger_micros -= 1, |live| live.sequence = 6];
            for gap in gaps {
                {
                    let mut live = live.lock().unwrap();
                    whole(&mut live);
                    gap(&mut live);
                }
                assert!(poll(&service, CHAIN).await.is_empty());
            }
            whole(&mut live.lock().unwrap());
            // A record of another transaction is not this session's to close.
            let own = record().await;
            let mut of_another = own.clone();
            of_another.transaction_hash = Some(format!("0x{}", "ab".repeat(32)));
            service.save_send_record(of_another).await.unwrap();
            assert!(poll(&service, CHAIN).await.is_empty());
            service.save_send_record(own).await.unwrap();
            assert_eq!(poll(&service, CHAIN).await, [TransactionStatus::Failed]);
            let closed = record().await;
            assert_eq!(closed.failure_reason, Some(TransactionFailure::Expired));
            let shown = service.multisig_session(session.id.clone()).await.unwrap();
            assert_eq!(shown.submitted_txid, closed.transaction_hash);
            assert_eq!(shown.notice, Some(failed()));
            continue;
        };
        live.lock().unwrap().accepted = Some(id.clone());
        let submitted = service.submit_multisig(session.id.clone()).await.unwrap();
        assert_eq!(submitted.submitted_txid.as_ref(), Some(&id));
        assert_eq!(service.fetch_all_history_records().await.unwrap().len(), 1);
        live.lock().unwrap().committed = Some((id, success));
        let status = if success {
            TransactionStatus::Confirmed
        } else {
            TransactionStatus::Failed
        };
        assert_eq!(poll(&service, CHAIN).await, [status]);
        // What the session says follows its record.
        let shown = service.multisig_session(session.id.clone()).await.unwrap();
        assert_eq!(shown.notice, (!success).then(failed));
        assert!(shown.submitted_txid.is_some() && !shown.takes_signatures);
    }
}

/// Store `stored`'s transfer as if it had been built and signed to expire at
/// `expiration`, and its record as following it.
async fn resign(service: &WalletService, stored: &mut StoredSession, expiration: u64) {
    use crate::send::keys::Ed25519Seed;
    let SessionBody::Aptos(session) = &mut stored.body else {
        panic!("not an Aptos session");
    };
    let transfer = crate::send::aptos_multikey::AptosTransfer {
        expiration,
        ..crate::send::aptos_multikey::decode(&hex_bytes(&session.transaction).unwrap()).unwrap()
    };
    session.transaction = format!("0x{}", hex::encode(transfer.raw().unwrap()));
    for (index, id) in ["signer0", "signer1"].into_iter().enumerate() {
        let identity = service
            .resolve_send_identity(CHAIN, id, None)
            .await
            .unwrap();
        let seed = Ed25519Seed::from_hex(&identity.private_key_hex).unwrap();
        let signature = crate::send::aptos_multikey::sign_ed25519(&transfer, &seed).unwrap();
        session.signatures[index].signature = format!("0x{}", hex::encode(signature));
    }
    let wallet = service.stored_wallet("vault").await.unwrap();
    let signed = WalletService::finalize_aptos(&wallet, session).unwrap();
    let mut record = service.history_record(&stored.id).await.unwrap().unwrap();
    record.transaction_hash = Some(crate::send::aptos_multikey::transaction_hash(&signed));
    service.save_send_record(record).await.unwrap();
    service.multisig_save(stored).await.unwrap();
}

/// A coin and a fungible asset are paid as APT is: the bytes name the token,
/// so another member's copy reads it from them, and the transfer is
/// simulated and signed as it is reviewed. Refused: a token the wallet does
/// not track, one whose network states other decimals than the list, and
/// more than the account holds.
#[tokio::test]
async fn a_session_pays_a_tracked_token() {
    use crate::service::multisig::record_tests::{record, submit_unanswered, track};
    for vector in fixture()["token_transfers"].as_array().unwrap() {
        let token = vector["token"].as_str().unwrap();
        let (server, live) = node().await;
        let (service, _database) = wallets(server.uri()).await;
        let pay = async |amount: &str| {
            service
                .create_multisig(
                    "vault".into(),
                    MultisigSpend {
                        asset: Some(token.into()),
                        amount: amount.into(),
                        ..spend()
                    },
                )
                .await
                .map_err(|error| error.to_string())
        };
        let untracked = pay("1").await.unwrap_err();
        assert!(
            untracked.contains("is not a token this wallet tracks"),
            "{untracked}"
        );
        track(&service, CHAIN, token, 8).await;
        let decimals = pay("0.01").await.unwrap_err();
        assert!(decimals.contains("decimals do not match"), "{decimals}");
        track(&service, CHAIN, token, 6).await;
        assert_eq!(
            pay("3.000001").await.unwrap_err(),
            "Insufficient Aptos token balance"
        );
        assert!(live.lock().unwrap().simulations.is_empty());

        let created = pay("2.5").await.unwrap();
        let transfer = transfer_of(&created);
        assert_eq!(transfer.token.as_deref(), Some(token));
        assert_eq!(json!(transfer.amount.to_string()), vector["amount"]);
        // But for its expiration, the transfer the SDK built.
        let mut built = crate::send::aptos_multikey::decode(
            &hex::decode(vector["raw"].as_str().unwrap()).unwrap(),
        )
        .unwrap();
        built.expiration = transfer.expiration;
        built.max_gas = transfer.max_gas;
        built.gas_price = transfer.gas_price;
        assert_eq!(built, transfer);
        let [output] = created.outputs.as_slice() else {
            panic!("{created:?}");
        };
        assert_eq!(output.asset.as_deref(), Some(token));
        assert_eq!(output.symbol.as_deref(), Some("TEST"));
        assert_eq!(live.lock().unwrap().simulations.len(), 2);

        service.discard_multisig(created.id.clone()).await.unwrap();
        let read = service
            .import_multisig("vault".into(), created.data.clone())
            .await
            .unwrap();
        assert_eq!(read.outputs, created.outputs);
        assert_eq!(read.transaction_id, created.transaction_id);
        let by_p0 = sign(&service, &read, "signer0").await.unwrap();
        let session = sign(&service, &by_p0, "signer1").await.unwrap();
        assert!(session.complete);
        submit_unanswered(&service, &session).await;
        let sent = record(&service, &session).await;
        assert_eq!(
            (sent.symbol.as_str(), sent.amount.as_str()),
            ("TEST", "2.5")
        );
    }
}

/// A member whose list lacks the token submits the session all the same: the
/// history names it by its id, in the base units the review states.
#[tokio::test]
async fn a_member_who_does_not_track_the_token_submits_the_session() {
    use crate::service::multisig::record_tests::{record, submit_unanswered, track, untrack};
    let token = fixture()["token_transfers"][0]["token"].clone();
    let token = token.as_str().unwrap();
    let (server, _live) = node().await;
    let (service, _database) = wallets(server.uri()).await;
    track(&service, CHAIN, token, 6).await;
    let paying = MultisigSpend {
        asset: Some(token.into()),
        amount: "2.5".into(),
        ..spend()
    };
    let created = service
        .create_multisig("vault".into(), paying)
        .await
        .unwrap();
    untrack(&service, CHAIN, token).await;
    let read = service.multisig_session(created.id.clone()).await.unwrap();
    assert_eq!(
        (
            read.outputs[0].symbol.as_ref(),
            read.outputs[0].value.as_str()
        ),
        (None, "2500000")
    );
    let by_p0 = sign(&service, &read, "signer0").await.unwrap();
    let session = sign(&service, &by_p0, "signer1").await.unwrap();
    assert!(session.complete);
    submit_unanswered(&service, &session).await;
    let sent = record(&service, &session).await;
    assert_eq!(
        (sent.symbol.as_str(), sent.amount.as_str()),
        (token, "2500000")
    );
}
