//! An XRP Ledger account's signer list as a node shows it (`account_info`
//! with `signer_lists`, in both API versions, from `xrp-multisig.json`), and
//! each rule a session is held to before it is built, signed or submitted.

use super::*;
use crate::registry::PaymentMemoKind;
use crate::secrets::backends::InMemorySecretStore;
use crate::secrets::wallet::store_seed_phrase;
use crate::send::payment_memo::PaymentMemo;
use crate::service::multisig::record_tests::poll;
use crate::store::wallet_domain::TransactionStatus;
use serde_json::Value;
use std::sync::Mutex;
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

const DISABLE_MASTER: u64 = 0x0010_0000;
/// The third account of the fixture's list, which no wallet here holds.
const THIRD: &str = "rN7n7otQDd6FczFgLdSqtcsAUxDkw6fzRH";
/// Ripple USD, which the token list names, and its issuer.
const RLUSD_ISSUER: &str = "rMxCKbEDwqr76QuheSUMdEGf4B9xJ8m5De";
const RLUSD: &str = "524C555344000000000000000000000000000000.rMxCKbEDwqr76QuheSUMdEGf4B9xJ8m5De";

fn fixture() -> Value {
    serde_json::from_str(include_str!("../../../tests/fixtures/xrp-multisig.json")).unwrap()
}

fn key(name: &str, field: &str) -> String {
    fixture()["keys"][name][field].as_str().unwrap().to_string()
}

fn recipient() -> String {
    fixture()["transactions"][0]["tx"]["Destination"]
        .as_str()
        .unwrap()
        .to_string()
}

/// What the loopback node holds: the account's flags, regular key, sequence
/// and list, its balance in the validated ledger (the open ledger's stays the
/// fixture's), the open ledger and its fee, each signer's own flags, every
/// method asked, the blobs submitted, the id a submission is accepted as,
/// unanswered without one, and what `tx` finds. `issuer` is Ripple USD's
/// issuer's account root and `lines` each holder's trust line to it.
struct Ledger {
    v2: bool,
    flags: u64,
    sequence: u64,
    balance: u64,
    ledger: u64,
    fee: u64,
    quorum: u64,
    listed: bool,
    regular_key: Option<String>,
    signer_flags: HashMap<String, u64>,
    recipient_absent: bool,
    issuer: Value,
    lines: HashMap<String, Value>,
    methods: Vec<String>,
    submitted: Vec<String>,
    accepted: Option<String>,
    found: Option<Value>,
}

/// The fixture's `account_info` answer for the account, as the ledger now
/// holds it, its list where `v2` puts it.
fn account_info(live: &Ledger, validated: bool) -> Value {
    let version = if live.v2 {
        "account_info_v2"
    } else {
        "account_info_v1"
    };
    let mut result = fixture()["rpc"][version]["response"]["result"].clone();
    result["ledger_index"] = json!(live.ledger);
    result["account_data"]["Flags"] = json!(live.flags);
    result["account_data"]["Sequence"] = json!(live.sequence);
    if validated {
        result["account_data"]["Balance"] = json!(live.balance.to_string());
    }
    let list = if live.v2 {
        &mut result["signer_lists"][0]
    } else {
        &mut result["account_data"]["signer_lists"][0]
    };
    list["SignerQuorum"] = json!(live.quorum);
    if !live.listed {
        result["account_data"]["OwnerCount"] = json!(0);
        let lists = if live.v2 {
            &mut result["signer_lists"]
        } else {
            &mut result["account_data"]["signer_lists"]
        };
        *lists = json!([]);
    }
    if let Some(regular) = &live.regular_key {
        result["account_data"]["RegularKey"] = json!(regular);
    }
    result
}

/// A holder's trust line to Ripple USD's issuer, as `account_lines` lists
/// it.
fn line(balance: &str) -> Value {
    json!({"account": RLUSD_ISSUER, "currency": &RLUSD[..40], "balance": balance,
        "limit": "1000", "limit_peer": "0"})
}

async fn node(v2: bool) -> (MockServer, Arc<Mutex<Ledger>>) {
    let account = key("p0", "address");
    let live = Arc::new(Mutex::new(Ledger {
        v2,
        flags: DISABLE_MASTER,
        sequence: 9,
        balance: 25_000_000,
        ledger: 94_999_990,
        fee: 10,
        quorum: 2,
        listed: true,
        regular_key: None,
        signer_flags: HashMap::new(),
        recipient_absent: false,
        issuer: json!({"Account": RLUSD_ISSUER, "Balance": "100000000", "Flags": 0,
            "OwnerCount": 0, "Sequence": 1}),
        lines: HashMap::from([(account.clone(), line("100")), (recipient(), line("10"))]),
        methods: Vec::new(),
        submitted: Vec::new(),
        accepted: None,
        found: None,
    }));
    let state = live.clone();
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(move |request: &Request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let mut live = state.lock().unwrap();
            let method = body["method"].as_str().unwrap().to_string();
            live.methods.push(method.clone());
            let params = &body["params"][0];
            let result = match method.as_str() {
                "server_info" => json!({"info": {"network_id": 0}}),
                "fee" => json!({"drops": {"open_ledger_fee": live.fee.to_string()}}),
                "server_state" => json!({"state": {"validated_ledger": {
                    "seq": live.ledger - 1, "reserve_base": 1_000_000, "reserve_inc": 200_000}}}),
                "account_info" if params["account"] == account.as_str() => {
                    account_info(&live, params["ledger_index"] == "validated")
                }
                "account_info" if params["account"] == RLUSD_ISSUER => {
                    json!({"account_data": live.issuer, "ledger_current_index": live.ledger})
                }
                "account_lines" => {
                    let lines = live.lines.get(params["account"].as_str().unwrap());
                    json!({"lines": lines.into_iter().collect::<Vec<_>>()})
                }
                "account_info"
                    if live.recipient_absent && params["account"] == recipient().as_str() =>
                {
                    json!({"error": "actNotFound", "status": "error"})
                }
                "account_info" => {
                    let address = params["account"].as_str().unwrap();
                    json!({"account_data": {"Account": address, "Balance": "30000000",
                        "Flags": live.signer_flags.get(address).copied().unwrap_or(0),
                        "OwnerCount": 0, "Sequence": 3},
                        "ledger_current_index": live.ledger})
                }
                "submit" => {
                    live.submitted
                        .push(params["tx_blob"].as_str().unwrap().into());
                    match &live.accepted {
                        Some(id) => json!({"engine_result": "tesSUCCESS", "accepted": true,
                            "tx_json": {"hash": id}}),
                        None => return ResponseTemplate::new(404),
                    }
                }
                "tx" => live
                    .found
                    .clone()
                    .unwrap_or(json!({"error": "txnNotFound", "status": "error"})),
                other => {
                    json!({"status": "error", "error_message": format!("unexpected {other}")})
                }
            };
            ResponseTemplate::new(200).set_body_json(json!({ "result": result }))
        })
        .mount(&server)
        .await;
    (server, live)
}

