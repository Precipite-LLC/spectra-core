//! A Stellar account's signers and thresholds as Horizon shows them
//! (`stellar-multisig.json`'s account), and each rule a session is held to
//! before it is built, signed or submitted.

use super::*;
use crate::registry::PaymentMemoKind;
use crate::secrets::backends::InMemorySecretStore;
use crate::secrets::wallet::store_seed_phrase;
use crate::send::payment_memo::PaymentMemo;
use serde_json::Value;
use std::sync::Mutex;
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

const CHAIN: Chain = Chain::StellarTestnet;

fn fixture() -> Value {
    serde_json::from_str(include_str!(
        "../../../tests/fixtures/stellar-multisig.json"
    ))
    .unwrap()
}

fn key(name: &str, field: &str) -> String {
    fixture()["keys"][name][field].as_str().unwrap().to_string()
}

fn recipient() -> String {
    fixture()["transactions"][0]["payment"]["destination"]
        .as_str()
        .unwrap()
        .to_string()
}

/// What the loopback Horizon holds: the account as the fixture has it,
/// whether the recipient is gone, and every request made, as `METHOD path`.
struct Horizon {
    account: Value,
    recipient_absent: bool,
    /// The recipient's trustlines.
    recipient_lines: Vec<Value>,
    /// When the last ledger it has read closed.
    closed_at: &'static str,
    requests: Vec<String>,
}

fn other_account(address: &str) -> Value {
    json!({"id": address, "account_id": address, "sequence": "700", "subentry_count": 0,
        "thresholds": {"low_threshold": 0, "med_threshold": 0, "high_threshold": 0},
        "balances": [{"balance": "50.0000000", "asset_type": "native",
            "buying_liabilities": "0.0000000", "selling_liabilities": "0.0000000"}],
        "signers": [{"weight": 1, "key": address, "type": "ed25519_public_key"}],
        "data": {}, "flags": {"auth_immutable": false}})
}

async fn horizon() -> (MockServer, Arc<Mutex<Horizon>>) {
    let account = key("p0", "address");
    let live = Arc::new(Mutex::new(Horizon {
        account: fixture()["horizon"]["account_response"].clone(),
        recipient_absent: false,
        recipient_lines: Vec::new(),
        closed_at: "2100-01-01T00:00:00Z",
        requests: Vec::new(),
    }));
    let state = live.clone();
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(move |request: &Request| {
            let mut live = state.lock().unwrap();
            let path = request.url.path().trim_end_matches('/').to_string();
            live.requests.push(format!("{} {path}", request.method));
            let body = match path.as_str() {
                "" => json!({"network_passphrase": "Test SDF Network ; September 2015",
                    "history_latest_ledger_closed_at": live.closed_at}),
                "/fee_stats" => json!({"fee_charged": {"mode": "100"}}),
                "/ledgers" => {
                    json!({"_embedded": {"records": [{"base_reserve_in_stroops": 5_000_000}]}})
                }
                path if path == format!("/accounts/{account}") => live.account.clone(),
                path if live.recipient_absent && path == format!("/accounts/{}", recipient()) => {
                    return ResponseTemplate::new(404).set_body_json(json!({"status": 404}));
                }
                path if path == format!("/accounts/{}", recipient()) => {
                    let mut account = other_account(&recipient());
                    let balances = account["balances"].as_array_mut().unwrap();
                    balances.extend(live.recipient_lines.iter().cloned());
                    account
                }
                path if path.starts_with("/accounts/") => other_account(&path[10..]),
                _ => return ResponseTemplate::new(404).set_body_json(json!({"status": 404})),
            };
            ResponseTemplate::new(200).set_body_json(body)
        })
        .mount(&server)
        .await;
    (server, live)
}

/// The account (p0's key, which alone no longer meets a payment's medium
/// threshold) and its signers p1 and p2, each a wallet of its phrase.
async fn wallets() -> (
    Arc<WalletService>,
    MockServer,
    Arc<Mutex<Horizon>>,
    crate::test_support::TempPath,
) {
    let (server, live) = horizon().await;
    let service = WalletService::serving(vec![ChainEndpoints {
        capabilities: EndpointCapability::ALL.to_vec(),
        chain_id: CHAIN,
        endpoints: vec![server.uri()],
    }])
    .unwrap();
    let db = crate::test_support::temp_path("stellar-multisig.sqlite");
    service.opened(db.to_string_lossy().into()).await.unwrap();
    let secrets = Arc::new(InMemorySecretStore::new());
    service.set_secret_store(secrets.clone());
    let path = fixture()["derivation_path"].as_str().unwrap().to_string();
    for name in ["p0", "p1", "p2"] {
        let derived = crate::derivation::dispatch::derive_for_chain(
            CHAIN,
            &key(name, "phrase"),
            &path,
            None,
            None,
            None,
            crate::derivation::types::Wants::ADDRESS,
        )
        .unwrap();
        assert_eq!(derived.address, Some(key(name, "address")));
        service
            .upsert_wallet(WalletState::single_address(
                name,
                name,
                CHAIN,
                key(name, "address"),
                Some(path.clone()),
                false,
            ))
            .await
            .unwrap();
        store_seed_phrase(
            &*secrets,
            name,
            &key(name, "phrase"),
            &Default::default(),
            None,
        )
        .unwrap();
    }
    (service, server, live, db)
}