async fn service(
    endpoints: Vec<String>,
) -> (
    Arc<WalletService>,
    Arc<InMemorySecretStore>,
    crate::test_support::TempPath,
) {
    let service = WalletService::serving(vec![ChainEndpoints {
        capabilities: EndpointCapability::ALL.to_vec(),
        chain_id: Chain::Xrp,
        endpoints,
    }])
    .unwrap();
    let db = crate::test_support::temp_path("xrp-multisig.sqlite");
    service.opened(db.to_string_lossy().into()).await.unwrap();
    let secrets = Arc::new(InMemorySecretStore::new());
    service.set_secret_store(secrets.clone());
    (service, secrets, db)
}

/// A wallet holding fixture key `name`'s phrase, at its address.
async fn key_wallet(service: &WalletService, secrets: &InMemorySecretStore, name: &str) {
    let path = crate::derivation::path::default_path_from_catalog(Chain::Xrp).unwrap();
    let address = key(name, "address");
    let derived = crate::derivation::dispatch::derive_for_chain(
        Chain::Xrp,
        &key(name, "phrase"),
        &path,
        None,
        None,
        None,
        crate::derivation::types::Wants::ADDRESS,
    )
    .unwrap();
    assert_eq!(derived.address.as_deref(), Some(address.as_str()));
    service
        .upsert_wallet(WalletState::single_address(
            name,
            name,
            Chain::Xrp,
            address,
            Some(path),
            false,
        ))
        .await
        .unwrap();
    store_seed_phrase(
        secrets,
        name,
        &key(name, "phrase"),
        &Default::default(),
        None,
    )
    .unwrap();
}

/// The account (p0's key, its master disabled) and the list's p1 and p2.
async fn wallets(
    v2: bool,
) -> (
    Arc<WalletService>,
    MockServer,
    Arc<Mutex<Ledger>>,
    crate::test_support::TempPath,
) {
    let (server, live) = node(v2).await;
    let (service, database) = wallets_at(&[&server]).await;
    (service, server, live, database)
}

async fn wallets_at(
    servers: &[&MockServer],
) -> (Arc<WalletService>, crate::test_support::TempPath) {
    let endpoints = servers.iter().map(|server| server.uri()).collect();
    let (service, secrets, database) = service(endpoints).await;
    for name in ["p0", "p1", "p2"] {
        key_wallet(&service, &secrets, name).await;
    }
    (service, database)
}