fn spend() -> MultisigSpend {
    MultisigSpend {
        asset: None,
        to_address: recipient(),
        amount: "10".into(),
        fee_rate: None,
        expires_in_secs: None,
        memo: Some(PaymentMemo {
            kind: PaymentMemoKind::MemoText,
            value: "rent".into(),
        }),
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
async fn each_threshold_reads_with_the_signers_it_weighs() {
    let (service, _server, _, _database) = wallets().await;
    let account = service.multisig_account("p0".into()).await.unwrap();
    assert_eq!(
        account
            .permissions
            .iter()
            .map(|permission| (permission.name.as_str(), permission.threshold))
            .collect::<Vec<_>>(),
        [
            ("low threshold", 1),
            ("medium threshold (payments, trustlines)", 2),
            ("high threshold (signers, thresholds, merging)", 3),
        ]
    );
    for permission in &account.permissions {
        assert_eq!(
            permission
                .signers
                .iter()
                .map(|signer| (
                    signer.signer.clone(),
                    signer.weight,
                    signer.wallet_id.clone()
                ))
                .collect::<Vec<_>>(),
            [
                (key("p1", "address"), 1, Some("p1".into())),
                (key("p0", "address"), 1, Some("p0".into())),
                (key("p2", "address"), 1, Some("p2".into())),
            ]
        );
    }
    assert_eq!(account.signer_wallet_ids, ["p0", "p1", "p2"]);
    let [warning] = account.warnings.as_slice() else {
        panic!("{account:?}");
    };
    assert!(warning.to_string().contains("alone no longer meets"));
}

#[tokio::test]
async fn an_ordinary_send_the_master_key_cannot_make_alone_is_refused_before_it_is_built() {
    let (service, _server, live, _database) = wallets().await;
    let refusal = service
        .build_send(crate::send::SendExecutionRequest {
            token_standard: None,
            chain_id: CHAIN,
            wallet_id: "p0".into(),
            to_address: recipient(),
            amount_str: "1".into(),
            contract_address: None,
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
        .unwrap_err()
        .to_string();
    assert!(
        refusal.contains("cannot send from the account alone"),
        "{refusal}"
    );
    assert!(service.list_sends().await.unwrap().is_empty());
    // Once the key alone meets the medium threshold, a payment passes; a
    // merge, which needs the high one, still does not.
    live.lock().unwrap().account["thresholds"]["med_threshold"] = json!(1);
    let sender = key("p0", "address");
    service
        .validate_stellar_master_key(CHAIN, &sender, StellarThreshold::Medium)
        .await
        .unwrap();
    let refusal = service
        .validate_stellar_master_key(CHAIN, &sender, StellarThreshold::High)
        .await
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("needs weight 3"), "{refusal}");
}

#[tokio::test]
async fn a_session_fixes_its_sequence_fee_memo_and_threshold_when_built() {
    let (service, _server, _, _database) = wallets().await;
    let created = service.create_multisig("p0".into(), spend()).await.unwrap();
    assert_eq!(created.scheme, MultisigScheme::StellarSigners);
    // The medium threshold, the sequence after the account's, the base fee.
    assert_eq!(created.threshold, 2);
    assert_eq!(created.sequence.as_deref(), Some("123456789013"));
    assert_eq!(created.fee, "100");
    let [output] = created.outputs.as_slice() else {
        panic!("{created:?}");
    };
    assert_eq!(output.address, recipient());
    assert_eq!(output.value, "100000000");
    assert_eq!(output.memo.as_deref(), Some("rent"));
    // An hour to gather signatures.
    let deadline = created.expires_at.unwrap();
    let now = crate::store::now_unix() as u64;
    assert!(
        (now + 3_590..=now + 3_600).contains(&deadline),
        "{deadline}"
    );
    assert_eq!(
        service.multisig_sessions("p0".into()).await.unwrap(),
        [created]
    );
}

/// A session pays only from the account's available balance: what is
/// above its minimum balance and what its open offers sell (before, the
/// offers' lumens counted as spendable, and the payment failed on chain
/// with its fee charged).
#[tokio::test]
async fn a_session_the_available_balance_does_not_cover_is_refused() {
    let (service, _server, live, _database) = wallets().await;
    // 100 XLM, an offer beside the two extra signers: 2.5 XLM kept. The
    // payment is 10 XLM and its fee 100 stroops.
    for (selling, covered) in [("87.4999900", true), ("87.5000000", false)] {
        {
            let mut live = live.lock().unwrap();
            live.account["subentry_count"] = json!(3);
            live.account["balances"][0]["selling_liabilities"] = json!(selling);
        }
        let created = service.create_multisig("p0".into(), spend()).await;
        if covered {
            created.unwrap();
        } else {
            let refusal = created.unwrap_err().to_string();
            assert!(refusal.contains("Insufficient funds"), "{refusal}");
        }
    }
    assert_eq!(
        service.multisig_sessions("p0".into()).await.unwrap().len(),
        1
    );
}

#[tokio::test]
async fn a_submission_short_of_the_payment_threshold_is_refused() {
    let (service, _server, live, _database) = wallets().await;
    let created = service.create_multisig("p0".into(), spend()).await.unwrap();
    let by_p1 = sign(&service, &created, "p1").await.unwrap();
    assert_eq!((by_p1.signed_weight, by_p1.complete), (1, false));
    let refusal = service
        .submit_multisig(created.id.clone())
        .await
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("do not yet meet"), "{refusal}");
    assert!(
        !live
            .lock()
            .unwrap()
            .requests
            .iter()
            .any(|request| request.starts_with("POST"))
    );
    let stored = service.multisig_session(created.id).await.unwrap();
    assert_eq!(stored.submitted_txid, None);
}

#[tokio::test]
async fn a_session_is_refused_once_its_signers_sequence_or_deadline_moved_on() {
    let (service, _server, live, _database) = wallets().await;
    let created = service.create_multisig("p0".into(), spend()).await.unwrap();
    for (pointer, changed, expected) in [
        (
            "/thresholds/med_threshold",
            json!(1),
            "signers or thresholds changed",
        ),
        ("/sequence", json!("123456789013"), "sequence moved on"),
    ] {
        let original = {
            let mut live = live.lock().unwrap();
            let field = live.account.pointer_mut(pointer).unwrap();
            std::mem::replace(field, changed)
        };
        let refusal = sign(&service, &created, "p1")
            .await
            .unwrap_err()
            .to_string();
        assert!(refusal.contains(expected), "{refusal}");
        *live.lock().unwrap().account.pointer_mut(pointer).unwrap() = original;
    }
    // The same payment, its deadline a second past.
    let mut stored = service.multisig_load(&created.id).await.unwrap();
    let SessionBody::Stellar(session) = &mut stored.body else {
        panic!("not a Stellar session");
    };
    let (mut payment, _) = decoded(session).unwrap();
    payment.max_time = crate::store::now_unix() as u64 - 1;
    session.envelope = STANDARD.encode(payment.envelope(&[]).unwrap());
    service.multisig_save(&stored).await.unwrap();
    let expired = service.multisig_session(created.id.clone()).await.unwrap();
    let refusal = sign(&service, &expired, "p1")
        .await
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("deadline has passed"), "{refusal}");
    let stored = service.multisig_session(created.id).await.unwrap();
    assert_eq!(stored.signed_weight, 0);
}

/// The account's available balance and the destination are read again
/// before each signature and the submission, as an ordinary send's are
/// before it is signed (before, only when the session was built).
#[tokio::test]
async fn funds_and_the_destination_are_read_again_before_each_signature_and_the_submission() {
    let (service, _server, live, _database) = wallets().await;
    let created = service.create_multisig("p0".into(), spend()).await.unwrap();
    // 100 XLM less its 2 XLM minimum balance and what its offers sell; the
    // payment is 10 XLM and its fee 100 stroops.
    let selling = |amount: &str| {
        live.lock().unwrap().account["balances"][0]["selling_liabilities"] = json!(amount);
    };
    selling("88.0000000");
    let refusal = sign(&service, &created, "p1")
        .await
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("Insufficient funds"), "{refusal}");
    selling("87.9999900");
    let by_p1 = sign(&service, &created, "p1").await.unwrap();
    let complete = sign(&service, &by_p1, "p2").await.unwrap();
    assert!(complete.complete);
    selling("88.0000000");
    let refusal = service
        .submit_multisig(created.id.clone())
        .await
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("Insufficient funds"), "{refusal}");
    // The destination, merged away since the session was built.
    selling("0.0000000");
    live.lock().unwrap().recipient_absent = true;
    let refusal = service
        .submit_multisig(created.id.clone())
        .await
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("is not on the network"), "{refusal}");
    assert!(
        !live
            .lock()
            .unwrap()
            .requests
            .iter()
            .any(|request| request.starts_with("POST"))
    );
    let stored = service.multisig_session(created.id).await.unwrap();
    assert_eq!(stored.submitted_txid, None);
}

/// An envelope another signer wrote is held to what a session built here
/// is: its fee to the most a payment built here bids and its payment to the
/// available balance now, before it is stored, signed or submitted (before,
/// neither was checked).
#[tokio::test]
async fn an_imported_payment_is_held_to_the_fee_ceiling_and_the_funds() {
    let (service, _server, live, _database) = wallets().await;
    let created = service.create_multisig("p0".into(), spend()).await.unwrap();
    let mut stored = service.multisig_load(&created.id).await.unwrap();
    let SessionBody::Stellar(session) = &mut stored.body else {
        panic!("not a Stellar session");
    };
    let (mut payment, _) = decoded(session).unwrap();
    payment.fee = 10_000_001;
    let inflated = STANDARD.encode(payment.envelope(&[]).unwrap());
    let refusal = service
        .import_multisig("p0".into(), inflated.clone())
        .await
        .unwrap_err()
        .to_string();
    assert!(
        refusal.contains("10000001 stroops, above the 10000000 stroops"),
        "{refusal}"
    );
    // Stored as it is, it is neither signed nor submitted.
    session.envelope = inflated;
    service.multisig_save(&stored).await.unwrap();
    let inflated = service.multisig_session(created.id.clone()).await.unwrap();
    let refusal = sign(&service, &inflated, "p1")
        .await
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("above the 10000000 stroops"), "{refusal}");
    let refusal = service
        .submit_multisig(created.id.clone())
        .await
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("above the 10000000 stroops"), "{refusal}");
    // A payment the available balance no longer covers is not imported.
    service.discard_multisig(created.id).await.unwrap();
    live.lock().unwrap().account["balances"][0]["selling_liabilities"] = json!("88.0000000");
    let refusal = service
        .import_multisig("p0".into(), created.data)
        .await
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("Insufficient funds"), "{refusal}");
    assert!(
        service
            .multisig_sessions("p0".into())
            .await
            .unwrap()
            .is_empty()
    );
}