fn spend() -> MultisigSpend {
    MultisigSpend {
        asset: None,
        to_address: recipient(),
        amount: "1".into(),
        fee_rate: None,
        expires_in_secs: None,
        memo: Some(PaymentMemo {
            kind: PaymentMemoKind::DestinationTag,
            value: "7".into(),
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

fn signed(session: &MultisigSession) -> Vec<String> {
    session
        .signers
        .iter()
        .filter(|signer| signer.signed)
        .map(|signer| signer.signer.clone())
        .collect()
}

#[tokio::test]
async fn the_signer_list_and_a_disabled_master_key_read_from_either_api_version() {
    for v2 in [false, true] {
        let (service, _server, _, _database) = wallets(v2).await;
        let account = service.multisig_account("p0".into()).await.unwrap();
        // The master key signs for nothing: only the list is a permission.
        let [listed] = account.permissions.as_slice() else {
            panic!("{account:?}");
        };
        assert_eq!(listed.name, "signer list");
        assert_eq!(listed.threshold, 2);
        assert_eq!(
            listed
                .signers
                .iter()
                .map(|signer| (signer.signer.as_str(), signer.weight))
                .collect::<Vec<_>>(),
            [
                (key("p1", "address").as_str(), 1),
                ("rN7n7otQDd6FczFgLdSqtcsAUxDkw6fzRH", 2),
                (key("p2", "address").as_str(), 1),
            ]
        );
        assert_eq!(account.signer_wallet_ids, ["p1", "p2"]);
        assert_eq!(account.warnings.len(), 1, "{v2}");
        assert!(
            account.warnings[0]
                .to_string()
                .contains("master key is disabled")
        );
    }
}

/// A signer list alone takes nothing from the account's own key: only a
/// disabled master key does.
#[tokio::test]
async fn an_account_whose_master_key_is_disabled_needs_other_keys() {
    let (service, _server, live, _database) = wallets(false).await;
    assert!(service.wallet_needs_other_keys("p0".into()).await.unwrap());
    live.lock().unwrap().flags = 0;
    assert!(!service.wallet_needs_other_keys("p0".into()).await.unwrap());
}

#[tokio::test]
async fn an_ordinary_send_is_refused_before_it_is_built_once_the_master_key_is_disabled() {
    let (service, _server, live, _database) = wallets(false).await;
    let refusal = service
        .build_send(crate::send::SendExecutionRequest {
            token_standard: None,
            chain_id: Chain::Xrp,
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
    assert!(refusal.contains("master key is disabled"), "{refusal}");
    assert!(service.list_sends().await.unwrap().is_empty());
    // An account whose master key still signs passes.
    live.lock().unwrap().flags = 0;
    service
        .validate_xrp_master_key(Chain::Xrp, &key("p0", "address"))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_session_fixes_its_sequence_fee_tag_and_last_ledger_when_built() {
    let (service, _server, _, _database) = wallets(false).await;
    let created = service.create_multisig("p0".into(), spend()).await.unwrap();
    assert_eq!(created.scheme, MultisigScheme::XrplSignerList);
    assert_eq!(created.sequence.as_deref(), Some("9"));
    // One base fee for the transaction and one for each of the list's three
    // signers.
    assert_eq!(created.fee, "40");
    // An hour of ledgers, about four seconds each.
    assert_eq!(created.expires_at_height, Some(94_999_990 + 900));
    let [output] = created.outputs.as_slice() else {
        panic!("{created:?}");
    };
    assert_eq!(output.address, recipient());
    assert_eq!(output.value, "1000000");
    assert_eq!(output.memo.as_deref(), Some("7"));
    assert_eq!((created.threshold, created.signed_weight), (2, 0));
    assert!(!created.complete);
    assert_eq!(
        service.multisig_sessions("p0".into()).await.unwrap(),
        [created]
    );
}

/// The ledger fails a payment that would create its destination with less
/// than the base reserve, and keeps the fee: such a session is not built,
/// and one that delivers the reserve is.
#[tokio::test]
async fn a_session_that_cannot_create_its_destination_is_refused() {
    let (service, _server, live, _database) = wallets(false).await;
    live.lock().unwrap().recipient_absent = true;
    let below = MultisigSpend {
        asset: None,
        amount: "0.999999".into(),
        ..spend()
    };
    let error = service
        .create_multisig("p0".into(), below)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("is not on the network yet"), "{error}");
    assert!(
        service
            .multisig_sessions("p0".into())
            .await
            .unwrap()
            .is_empty()
    );
    service.create_multisig("p0".into(), spend()).await.unwrap();
}

#[tokio::test]
async fn a_submission_short_of_the_quorum_or_counting_a_disabled_signer_is_refused() {
    let (service, _server, live, _database) = wallets(false).await;
    let created = service.create_multisig("p0".into(), spend()).await.unwrap();
    let by_p1 = sign(&service, &created, "p1").await.unwrap();
    assert_eq!(signed(&by_p1), [key("p1", "address")]);
    let refusal = service
        .submit_multisig(created.id.clone())
        .await
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("do not yet meet"), "{refusal}");
    // A signer whose master key is disabled since it signed no longer counts.
    let complete = sign(&service, &by_p1, "p2").await.unwrap();
    assert!(complete.complete);
    live.lock()
        .unwrap()
        .signer_flags
        .insert(key("p1", "address"), DISABLE_MASTER);
    let refusal = service
        .submit_multisig(created.id.clone())
        .await
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("disabled since it signed"), "{refusal}");
    assert!(!live.lock().unwrap().methods.iter().any(|m| m == "submit"));
    let stored = service.multisig_session(created.id).await.unwrap();
    assert_eq!(stored.submitted_txid, None);
}

#[tokio::test]
async fn a_signer_whose_own_master_key_is_disabled_cannot_sign() {
    let (service, _server, live, _database) = wallets(false).await;
    let created = service.create_multisig("p0".into(), spend()).await.unwrap();
    live.lock()
        .unwrap()
        .signer_flags
        .insert(key("p2", "address"), DISABLE_MASTER);
    let refusal = sign(&service, &created, "p2")
        .await
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("cannot sign as a signer"), "{refusal}");
    let stored = service.multisig_session(created.id).await.unwrap();
    assert!(signed(&stored).is_empty());
}

#[tokio::test]
async fn a_session_is_refused_once_its_list_sequence_or_last_ledger_moved_on() {
    let (service, _server, live, _database) = wallets(false).await;
    let created = service.create_multisig("p0".into(), spend()).await.unwrap();
    type Change = fn(&mut Ledger);
    let changes: [(Change, Change, &str); 3] = [
        (|l| l.quorum = 1, |l| l.quorum = 2, "signer list changed"),
        (|l| l.sequence = 10, |l| l.sequence = 9, "sequence moved on"),
        (
            |l| l.ledger += 1_000,
            |l| l.ledger -= 1_000,
            "last ledger has passed",
        ),
    ];
    for (change, restore, expected) in changes {
        change(&mut live.lock().unwrap());
        let refusal = sign(&service, &created, "p1")
            .await
            .unwrap_err()
            .to_string();
        assert!(refusal.contains(expected), "{refusal}");
        restore(&mut live.lock().unwrap());
    }
    let stored = service.multisig_session(created.id).await.unwrap();
    assert!(signed(&stored).is_empty());
    // Restored, the same session signs.
    sign(&service, &stored, "p1").await.unwrap();
}

/// rippled charges a multi-signed transaction the open ledger's fee once
/// and once more for each signature it carries; a session pays for its
/// whole list, and that total is held to the ceiling a single payment's fee
/// is (before, a per-signature fee under the ceiling was multiplied past it
/// unchecked).
#[tokio::test]
async fn a_session_whose_whole_fee_passes_the_ceiling_is_not_built() {
    let (service, _server, live, _database) = wallets(false).await;
    // The transaction and the list's three signers: four fees, each one
    // under the ceiling.
    live.lock().unwrap().fee = 500_001;
    let refusal = service
        .create_multisig("p0".into(), spend())
        .await
        .unwrap_err()
        .to_string();
    assert!(
        refusal.contains("2000004 drops, above the 2000000 drops"),
        "{refusal}"
    );
    assert!(
        service
            .multisig_sessions("p0".into())
            .await
            .unwrap()
            .is_empty()
    );
    live.lock().unwrap().fee = 500_000;
    let created = service.create_multisig("p0".into(), spend()).await.unwrap();
    assert_eq!(created.fee, "2000000");
}

/// A session pays from the balance and the reserve of one read of the
/// validated ledger (before, the balance came from the open-ledger read of
/// the account's policy, so a balance the validated ledger did not hold
/// could fund it).
#[tokio::test]
async fn a_session_is_funded_from_one_read_of_the_validated_ledger() {
    let (service, _server, live, _database) = wallets(false).await;
    // 1 XRP and its 40-drop fee above the 1.2 XRP reserve (the base and
    // one owned object) is enough; a drop less is not, though the open
    // ledger shows 25 XRP.
    live.lock().unwrap().balance = 2_200_039;
    let refusal = service
        .create_multisig("p0".into(), spend())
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
    live.lock().unwrap().balance = 2_200_040;
    service.create_multisig("p0".into(), spend()).await.unwrap();
}

/// The account's funds and the destination are read again before each
/// signature and the submission, as an ordinary send's are before it is
/// signed (before, only when the session was built): a payment the ledger
/// would fail while charging its fee is neither signed nor submitted.
#[tokio::test]
async fn funds_and_the_destination_are_read_again_before_each_signature_and_the_submission() {
    let (service, _server, live, _database) = wallets(false).await;
    let created = service.create_multisig("p0".into(), spend()).await.unwrap();
    live.lock().unwrap().balance = 2_200_039;
    let refusal = sign(&service, &created, "p1")
        .await
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("Insufficient funds"), "{refusal}");
    live.lock().unwrap().balance = 2_200_040;
    let by_p1 = sign(&service, &created, "p1").await.unwrap();
    let complete = sign(&service, &by_p1, "p2").await.unwrap();
    assert!(complete.complete);
    live.lock().unwrap().balance = 2_200_039;
    let refusal = service
        .submit_multisig(created.id.clone())
        .await
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("Insufficient funds"), "{refusal}");
    assert!(!live.lock().unwrap().methods.iter().any(|m| m == "submit"));
    // A payment below the base reserve, whose destination was deleted
    // since the session was built, would not create it.
    live.lock().unwrap().balance = 25_000_000;
    let small = service
        .create_multisig(
            "p0".into(),
            MultisigSpend {
                asset: None,
                amount: "0.5".into(),
                ..spend()
            },
        )
        .await
        .unwrap();
    live.lock().unwrap().recipient_absent = true;
    let refusal = sign(&service, &small, "p1").await.unwrap_err().to_string();
    assert!(refusal.contains("is not on the network yet"), "{refusal}");
    assert!(signed(&service.multisig_session(small.id).await.unwrap()).is_empty());
}

/// A blob another signer wrote is held to what a session built here is:
/// its fee to the ceiling and its payment to the funds the ledger holds
/// now, before it is stored, signed or submitted (before, neither was
/// checked).
#[tokio::test]
async fn an_imported_payment_is_held_to_the_fee_ceiling_and_the_funds() {
    let (service, _server, live, _database) = wallets(false).await;
    let created = service.create_multisig("p0".into(), spend()).await.unwrap();
    let (mut payment, unsigned) = xrp::decode(&hex::decode(&created.data).unwrap()).unwrap();
    payment.fee_drops = MAX_FEE_DROPS + 1;
    let inflated = hex::encode_upper(payment.blob(&unsigned).unwrap());
    let refusal = service
        .import_multisig("p0".into(), inflated.clone())
        .await
        .unwrap_err()
        .to_string();
    assert!(
        refusal.contains("2000001 drops, above the 2000000 drops"),
        "{refusal}"
    );
    // Stored as it is, it is neither signed nor submitted.
    let mut stored = service.multisig_load(&created.id).await.unwrap();
    let SessionBody::Xrp(session) = &mut stored.body else {
        panic!("not an XRP session");
    };
    session.blob = inflated;
    service.multisig_save(&stored).await.unwrap();
    let inflated = service.multisig_session(created.id.clone()).await.unwrap();
    let refusal = sign(&service, &inflated, "p1")
        .await
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("above the 2000000 drops"), "{refusal}");
    let refusal = service
        .submit_multisig(created.id.clone())
        .await
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("above the 2000000 drops"), "{refusal}");
    // A payment the balance no longer covers is not imported.
    service.discard_multisig(created.id).await.unwrap();
    live.lock().unwrap().balance = 2_200_039;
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