/// A submission is recorded before it is sent, and closes as expired on a
/// single-key payment's proof: the session's time bounds are over by this
/// device's clock and the last ledger read, and the account's sequence is
/// still short of the payment's.
#[tokio::test]
async fn a_submission_nobody_took_closes_as_expired_only_on_its_sessions_proof() {
    use crate::service::multisig::record_tests::{
        closes_as_expired, poll, refile, submit_unanswered,
    };
    let (service, _server, live, _database) = wallets().await;
    let created = service.create_multisig("p0".into(), spend()).await.unwrap();
    sign(&service, &created, "p1").await.unwrap();
    let session = sign(&service, &created, "p2").await.unwrap();
    assert!(session.complete);
    submit_unanswered(&service, &session).await;
    // Its time bounds are open, whatever Horizon says.
    assert!(poll(&service, CHAIN).await.is_empty());

    // The same payment, its time bounds ten minutes over.
    let mut stored = service.multisig_load(&session.id).await.unwrap();
    let SessionBody::Stellar(held) = &mut stored.body else {
        panic!("not a Stellar session");
    };
    let (mut payment, _) = decoded(held).unwrap();
    payment.max_time = crate::store::now_unix() as u64 - 600;
    held.envelope = STANDARD.encode(payment.envelope(&[]).unwrap());
    let hash = hex::encode(
        payment
            .hash(CHAIN.stellar_network_passphrase().unwrap())
            .unwrap(),
    );
    refile(&service, &stored, hash).await;
    let gaps: [(fn(&mut Horizon), fn(&mut Horizon)); 2] = [
        (
            |live| live.closed_at = "2000-01-01T00:00:00Z",
            |live| live.closed_at = "2100-01-01T00:00:00Z",
        ),
        (
            |live| live.account["sequence"] = json!("123456789013"),
            |live| live.account["sequence"] = json!("123456789012"),
        ),
    ];
    for (gap, whole) in gaps {
        gap(&mut live.lock().unwrap());
        assert!(poll(&service, CHAIN).await.is_empty());
        whole(&mut live.lock().unwrap());
    }
    closes_as_expired(&service, &session).await;
}

/// The issued asset of the fixture's first issued payment.
fn asset() -> String {
    fixture()["issued_payments"][0]["asset"]
        .as_str()
        .unwrap()
        .to_string()
}

/// A trustline to [`asset`] as Horizon lists it.
fn line(balance: &str, selling: &str, limit: &str, authorized: bool) -> Value {
    let asset = asset();
    let (code, issuer) = asset.split_once(':').unwrap();
    json!({"asset_type": "credit_alphanum4", "asset_code": code, "asset_issuer": issuer,
        "balance": balance, "limit": limit, "buying_liabilities": "0.0000000",
        "selling_liabilities": selling, "is_authorized": authorized})
}

async fn track(service: &WalletService, contract: &str) {
    service
        .apply_state_command(crate::store::state::StateCommand::AddCustomToken {
            standard: None,
            chain_id: CHAIN,
            symbol: "USDC".into(),
            name: "USDC".into(),
            contract: contract.into(),
            coingecko_id: String::new(),
            coinpaprika_id: String::new(),
            decimals: Some(7),
        })
        .await
        .unwrap();
}

/// A session pays an issued asset as a single-key send does, and is refused
/// where that is: of a token the wallet does not track, without both
/// sides' authorized trustlines, beyond the balance its offers leave, past
/// the recipient's limit, or by the asset's issuer.
#[tokio::test]
async fn an_issued_payment_needs_what_a_single_key_one_does() {
    let (service, _server, live, _database) = wallets().await;
    let pay = |asset: String| {
        let spend = MultisigSpend {
            asset: Some(asset),
            amount: "12.5".into(),
            memo: None,
            ..spend()
        };
        service.create_multisig("p0".into(), spend)
    };
    let refusal = pay(asset()).await.unwrap_err().to_string();
    assert!(
        refusal.contains("not a token this wallet tracks"),
        "{refusal}"
    );
    track(&service, &asset()).await;
    let own = format!("USDC:{}", key("p0", "address"));
    track(&service, &own).await;
    let lumens = fixture()["horizon"]["account_response"]["balances"][0].clone();
    let whole = || line("12.5000000", "0.0000000", "1000.0000000", true);
    for (held, received, expected) in [
        (None, Some(whole()), "This wallet has no trustline"),
        (
            Some(line("12.5000000", "0.0000000", "1000.0000000", false)),
            Some(whole()),
            "has not authorized this wallet",
        ),
        (
            Some(line("12.5000000", "0.0000001", "1000.0000000", true)),
            Some(whole()),
            "Insufficient token balance",
        ),
        (Some(whole()), None, "The recipient has no trustline"),
        (
            Some(whole()),
            Some(line("0.0000000", "0.0000000", "1000.0000000", false)),
            "has not authorized the recipient",
        ),
        (
            Some(whole()),
            Some(line("0.0000001", "0.0000000", "12.5000000", true)),
            "leaves no room",
        ),
    ] {
        {
            let mut live = live.lock().unwrap();
            live.account["balances"] =
                Value::Array([Some(lumens.clone()), held].into_iter().flatten().collect());
            live.recipient_lines = received.into_iter().collect();
        }
        let refusal = pay(asset()).await.unwrap_err().to_string();
        assert!(refusal.contains(expected), "{refusal}");
    }
    live.lock().unwrap().recipient_lines = vec![whole()];
    let refusal = pay(own).await.unwrap_err().to_string();
    assert!(
        refusal.contains("This wallet issues the asset"),
        "{refusal}"
    );

    let created = pay(asset()).await.unwrap();
    let [output] = created.outputs.as_slice() else {
        panic!("{created:?}");
    };
    assert_eq!(output.asset, Some(asset()));
    assert_eq!(
        (output.address.clone(), output.value.as_str()),
        (recipient(), "125000000")
    );
    assert_eq!((created.threshold, created.fee.as_str()), (2, "100"));
    // Read again before each signature.
    live.lock().unwrap().account["balances"][1]["selling_liabilities"] = json!("1.0000000");
    let refusal = sign(&service, &created, "p1")
        .await
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("Insufficient token balance"), "{refusal}");
    live.lock().unwrap().account["balances"][1]["selling_liabilities"] = json!("0.0000000");
    let by_p1 = sign(&service, &created, "p1").await.unwrap();
    assert!(sign(&service, &by_p1, "p2").await.unwrap().complete);
}