/// A session p1 and p2 signed, which meets its quorum.
async fn complete(service: &WalletService) -> MultisigSession {
    let created = service.create_multisig("p0".into(), spend()).await.unwrap();
    let by_p1 = sign(service, &created, "p1").await.unwrap();
    sign(service, &by_p1, "p2").await.unwrap()
}

/// A submission is in the history before it is sent, so one no node
/// answered is followed: until its outcome is known the session takes no
/// more signatures, which would make it another transaction, and is
/// submitted again only as it was, under the one record. The record is then
/// polled to its end.
#[tokio::test]
async fn a_submission_is_recorded_and_followed() {
    use crate::store::persistence_models::TransactionFailure;
    let (service, _server, live, _database) = wallets(false).await;
    let session = complete(&service).await;
    let id = session.transaction_id.clone();
    let record = || async {
        let history = service.fetch_all_history_records().await.unwrap();
        let [record] = history.as_slice() else {
            panic!("{history:?}");
        };
        record.clone()
    };
    let submit = || service.submit_multisig(session.id.clone());
    submit().await.unwrap_err();
    let pending = record().await;
    assert_eq!(pending.id, session.id);
    assert_eq!(pending.wallet_id.as_deref(), Some("p0"));
    assert_eq!(
        (pending.amount.as_str(), pending.address.clone()),
        ("1", recipient())
    );
    assert_eq!(pending.transaction_hash.as_ref(), Some(&id));
    assert_eq!(pending.status, TransactionStatus::Pending);
    assert_eq!(
        pending.failure_reason,
        Some(TransactionFailure::SubmissionOutcomeUnknown)
    );
    let unknown = unresolved().to_string();
    let shown = service.multisig_session(session.id.clone()).await.unwrap();
    assert_eq!(shown.notice.unwrap().to_string(), unknown);
    assert!(!shown.takes_signatures && shown.submitted_txid.is_none());
    let refusals = [
        sign(&service, &session, "p1").await.unwrap_err(),
        service
            .import_multisig("p0".into(), session.data.clone())
            .await
            .unwrap_err(),
    ];
    assert_eq!(
        refusals.map(|refusal| refusal.to_string()),
        [unknown.clone(), unknown]
    );

    // Accepted as another transaction, it is still not known to be out.
    live.lock().unwrap().accepted = Some("AB".repeat(32));
    submit().await.unwrap_err();
    assert_eq!(record().await, pending);
    live.lock().unwrap().accepted = Some(id.clone());
    let submitted = submit().await.unwrap();
    assert_eq!(submitted.submitted_txid.as_ref(), Some(&id));
    assert_eq!(submitted.notice, None);
    let accepted = record().await;
    assert_eq!(
        (accepted.id, accepted.failure_reason),
        (session.id.clone(), None)
    );
    assert_eq!(
        live.lock().unwrap().submitted,
        vec![session.data.clone(); 3]
    );
    assert_eq!(
        submit().await.unwrap_err().to_string(),
        "This session was already submitted."
    );

    assert!(poll(&service, Chain::Xrp).await.is_empty());
    live.lock().unwrap().found = Some(json!({"hash": id, "ledger_index": 95_000_010,
        "validated": true, "meta": {"TransactionResult": "tesSUCCESS"}}));
    assert_eq!(
        poll(&service, Chain::Xrp).await,
        [TransactionStatus::Confirmed]
    );
}