/// The account's signers to be, a payment's threshold and a change's.
fn to_have(signers: &[(String, u64)], threshold: u64, high: u64) -> MultisigSignerChange {
    MultisigSignerChange {
        permission: None,
        signers: signers
            .iter()
            .map(|(signer, weight)| MultisigSignerWeight {
                signer: signer.clone(),
                weight: *weight,
            })
            .collect(),
        threshold,
        high_threshold: Some(high),
        expires_in_secs: None,
    }
}

fn warned(session: &MultisigSession, sentence: &str) -> bool {
    session
        .change
        .as_ref()
        .unwrap()
        .warnings
        .iter()
        .any(|warning| warning.to_string().contains(sentence))
}

/// A change states each permission before and after, takes the account's
/// high threshold and a base fee for each signer it writes, and pays no
/// one. Another device reads the same change from its envelope.
#[tokio::test]
async fn a_change_of_signers_shows_and_needs_what_the_account_holds() {
    let (service, _server, _, _database) = wallets().await;
    let [p0, p1, p2] = ["p0", "p1", "p2"].map(|name| key(name, "address"));
    let asked = to_have(&[(p1.clone(), 1), (p2.clone(), 2), (recipient(), 1)], 2, 4);
    let created = service
        .create_multisig_signer_change("p0".into(), asked)
        .await
        .unwrap();
    assert_eq!((created.threshold, created.fee.as_str()), (3, "200"));
    assert!(created.outputs.is_empty());
    let change = created.change.clone().unwrap();
    assert_eq!(
        change
            .permissions
            .iter()
            .map(|permission| (
                permission.name.as_str(),
                permission.threshold_before,
                permission.threshold
            ))
            .collect::<Vec<_>>(),
        [
            ("low threshold", Some(1), Some(1)),
            ("medium threshold (payments, trustlines)", Some(2), Some(2)),
            (
                "high threshold (signers, thresholds, merging)",
                Some(3),
                Some(4)
            ),
        ]
    );
    for permission in &change.permissions {
        assert_eq!(
            permission
                .signers
                .iter()
                .map(|signer| (signer.signer.clone(), signer.weight_before, signer.weight))
                .collect::<Vec<_>>(),
            [
                (p1.clone(), 1, 1),
                (p2.clone(), 1, 2),
                (recipient(), 0, 1),
                (p0.clone(), 1, 0),
            ]
        );
    }
    let by_p1 = sign(&service, &created, "p1").await.unwrap();
    let by_p2 = sign(&service, &by_p1, "p2").await.unwrap();
    assert_eq!((by_p2.signed_weight, by_p2.complete), (2, false));
    // The key of the account itself is one of its signers.
    let by_p0 = sign(&service, &by_p2, "p0").await.unwrap();
    assert!(by_p0.complete);
    service.discard_multisig(created.id).await.unwrap();
    let imported = service
        .import_multisig("p0".into(), by_p0.data)
        .await
        .unwrap();
    assert!(imported.complete);
    assert_eq!(imported.change, created.change);
}

/// An account whose own key is its only signer takes others with that key's
/// signature, once it can hold a base reserve for each.
#[tokio::test]
async fn an_account_with_its_own_key_alone_takes_signers() {
    let (service, _server, live, _database) = wallets().await;
    let [p0, p1, p2] = ["p0", "p1", "p2"].map(|name| key(name, "address"));
    {
        let mut live = live.lock().unwrap();
        live.account["signers"] = json!([{"weight": 1, "key": p0, "type": "ed25519_public_key"}]);
        live.account["thresholds"] =
            json!({"low_threshold": 0, "med_threshold": 0, "high_threshold": 0});
        live.account["subentry_count"] = json!(0);
    }
    let asked = to_have(&[(p0, 1), (p1, 1), (p2, 1)], 2, 3);
    // 100 XLM, 1 XLM of it kept; two signers' reserves and 200 stroops.
    for (selling, covered) in [("97.9999801", false), ("97.9999800", true)] {
        live.lock().unwrap().account["balances"][0]["selling_liabilities"] = json!(selling);
        let created = service
            .create_multisig_signer_change("p0".into(), asked.clone())
            .await;
        if !covered {
            let refusal = created.unwrap_err().to_string();
            assert!(refusal.contains("new signers' reserve"), "{refusal}");
            continue;
        }
        let created = created.unwrap();
        assert_eq!((created.threshold, created.fee.as_str()), (1, "200"));
        assert!(warned(&created, "alone will no longer pay"));
        assert!(sign(&service, &created, "p0").await.unwrap().complete);
    }
}

/// The wallet's own key pays alone where it meets the medium threshold: not
/// in the fixture's account, nor in one whose own key weighs nothing. A
/// failed read says nothing either way.
#[tokio::test]
async fn an_account_whose_key_weighs_too_little_needs_other_keys() {
    let (service, server, live, _database) = wallets().await;
    let taken = || service.wallet_needs_other_keys("p0".into());
    assert!(taken().await.unwrap());
    live.lock().unwrap().account["thresholds"]["med_threshold"] = json!(1);
    assert!(!taken().await.unwrap());
    let own = key("p0", "address");
    for signer in live.lock().unwrap().account["signers"]
        .as_array_mut()
        .unwrap()
    {
        if signer["key"] == own.as_str() {
            signer["weight"] = json!(0);
        }
    }
    assert!(taken().await.unwrap());
    server.reset().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(400))
        .mount(&server)
        .await;
    assert!(taken().await.is_err());
}

/// The reserve a removed signer frees holds an added one, unless something
/// of the account's is sponsored and may be that signer.
#[tokio::test]
async fn a_replaced_signer_frees_its_reserve_unless_it_may_be_sponsored() {
    let (service, _server, live, _database) = wallets().await;
    let asked = to_have(
        &[
            (key("p0", "address"), 1),
            (key("p1", "address"), 1),
            (recipient(), 1),
        ],
        2,
        3,
    );
    for (sponsored, selling, covered) in [
        // 2 XLM kept, and 200 stroops for the two operations.
        (0, "97.9999800", true),
        (0, "97.9999801", false),
        // 1.5 XLM kept, and 0.5 XLM for the new signer too.
        (1, "97.9999800", true),
        (1, "97.9999801", false),
    ] {
        {
            let mut live = live.lock().unwrap();
            live.account["num_sponsored"] = json!(sponsored);
            live.account["balances"][0]["selling_liabilities"] = json!(selling);
        }
        let created = service
            .create_multisig_signer_change("p0".into(), asked.clone())
            .await;
        assert_eq!(created.is_ok(), covered, "{sponsored} {selling}");
        if let Err(refusal) = created {
            assert!(refusal.to_string().contains("new signers' reserve"));
        }
    }
}

/// Refused before a session is stored: a change of nothing, of a permission
/// the account does not have, and one to more signers than an account
/// holds. An own key that still pays alone afterwards is warned of.
#[tokio::test]
async fn a_change_that_cannot_be_or_leaves_one_key_in_charge_says_so() {
    let (service, _server, _, _database) = wallets().await;
    let [p0, p1, p2] = ["p0", "p1", "p2"].map(|name| key(name, "address"));
    let change = |asked| service.create_multisig_signer_change("p0".into(), asked);
    let same = to_have(&[(p2.clone(), 1), (p0.clone(), 1), (p1.clone(), 1)], 2, 3);
    let refusal = change(same.clone()).await.unwrap_err().to_string();
    assert!(
        refusal.contains("already has these signers and this threshold"),
        "{refusal}"
    );
    let unknown = MultisigSignerChange {
        permission: Some("owner".into()),
        ..same
    };
    let refusal = change(unknown).await.unwrap_err().to_string();
    assert!(refusal.contains("no permission named owner"), "{refusal}");
    let many: Vec<(String, u64)> = (1..=21)
        .map(|seed| {
            let key = ed25519_dalek::SigningKey::from_bytes(&[seed; 32]).verifying_key();
            (stellar::address_of(key.as_bytes()), 1)
        })
        .collect();
    let refusal = change(to_have(&many, 2, 3)).await.unwrap_err().to_string();
    assert!(refusal.contains("at most"), "{refusal}");
    assert!(
        service
            .multisig_sessions("p0".into())
            .await
            .unwrap()
            .is_empty()
    );
    for (own, warning) in [
        (3, "alone could still pay from the account and change"),
        (2, "alone could still pay from the account."),
    ] {
        let created = change(to_have(&[(p0.clone(), own), (p1.clone(), 1)], 2, 3))
            .await
            .unwrap();
        assert!(warned(&created, warning), "{created:?}");
    }
}