/// A submission nothing finds closes as expired by its own session's
/// transaction, on the proof a single-key payment's takes: enough time for
/// its ledgers, and two nodes whose validated ledger is past its last with
/// the account's sequence unused. Where the record follows another
/// transaction it stays pending, and the session, which is the proof, is
/// kept until the record settles.
#[tokio::test]
async fn a_submission_closes_as_expired_only_on_its_sessions_proof() {
    use crate::store::persistence_models::TransactionFailure;
    let (first, live) = node(false).await;
    let (second, other) = node(false).await;
    let (service, _database) = wallets_at(&[&first, &second]).await;
    let session = complete(&service).await;
    for ledger in [&live, &other] {
        ledger.lock().unwrap().accepted = Some(session.transaction_id.clone());
    }
    service.submit_multisig(session.id.clone()).await.unwrap();
    let last = session.expires_at_height.unwrap();
    for ledger in [&live, &other] {
        ledger.lock().unwrap().ledger = last;
    }
    // Its 900 ledgers take 1,755 seconds at the least.
    let backdate = |seconds: f64| {
        let (service, id) = (&service, &session.id);
        async move {
            let mut stored = service.multisig_load(id).await.unwrap();
            stored.created_at -= seconds;
            service.multisig_save(&stored).await.unwrap();
        }
    };
    backdate(1_700.0).await;
    assert!(poll(&service, Chain::Xrp).await.is_empty());
    backdate(60.0).await;
    let gaps: [(fn(&mut Ledger), fn(&mut Ledger)); 2] = [
        (|ledger| ledger.ledger -= 1, |ledger| ledger.ledger += 1),
        (|ledger| ledger.sequence = 10, |ledger| ledger.sequence = 9),
    ];
    for (gap, whole) in gaps {
        gap(&mut other.lock().unwrap());
        assert!(poll(&service, Chain::Xrp).await.is_empty());
        whole(&mut other.lock().unwrap());
    }
    let record = || async { service.history_record(&session.id).await.unwrap().unwrap() };
    let own = record().await;
    let mut of_another = own.clone();
    of_another.transaction_hash = Some("AB".repeat(32));
    service.save_send_record(of_another).await.unwrap();
    assert!(poll(&service, Chain::Xrp).await.is_empty());
    service.save_send_record(own).await.unwrap();
    let refusal = service
        .discard_multisig(session.id.clone())
        .await
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("cannot be discarded"), "{refusal}");

    assert_eq!(
        poll(&service, Chain::Xrp).await,
        [TransactionStatus::Failed]
    );
    assert_eq!(
        record().await.failure_reason,
        Some(TransactionFailure::Expired)
    );
    service.discard_multisig(session.id.clone()).await.unwrap();
}

/// A session pays someone who can spend what it sends: an address no one
/// holds, the account itself and a text that is no address are each refused
/// for what they are, before the ledger is read.
#[tokio::test]
async fn a_session_paying_no_one_or_itself_is_not_built() {
    let (service, _server, live, _database) = wallets(false).await;
    live.lock().unwrap().methods.clear();
    for (to, why) in [
        (
            "rrrrrrrrrrrrrrrrrrrrBZbvji".to_string(),
            "The recipient's address belongs to no one: what is sent to it is destroyed.".into(),
        ),
        (
            format!(" {} ", key("p0", "address")),
            "The recipient is this wallet's own address.".into(),
        ),
        (
            "nobody".into(),
            format!(
                "Not an address on {}: nobody",
                Chain::Xrp.chain_display_name()
            ),
        ),
    ] {
        let refused = service
            .create_multisig(
                "p0".into(),
                MultisigSpend {
                    asset: None,
                    to_address: to,
                    ..spend()
                },
            )
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(refused, why);
    }
    assert!(live.lock().unwrap().methods.is_empty());
    let kept = service.multisig_sessions("p0".into()).await.unwrap();
    assert!(kept.is_empty());
}