/// A signer that is a hash or a pre-authorized transaction has no address a
/// new set could name: it stays, the review says so with its weight, and a
/// change it could then pay without is refused.
#[tokio::test]
async fn signers_no_address_names_stay_and_are_warned_of() {
    let (service, _server, live, _database) = wallets().await;
    let hashed = "XDRPF6NZRR7EEVO7ESIWUDXHAOMM2QSKIQQBJK6I2FB7YKDZES5UCLWD";
    let authorized = "TBU2RRGLXH3E5CQHTD3ODLDF2BWDCYUSSBLLZ5GNW7JXHDIYKXZWGTOG";
    {
        let mut live = live.lock().unwrap();
        let signers = live.account["signers"].as_array_mut().unwrap();
        signers.push(json!({"weight": 1, "key": hashed, "type": "sha256_hash"}));
        signers.push(json!({"weight": 1, "key": authorized, "type": "preauth_tx"}));
        live.account["subentry_count"] = json!(4);
    }
    let set = |threshold| {
        to_have(
            &[(key("p1", "address"), 2), (key("p2", "address"), 2)],
            threshold,
            4,
        )
    };
    let refusal = service
        .create_multisig_signer_change("p0".into(), set(2))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        refusal.contains("weigh 2 together: with a threshold of 2"),
        "{refusal}"
    );
    let created = service
        .create_multisig_signer_change("p0".into(), set(3))
        .await
        .unwrap();
    for signer in [hashed, authorized] {
        assert!(warned(&created, &format!("Signer {signer} is a hash")));
        assert!(warned(&created, "it stays, and still counts 1 toward"));
    }
    let change = created.change.unwrap();
    assert!(change.permissions.iter().all(|permission| {
        permission
            .signers
            .iter()
            .all(|signer| ![hashed, authorized].contains(&signer.signer.as_str()))
    }));
}

/// A change another signer wrote is taken only as Spectra writes one for
/// the account's signers now, at a fee no higher than one built here bids.
#[tokio::test]
async fn an_imported_change_is_held_to_the_account_as_it_is_now() {
    let (service, _server, live, _database) = wallets().await;
    let asked = to_have(
        &[(key("p1", "address"), 2), (key("p2", "address"), 2)],
        2,
        4,
    );
    let created = service
        .create_multisig_signer_change("p0".into(), asked)
        .await
        .unwrap();
    let stored = service.multisig_load(&created.id).await.unwrap();
    let SessionBody::Stellar(session) = &stored.body else {
        panic!("not a Stellar session");
    };
    let (proposal, _) = decoded(session).unwrap();
    service.discard_multisig(created.id).await.unwrap();
    let import = |proposal: &StellarProposal| {
        let envelope = STANDARD.encode(proposal.envelope(&[]).unwrap());
        service.import_multisig("p0".into(), envelope)
    };
    let StellarAction::SignerChange(operations) = &proposal.action else {
        panic!("not a change of signers");
    };
    let operations = operations.clone();
    assert_eq!(operations.len(), 2);
    let with = |operations: Vec<StellarSetOptions>| StellarProposal {
        action: StellarAction::SignerChange(operations),
        ..proposal.clone()
    };
    // The same end in another order, and with an operation to spare.
    for written in [
        vec![operations[1], operations[0]],
        vec![operations[0], operations[1], operations[1]],
    ] {
        let refusal = import(&with(written)).await.unwrap_err().to_string();
        assert!(refusal.contains("not as Spectra writes one"), "{refusal}");
    }
    // A threshold no signers' weights meet.
    let locked = with(vec![StellarSetOptions {
        high: Some(200),
        ..Default::default()
    }]);
    let refusal = import(&locked).await.unwrap_err().to_string();
    assert!(refusal.contains("no one could sign"), "{refusal}");
    let costly = StellarProposal {
        fee: 20_000_001,
        ..proposal.clone()
    };
    let refusal = import(&costly).await.unwrap_err().to_string();
    assert!(refusal.contains("above the 20000000 stroops"), "{refusal}");
    // Another signer of now, whom the change would keep unsaid.
    let signers = live.lock().unwrap().account["signers"].clone();
    live.lock().unwrap().account["signers"][0]["weight"] = json!(2);
    let refusal = import(&proposal).await.unwrap_err().to_string();
    assert!(refusal.contains("not as Spectra writes one"), "{refusal}");
    live.lock().unwrap().account["signers"] = signers;
    let imported = import(&proposal).await.unwrap();
    assert_eq!(imported.change, created.change);
    // Signed only while the account's signers are those it changes.
    live.lock().unwrap().account["thresholds"]["high_threshold"] = json!(2);
    let refusal = sign(&service, &imported, "p1")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        refusal.contains("signers or thresholds changed"),
        "{refusal}"
    );
}