/// A session's review warns of its fee as a single-key review does.
#[tokio::test]
async fn a_session_whose_fee_is_a_tenth_of_its_payment_says_so() {
    let (service, _server, _, _database) = wallets(false).await;
    // The fee is 40 drops.
    for (amount, warns) in [("0.0004", true), ("0.000401", false)] {
        let session = service
            .create_multisig(
                "p0".into(),
                MultisigSpend {
                    asset: None,
                    amount: amount.into(),
                    ..spend()
                },
            )
            .await
            .unwrap();
        let stated: Vec<_> = session
            .warnings
            .iter()
            .map(|warning| match warning {
                ReviewWarning::HighFee {
                    fee,
                    amount,
                    symbol,
                    ..
                } => (fee.as_str(), amount.as_str(), symbol.as_str()),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(stated, [("0.00004", amount, "XRP")][..usize::from(warns)]);
        service.discard_multisig(session.id).await.unwrap();
    }
}

fn token_spend(amount: &str) -> MultisigSpend {
    MultisigSpend {
        asset: Some(RLUSD.into()),
        amount: amount.into(),
        ..spend()
    }
}

/// A payment of an issued currency carries the amount and, where the issuer
/// takes a fee on each transfer, the most that leaves the account; both are
/// read back from the transaction, in the token's unit, and its two
/// signatures submit it.
#[tokio::test]
async fn an_issued_currency_is_paid_with_its_issuers_fee_on_top() {
    let (service, _server, live, _database) = wallets(false).await;
    let plain = service
        .create_multisig("p0".into(), token_spend("2.5"))
        .await
        .unwrap();
    let [output] = plain.outputs.as_slice() else {
        panic!("{plain:?}");
    };
    assert_eq!(output.address, recipient());
    assert_eq!(output.asset.as_deref(), Some(RLUSD));
    assert_eq!(output.value, "2500000000000000");
    assert_eq!(output.amount.as_deref(), Some("2.5"));
    assert_eq!(output.symbol.as_deref(), Some("RLUSD"));
    assert_eq!(output.memo.as_deref(), Some("7"));
    assert!(output.warnings.is_empty());
    assert_eq!(plain.fee, "40");
    assert_eq!(plain.change, None);

    live.lock().unwrap().issuer["TransferRate"] = json!(1_002_000_000);
    let session = service
        .create_multisig("p0".into(), token_spend("2.5"))
        .await
        .unwrap();
    let [output] = session.outputs.as_slice() else {
        panic!("{session:?}");
    };
    assert_eq!(output.amount.as_deref(), Some("2.5"));
    assert_eq!(
        output.warnings[0].to_string(),
        "Up to 2.505 of the token leaves the account: its issuer takes a fee on each transfer."
    );
    // The first was planned under another fee: it is signed no more.
    let refusal = sign(&service, &plain, "p1").await.unwrap_err().to_string();
    assert!(refusal.contains("issuer fee changed"), "{refusal}");
    let by_p1 = sign(&service, &session, "p1").await.unwrap();
    let complete = sign(&service, &by_p1, "p2").await.unwrap();
    live.lock().unwrap().accepted = Some(complete.transaction_id.clone());
    let sent = service.submit_multisig(session.id).await.unwrap();
    assert_eq!(sent.submitted_txid, Some(complete.transaction_id));
    assert_eq!(live.lock().unwrap().submitted, [complete.data]);
}

/// What an ordinary send of a token is refused for, a session is: no trust
/// line on either side, a freeze, a missing authorization, a recipient's
/// limit, too small a balance with the issuer's fee, an amount the ledger
/// or its fifteen places cannot hold, and a token the wallet does not
/// track. Each is read again before a signature and the submission.
#[tokio::test]
async fn a_token_payment_the_ledger_would_fail_is_refused() {
    let (service, _server, live, _database) = wallets(false).await;
    let build = |amount: &str| service.create_multisig("p0".into(), token_spend(amount));
    let session = build("2.5").await.unwrap();
    let account = key("p0", "address");
    type Change = Box<dyn Fn(&mut Ledger)>;
    let set = |holder: &str, field: &'static str, value: Value| -> Change {
        let holder = holder.to_string();
        Box::new(move |ledger| ledger.lines.get_mut(&holder).unwrap()[field] = value.clone())
    };
    let drop_line = |holder: &str| -> Change {
        let holder = holder.to_string();
        Box::new(move |ledger| {
            ledger.lines.remove(&holder);
        })
    };
    let authorizes: Change = Box::new(|ledger| ledger.issuer["Flags"] = json!(0x0004_0000));
    let cases: Vec<(Change, &str)> = vec![
        (
            drop_line(&account),
            "This wallet has no trust line for the token",
        ),
        (
            drop_line(&recipient()),
            "The recipient has no trust line for the token",
        ),
        (
            set(&account, "freeze_peer", json!(true)),
            "The token's issuer has frozen it for this wallet",
        ),
        (
            set(&recipient(), "limit", json!("12.4")),
            "The recipient's trust line limit leaves no room for this amount",
        ),
        (
            set(&account, "balance", json!("2.4")),
            "Insufficient token balance",
        ),
        (
            authorizes,
            "The token's issuer has not authorized this wallet to hold it",
        ),
    ];
    for (change, expected) in cases {
        let (lines, issuer) = {
            let ledger = live.lock().unwrap();
            (ledger.lines.clone(), ledger.issuer.clone())
        };
        change(&mut live.lock().unwrap());
        let refusals = [
            build("2.5").await.unwrap_err(),
            sign(&service, &session, "p1").await.unwrap_err(),
            service
                .import_multisig("p0".into(), session.data.clone())
                .await
                .unwrap_err(),
        ];
        assert_eq!(refusals.map(|refusal| refusal.to_string()), [expected; 3]);
        let mut ledger = live.lock().unwrap();
        (ledger.lines, ledger.issuer) = (lines, issuer);
    }
    for (amount, expected) in [
        ("0", "at most 16 significant digits"),
        ("1.23456789012345678", "at most 16 significant digits"),
        ("0.0000000000000001", "more than the 15 decimal places"),
    ] {
        let refusal = build(amount).await.unwrap_err().to_string();
        assert!(refusal.contains(expected), "{amount}: {refusal}");
    }
    let other = format!("USD.{RLUSD_ISSUER}");
    let untracked = MultisigSpend {
        asset: Some(other.clone()),
        ..token_spend("1")
    };
    let expected = format!(
        "{other} on {} is not a token this wallet tracks",
        Chain::Xrp.chain_display_name()
    );
    let refusal = service.create_multisig("p0".into(), untracked).await;
    assert_eq!(refusal.unwrap_err().to_string(), expected);
    // So is a payment of one another signer wrote.
    let (mut payment, unsigned) = xrp::decode(&hex::decode(&session.data).unwrap()).unwrap();
    let XrpAction::Payment { amount, .. } = &mut payment.action else {
        panic!("a payment");
    };
    let PaymentAmount::Issued(amount) = amount else {
        panic!("an issued currency");
    };
    amount.issue = crate::registry::xrpl_amount::XrplIssue::parse(&other).unwrap();
    let data = hex::encode_upper(payment.blob(&unsigned).unwrap());
    let refusal = service.import_multisig("p0".into(), data).await;
    assert_eq!(refusal.unwrap_err().to_string(), expected);
}

fn signer_change(signers: &[(&str, u64)], threshold: u64) -> MultisigSignerChange {
    MultisigSignerChange {
        permission: None,
        signers: signers
            .iter()
            .map(|(signer, weight)| MultisigSignerWeight {
                signer: signer.to_string(),
                weight: *weight,
            })
            .collect(),
        threshold,
        high_threshold: None,
        expires_in_secs: None,
    }
}

fn warnings(session: &MultisigSession) -> Vec<String> {
    let change = session.change.as_ref().expect("a signer change");
    change.warnings.iter().map(ToString::to_string).collect()
}

/// The account's list signs its own replacement: the review reads the list
/// before and after from the transaction, and the submission is recorded as
/// a change of signers.
#[tokio::test]
async fn a_signer_list_is_replaced_by_its_own_signers() {
    let (service, _server, live, _database) = wallets(false).await;
    live.lock().unwrap().regular_key = Some(RLUSD_ISSUER.into());
    let (p1, p2, new) = (key("p1", "address"), key("p2", "address"), recipient());
    let session = service
        .create_multisig_signer_change("p0".into(), signer_change(&[(&p2, 2), (&new, 1)], 2))
        .await
        .unwrap();
    assert!(session.outputs.is_empty());
    assert_eq!((session.threshold, session.fee.as_str()), (2, "40"));
    let change = session.change.as_ref().unwrap();
    let [list] = change.permissions.as_slice() else {
        panic!("{change:?}");
    };
    assert_eq!(list.name, SIGNER_LIST);
    assert_eq!((list.threshold_before, list.threshold), (Some(2), Some(2)));
    let mut weights: Vec<_> = list
        .signers
        .iter()
        .map(|signer| (signer.signer.as_str(), signer.weight_before, signer.weight))
        .collect();
    weights.sort_unstable();
    let mut expected = [
        (p1.as_str(), 1, 0),
        (THIRD, 2, 0),
        (p2.as_str(), 1, 2),
        (new.as_str(), 0, 1),
    ];
    expected.sort_unstable();
    assert_eq!(weights, expected);
    // The master key is disabled, so only the regular key signs beside it.
    let warned = warnings(&session);
    assert_eq!(
        warned[0],
        format!("The account's regular key, {RLUSD_ISSUER}, still signs for it alone.")
    );
    assert!(!warned.iter().any(|warning| warning.contains("master key")));

    let by_p1 = sign(&service, &session, "p1").await.unwrap();
    let complete = sign(&service, &by_p1, "p2").await.unwrap();
    assert!(complete.complete);
    let (transaction, _) = xrp::decode(&hex::decode(&complete.data).unwrap()).unwrap();
    assert_eq!(
        transaction.action,
        XrpAction::SignerList {
            quorum: 2,
            entries: vec![
                (crate::send::xrp::account_id(&p2).unwrap(), 2),
                (crate::send::xrp::account_id(&new).unwrap(), 1),
            ],
        }
    );
    live.lock().unwrap().accepted = Some(complete.transaction_id.clone());
    service.submit_multisig(session.id.clone()).await.unwrap();
    assert_eq!(live.lock().unwrap().submitted, [complete.data]);
    let record = service.history_record(&session.id).await.unwrap().unwrap();
    assert_eq!(
        record.kind,
        crate::store::wallet_domain::TransactionKind::ChangeSigners
    );
}

/// An account with no list yet gets its first one signed by its own key
/// alone, for one signature's fee: another wallet, on the new list or not,
/// cannot sign it, and no payment is built there. The master key goes on
/// signing alone, which the review says.
#[tokio::test]
async fn a_first_signer_list_is_signed_by_the_accounts_own_key() {
    for v2 in [false, true] {
        let (service, _server, live, _database) = wallets(v2).await;
        {
            let mut ledger = live.lock().unwrap();
            ledger.listed = false;
            ledger.flags = 0;
        }
        let refusal = service.create_multisig("p0".into(), spend()).await;
        assert_eq!(
            refusal.unwrap_err().to_string(),
            "This account has no signer list: its own key signs for it alone."
        );
        let (p1, p2) = (key("p1", "address"), key("p2", "address"));
        let asked = signer_change(&[(&p1, 1), (&p2, 1)], 2);
        let session = service
            .create_multisig_signer_change("p0".into(), asked)
            .await
            .unwrap();
        assert_eq!((session.threshold, session.fee.as_str()), (1, "10"));
        let own: Vec<_> = session
            .signers
            .iter()
            .map(|signer| (signer.signer.clone(), signer.wallet_id.as_deref()))
            .collect();
        assert_eq!(own, [(key("p0", "address"), Some("p0"))]);
        let list = &session.change.as_ref().unwrap().permissions[0];
        assert_eq!((list.threshold_before, list.threshold), (None, Some(2)));
        assert_eq!(
            warnings(&session)[0],
            "The account's master key still signs for it alone."
        );
        let refusal = sign(&service, &session, "p1").await.unwrap_err();
        assert_eq!(
            refusal.to_string(),
            "p1 cannot sign this: the account has no signer list yet, so only its own key does."
        );
        let refusal = service.submit_multisig(session.id.clone()).await;
        assert_eq!(
            refusal.unwrap_err().to_string(),
            "The account's own key has not signed the session yet."
        );
        let complete = sign(&service, &session, "p0").await.unwrap();
        assert!(complete.complete);
        assert_eq!(complete.review_digest, session.review_digest);
        let refusal = sign(&service, &complete, "p0").await.unwrap_err();
        assert_eq!(
            refusal.to_string(),
            "This signer already signed the session."
        );
        // The signed copy reads back as the same session.
        service.discard_multisig(session.id).await.unwrap();
        let unsigned = service
            .import_multisig("p0".into(), session.data.clone())
            .await
            .unwrap();
        assert!(!unsigned.complete);
        let joined = service
            .import_multisig("p0".into(), complete.data.clone())
            .await
            .unwrap();
        assert_eq!(joined.id, unsigned.id);
        assert_eq!(
            (joined.data, joined.complete),
            (complete.data.clone(), true)
        );
        live.lock().unwrap().accepted = Some(complete.transaction_id.clone());
        let sent = service.submit_multisig(joined.id).await.unwrap();
        assert_eq!(sent.submitted_txid, Some(complete.transaction_id));
    }
}

/// Removing the list is refused where nobody could sign for the account
/// afterwards, and says who does where someone can.
#[tokio::test]
async fn a_signer_list_is_removed_only_where_another_key_signs() {
    let (service, _server, live, _database) = wallets(false).await;
    let remove = || service.create_multisig_signer_change("p0".into(), signer_change(&[], 0));
    let refusal = remove().await.unwrap_err().to_string();
    assert_eq!(
        refusal,
        "The account's master key is disabled and it has no regular key: without its signer list no one could sign for it."
    );
    live.lock().unwrap().flags = 0;
    let session = remove().await.unwrap();
    let list = &session.change.as_ref().unwrap().permissions[0];
    assert_eq!((list.threshold_before, list.threshold), (Some(2), None));
    assert_eq!(
        warnings(&session),
        [
            "With its signer list removed, only the account's own keys sign for it.",
            "The account's master key still signs for it alone.",
        ]
    );
    // The key it leaves was disabled since: no one signs the removal.
    live.lock().unwrap().flags = DISABLE_MASTER;
    let refusal = sign(&service, &session, "p1")
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(
        refusal,
        "The account's master or regular key changed since this session was built; build it again."
    );
    let refusal = service
        .import_multisig("p0".into(), session.data.clone())
        .await;
    assert!(
        refusal
            .unwrap_err()
            .to_string()
            .contains("without its signer list no one")
    );
    live.lock().unwrap().flags = 0;
    // Removing it needs no more than the fee, which frees a reserve.
    live.lock().unwrap().balance = 39;
    let refusal = sign(&service, &session, "p1")
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(refusal, "Insufficient XRP for the network fee");
    live.lock().unwrap().balance = 40;
    let by_p1 = sign(&service, &session, "p1").await.unwrap();
    assert!(sign(&service, &by_p1, "p2").await.unwrap().complete);
}

/// A change the ledger refuses, one that changes nothing, and one no key
/// here signs are not built: the account on its own list, the list as it
/// is, a list removed where there is none, a permission a list is not, an
/// account whose master key is disabled without one, and a balance short of
/// the reserve a list locks.
#[tokio::test]
async fn a_signer_change_that_cannot_be_made_is_refused() {
    let (service, _server, live, _database) = wallets(false).await;
    let (p0, p1, p2) = (
        key("p0", "address"),
        key("p1", "address"),
        key("p2", "address"),
    );
    let ask = |change: MultisigSignerChange| {
        let service = service.clone();
        async move {
            service
                .create_multisig_signer_change("p0".into(), change)
                .await
                .map_err(|refusal| refusal.to_string())
        }
    };
    assert_eq!(
        ask(signer_change(&[(&p0, 1), (&p1, 1)], 2))
            .await
            .unwrap_err(),
        "An account cannot be a signer on its own signer list."
    );
    // In whatever order it is named.
    assert_eq!(
        ask(signer_change(&[(THIRD, 2), (&p2, 1), (&p1, 1)], 2))
            .await
            .unwrap_err(),
        "The account already has these signers and this threshold."
    );
    let named = MultisigSignerChange {
        permission: Some("master key".into()),
        ..signer_change(&[(&p1, 1)], 1)
    };
    assert_eq!(
        ask(named).await.unwrap_err(),
        "The account has no permission named master key to change."
    );
    let new = || signer_change(&[(&p1, 1), (&p2, 1)], 2);
    // A list in place of one already held needs no further reserve: 1 XRP,
    // one object's 0.2, and the 40-drop fee.
    let short = |needed: &str| {
        format!(
            "The account needs {needed} XRP to keep a signer list: its reserve with the list, and the network fee."
        )
    };
    live.lock().unwrap().balance = 1_200_039;
    assert_eq!(ask(new()).await.unwrap_err(), short("1.20004"));
    live.lock().unwrap().balance = 1_200_040;
    ask(new()).await.unwrap();

    live.lock().unwrap().listed = false;
    assert_eq!(
        ask(new()).await.unwrap_err(),
        "The account's master key is disabled and it has no signer list: only its regular key signs for it, which Spectra does not sign with."
    );
    live.lock().unwrap().flags = 0;
    assert_eq!(
        ask(signer_change(&[], 0)).await.unwrap_err(),
        "The account has no signer list to remove."
    );
    // A first list locks an owner reserve of its own.
    live.lock().unwrap().balance = 1_200_009;
    assert_eq!(ask(new()).await.unwrap_err(), short("1.20001"));
    live.lock().unwrap().balance = 1_200_010;
    ask(new()).await.unwrap();
}

/// A signer change is held to the list it was built under: signed by p1
/// before the account's quorum moved, it is neither signed further nor
/// submitted.
#[tokio::test]
async fn a_signer_change_is_refused_once_the_list_changed_under_it() {
    let (service, _server, live, _database) = wallets(false).await;
    let asked = signer_change(&[(&key("p1", "address"), 1)], 1);
    let session = service
        .create_multisig_signer_change("p0".into(), asked)
        .await
        .unwrap();
    let by_p1 = sign(&service, &session, "p1").await.unwrap();
    live.lock().unwrap().quorum = 1;
    let refusal = sign(&service, &by_p1, "p2").await.unwrap_err().to_string();
    assert!(refusal.contains("signer list changed"), "{refusal}");
    let refusal = service.submit_multisig(session.id).await.unwrap_err();
    assert!(refusal.to_string().contains("signer list changed"));
    assert!(live.lock().unwrap().submitted.is_empty());
}
