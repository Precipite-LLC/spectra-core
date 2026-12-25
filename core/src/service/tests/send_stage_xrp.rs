//! An XRP payment the ledger would reject, keeping its fee, is refused
//! before it is built and again before it is signed: one that creates its
//! destination with less than the base reserve, and one that leaves the
//! sender less than its reserve. The preview's spendable balance and maximum
//! keep that reserve, read from the validated ledger. A signed payment is
//! known by the id core computes from its bytes.
use super::*;
use crate::api::xrpl_json_rpc::{XrpPaymentState, XrpReserveCount, XrpReserveState};
use crate::registry::PaymentMemoKind;
use crate::send::payment_memo::PaymentMemo;
use crate::send::stages::{SendStage, SubmissionOutcome};
use crate::service::send_stage_support::{Secret, Wallet, node, refusal};
use serde_json::{Value, json};
use std::sync::Mutex;

/// The base reserve and the owner reserve the mock ledger charges, in drops.
const BASE_RESERVE: u64 = 1_000_000;
const OWNER_RESERVE: u64 = 200_000;
/// The open ledger's fee, in drops.
const FEE: u64 = 12;

/// What the mock ledger holds, which a test changes between stages.
struct Ledger {
    balance: u64,
    owner_count: u64,
    destination_exists: bool,
    /// The open ledger's index, which a payment's last ledger follows by 20.
    current_ledger: u64,
    /// What `submit` answers, or no answer (404).
    submit: Option<Value>,
    /// The validated ledger's index, and the sender's sequence in it, or
    /// no sender there.
    validated_ledger: u64,
    validated_sequence: Option<u64>,
    /// What `tx` answers once `unfound_reads` more reads have found nothing.
    tx: Value,
    unfound_reads: usize,
}

/// `tx`'s answer for a transaction it did not find, `searched_all` as given.
fn not_found(searched_all: Option<bool>) -> Value {
    let mut result = json!({"error": "txnNotFound", "error_code": 29, "status": "error"});
    if let Some(searched_all) = searched_all {
        result["searched_all"] = json!(searched_all);
    }
    result
}

fn vectors() -> Value {
    serde_json::from_str(include_str!("../../../tests/fixtures/payment-memos.json")).unwrap()
}

fn destination() -> String {
    vectors()["xrpl"]["payments"][0]["transaction"]["Destination"]
        .as_str()
        .unwrap()
        .to_string()
}

/// An XRPL node on mainnet holding the sender as `ledger` says, and the
/// destination while it exists.
async fn xrpl(ledger: Arc<Mutex<Ledger>>) -> wiremock::MockServer {
    let destination = destination();
    node(move |_, body| {
        let mut ledger = ledger.lock().unwrap();
        let params = &body["params"][0];
        let account = params["account"].as_str().unwrap_or_default();
        let result = match body["method"].as_str().unwrap() {
            "server_info" => json!({"info": {"network_id": 0}}),
            "fee" => json!({"drops": {"open_ledger_fee": FEE.to_string()}}),
            "server_state" => json!({"state": {"validated_ledger": {"seq": 1_000,
                "reserve_base": BASE_RESERVE, "reserve_inc": OWNER_RESERVE}}}),
            "account_info" if account == destination => {
                if ledger.destination_exists {
                    json!({"account_data":
                        {"Balance": "50000000", "Sequence": 5, "OwnerCount": 0, "Flags": 0}})
                } else {
                    json!({"error": "actNotFound", "status": "error"})
                }
            }
            "account_info" if params["ledger_index"] == "validated" => {
                match ledger.validated_sequence {
                    Some(sequence) => json!({"account_data": {
                        "Balance": ledger.balance.to_string(), "Sequence": sequence,
                        "OwnerCount": ledger.owner_count, "Flags": 0},
                        "ledger_index": ledger.validated_ledger, "validated": true}),
                    None => json!({"error": "actNotFound", "status": "error",
                        "ledger_index": ledger.validated_ledger, "validated": true}),
                }
            }
            "account_info" => json!({"account_data": {"Balance": ledger.balance.to_string(),
                "Sequence": 7, "OwnerCount": ledger.owner_count, "Flags": 0},
                "ledger_current_index": ledger.current_ledger}),
            "submit" => ledger.submit.clone()?,
            "tx" if ledger.unfound_reads > 0 => {
                ledger.unfound_reads -= 1;
                not_found(None)
            }
            "tx" => ledger.tx.clone(),
            other => panic!("unexpected XRPL request {other}"),
        };
        Some(json!({"result": result}))
    })
    .await
}

async fn sender(ledger: Ledger) -> (Wallet, wiremock::MockServer, Arc<Mutex<Ledger>>) {
    let ledger = Arc::new(Mutex::new(ledger));
    let server = xrpl(ledger.clone()).await;
    let wallet = Wallet::import(
        Chain::Xrp,
        &server.uri(),
        Secret::Key(vectors()["xrpl"]["key"].as_str().unwrap()),
    )
    .await;
    (wallet, server, ledger)
}

/// 25 XRP and three owned objects: a reserve of 1.6 XRP, so 23.4 XRP
/// spendable.
fn funded(destination_exists: bool) -> Ledger {
    Ledger {
        balance: 25_000_000,
        owner_count: 3,
        destination_exists,
        current_ledger: 1_001,
        submit: None,
        validated_ledger: 1_000,
        validated_sequence: Some(7),
        tx: not_found(None),
        unfound_reads: 0,
    }
}

#[tokio::test]
async fn a_payment_that_cannot_create_its_destination_is_refused_before_building() {
    let (wallet, _server, _) = sender(funded(false)).await;
    let error = refusal(
        wallet
            .build(wallet.request(&destination(), "0.999999"))
            .await,
    );
    assert_eq!(
        error,
        format!(
            "{} is not on the network yet: a payment of at least 1 XRP creates it.",
            destination()
        )
    );
    assert!(wallet.built_nothing().await);
    // The base reserve itself creates it.
    wallet
        .build(wallet.request(&destination(), "1"))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_payment_into_the_senders_reserve_is_refused_before_building() {
    let (wallet, _server, _) = sender(funded(true)).await;
    let error = refusal(
        wallet
            .build(wallet.request(&destination(), "23.399989"))
            .await,
    );
    assert!(error.contains("Insufficient funds"), "{error}");
    assert!(wallet.built_nothing().await);
    // All that is above the reserve, less the fee.
    wallet
        .build(wallet.request(&destination(), "23.399988"))
        .await
        .unwrap();
}

/// What the ledger says when the payment is signed is what counts: an
/// object owned since the review, or a destination deleted, refuses it.
#[tokio::test]
async fn a_payment_the_ledger_no_longer_admits_is_refused_before_signing() {
    let cases: [(fn(&mut Ledger), &str, &str); 2] = [
        (
            |ledger| ledger.owner_count += 1,
            "23.2",
            "Insufficient funds",
        ),
        (
            |ledger| ledger.destination_exists = false,
            "0.5",
            "is not on the network yet",
        ),
    ];
    for (change, amount, refused) in cases {
        let (wallet, _server, ledger) = sender(funded(true)).await;
        let built = wallet
            .build(wallet.request(&destination(), amount))
            .await
            .unwrap();
        change(&mut ledger.lock().unwrap());
        let error = refusal(wallet.sign(&built).await);
        assert!(error.contains(refused), "{error}");
        let stored = wallet.stored(&built).await;
        assert_eq!(stored.stage, SendStage::Prepared);
        assert!(stored.signed_payload.is_none());
    }
    let (wallet, _server, _) = sender(funded(true)).await;
    let built = wallet
        .build(wallet.request(&destination(), "23.2"))
        .await
        .unwrap();
    wallet.sign(&built).await.unwrap();
}

#[tokio::test]
async fn the_preview_keeps_the_reserve_the_ledger_states() {
    let (wallet, _server, _) = sender(funded(true)).await;
    let preview = wallet
        .service
        .fetch_shared_send_preview(Chain::Xrp, wallet.address.clone())
        .await
        .unwrap();
    assert_eq!(preview.estimated_network_fee, "0.000012");
    assert_eq!(preview.spendable_balance, "23.4");
    assert_eq!(preview.max_sendable, "23.399988");

    // A balance under the reserve, as a raised reserve leaves it, spends
    // nothing.
    let (wallet, _server, _) = sender(Ledger {
        balance: 1_500_000,
        ..funded(true)
    })
    .await;
    let preview = wallet
        .service
        .fetch_shared_send_preview(Chain::Xrp, wallet.address.clone())
        .await
        .unwrap();
    assert_eq!(preview.spendable_balance, "0");
    assert_eq!(preview.max_sendable, "0");
}

/// A payment is signed with the id xrpl.js gives its blob, which the history
/// record holds from the broadcast on: a submission no node answers leaves
/// it for the status poll, and an answer naming another id is not taken.
#[tokio::test]
async fn a_signed_payment_is_known_by_the_id_of_its_bytes() {
    let vector = &vectors()["xrpl"]["payments"][0];
    let tx = &vector["transaction"];
    let id = vector["hash"].as_str().unwrap();
    let (wallet, _server, ledger) = sender(Ledger {
        current_ledger: tx["LastLedgerSequence"].as_u64().unwrap() - 20,
        ..funded(true)
    })
    .await;
    let built = wallet
        .build(crate::send::SendExecutionRequest {
            memo: Some(PaymentMemo {
                kind: PaymentMemoKind::DestinationTag,
                value: tx["DestinationTag"].to_string(),
            }),
            ..wallet.request(&destination(), "1")
        })
        .await
        .unwrap();
    let signed = wallet.sign(&built).await.unwrap();
    assert_eq!(
        signed.signed_payload.as_deref(),
        vector["signed_hex"].as_str()
    );
    assert_eq!(signed.transaction_hash.as_deref(), Some(id));
    let recorded = || async {
        let history = wallet.service.fetch_all_history_records().await.unwrap();
        assert_eq!(history.len(), 1);
        history[0].transaction_hash.clone()
    };

    let sent = wallet.broadcast(&signed).await.unwrap();
    assert_eq!(sent.attempts[0].outcome, SubmissionOutcome::Uncertain);
    assert_eq!(recorded().await.as_deref(), Some(id));

    ledger.lock().unwrap().submit = Some(json!({"engine_result": "tesSUCCESS",
        "accepted": true, "tx_json": {"hash": "AB".repeat(32)}}));
    let sent = wallet.broadcast(&signed).await.unwrap();
    let attempt = sent.attempts.last().unwrap();
    assert_eq!(attempt.outcome, SubmissionOutcome::Uncertain);
    assert!(
        attempt.detail.contains("different transaction identifier"),
        "{}",
        attempt.detail
    );
    assert_eq!(recorded().await.as_deref(), Some(id));

    // rippled's own id, in either case, is the payment's.
    ledger.lock().unwrap().submit = Some(json!({"engine_result": "tesSUCCESS",
        "accepted": true, "tx_json": {"hash": id.to_ascii_lowercase()}}));
    let sent = wallet.broadcast(&signed).await.unwrap();
    assert_eq!(
        sent.attempts.last().unwrap().outcome,
        SubmissionOutcome::Accepted
    );
    assert_eq!(sent.transaction_hash.as_deref(), Some(id));
    assert_eq!(recorded().await.as_deref(), Some(id));
}

/// A payment of 1 XRP signed while ledger 1,001 was open, so valid through
/// ledger 1,021, and broadcast with no node answering: pending, its record
/// due for a status poll.
async fn sent_payment() -> (Wallet, wiremock::MockServer, Arc<Mutex<Ledger>>, String) {
    let (wallet, server, ledger) = sender(funded(true)).await;
    let built = wallet
        .build(wallet.request(&destination(), "1"))
        .await
        .unwrap();
    let signed = wallet.sign(&built).await.unwrap();
    wallet.broadcast(&signed).await.unwrap();
    (wallet, server, ledger, built.id)
}

/// Poll the wallet's XRP records now, whatever their schedule.
async fn poll(wallet: &Wallet) -> Vec<crate::store::TransactionStatusChange> {
    for tracker in wallet.service.status_trackers.write().await.values_mut() {
        tracker.next_check_at_unix = 0.0;
    }
    wallet
        .service
        .poll_pending_transactions(Chain::Xrp)
        .await
        .unwrap()
}

/// Store `id`'s artifact as if it had been built `seconds` earlier.
async fn backdate(wallet: &Wallet, id: &str, seconds: f64) {
    let service = &wallet.service;
    let mut stored = service.load_send_artifact(id.into()).await.unwrap();
    stored.view.created_at -= seconds;
    stored.view.review_digest = stored.digest().unwrap();
    stored.view.revision += 1;
    service.save_send_artifact(&stored, &[]).await.unwrap();
}

async fn record(wallet: &Wallet, id: &str) -> crate::store::persistence_models::TransactionRecord {
    wallet
        .service
        .transaction(id.into())
        .await
        .unwrap()
        .unwrap()
}

/// The least time a window takes is a round of 1.95 seconds for each
/// ledger after the one open at signing through the last.
#[test]
fn a_window_lasts_at_least_its_ledgers() {
    assert_eq!(earliest_expiry(1_000_000.0, 1_001, 1_021), 1_000_039.0);
    assert_eq!(earliest_expiry(1_000_000.0, 1_021, 1_021), 1_000_000.0);
}

/// A send no status read finds closes as failed for its expiry only on one
/// node's whole proof, and not before the device's clock allows 20 ledgers
/// of 1.95 seconds since it was built: a validated ledger at its last
/// ledger holding the sender's sequence at the send's, unused, whatever
/// `tx` says of the ledgers it searched. A sequence used or otherwise moved,
/// or no sender in that ledger, leaves it pending.
#[tokio::test]
async fn an_xrp_send_closes_as_expired_only_on_the_whole_proof() {
    use crate::store::persistence_models::TransactionFailure;
    use crate::store::wallet_domain::TransactionStatus as Status;
    // `tx` not saying it searched every ledger, saying some are missing,
    // and saying it searched them all.
    for answer in [
        not_found(None),
        not_found(Some(false)),
        not_found(Some(true)),
    ] {
        let (wallet, _server, ledger, id) = sent_payment().await;
        let proved = |ledger: &mut Ledger| {
            ledger.validated_ledger = 1_021;
            ledger.validated_sequence = Some(7);
            ledger.tx = answer.clone();
        };
        proved(&mut ledger.lock().unwrap());

        // Just built: open.
        assert!(poll(&wallet).await.is_empty());
        backdate(&wallet, &id, 39.0).await;

        let gaps: [fn(&mut Ledger); 4] = [
            // Its last ledger not validated yet.
            |ledger| ledger.validated_ledger = 1_020,
            // Its sequence used: by another transaction, or by it in a
            // ledger the node lacks.
            |ledger| ledger.validated_sequence = Some(8),
            // A sequence no ledger leaves an account at once it has had 7.
            |ledger| ledger.validated_sequence = Some(6),
            // No sender in the validated ledger.
            |ledger| ledger.validated_sequence = None,
        ];
        for gap in gaps {
            {
                let mut held = ledger.lock().unwrap();
                proved(&mut held);
                gap(&mut held);
            }
            assert!(poll(&wallet).await.is_empty(), "{answer}");
            assert_eq!(record(&wallet, &id).await.status, Status::Pending);
        }

        proved(&mut ledger.lock().unwrap());
        let changes = poll(&wallet).await;
        assert_eq!(changes.len(), 1, "{answer}");
        assert_eq!(changes[0].new_status, Status::Failed);
        let closed = record(&wallet, &id).await;
        assert_eq!(closed.status, Status::Failed);
        assert_eq!(closed.failure_reason, Some(TransactionFailure::Expired));
    }
}

/// A send that `tx`, asked after its last ledger is validated, finds in a
/// validated ledger takes the outcome it had there, a success or a
/// fee-charging failure, not an expiry. One found in no validated ledger
/// stays pending.
#[tokio::test]
async fn an_xrp_send_found_past_its_last_ledger_takes_its_outcome() {
    use crate::store::persistence_models::TransactionFailure;
    use crate::store::wallet_domain::TransactionStatus as Status;
    for (result, validated, status) in [
        ("tesSUCCESS", true, Status::Confirmed),
        ("tecUNFUNDED_PAYMENT", true, Status::Failed),
        ("tesSUCCESS", false, Status::Pending),
    ] {
        let (wallet, _server, ledger, id) = sent_payment().await;
        backdate(&wallet, &id, 39.0).await;
        let hash = record(&wallet, &id).await.transaction_hash.unwrap();
        {
            let mut ledger = ledger.lock().unwrap();
            ledger.validated_ledger = 1_021;
            ledger.validated_sequence = Some(if validated { 8 } else { 7 });
            ledger.tx = json!({"hash": hash, "ledger_index": 1_010, "validated": validated,
                "meta": {"TransactionResult": result}});
            // The status read misses it; the read after its last ledger does not.
            ledger.unfound_reads = 1;
        }
        let changes = poll(&wallet).await;
        let landed = record(&wallet, &id).await;
        assert_eq!(landed.status, status, "{result} {validated}");
        assert_ne!(
            landed.failure_reason,
            Some(TransactionFailure::Expired),
            "{result} {validated}"
        );
        if validated {
            assert_eq!(changes.len(), 1, "{result}");
            assert_eq!(landed.receipt_block_number, Some(1_010), "{result}");
        } else {
            assert!(changes.is_empty());
        }
    }
}

/// The rule itself: the fee may not dip into the reserve, and the base
/// reserve is the least that creates an account.
#[test]
fn the_rule_keeps_the_reserve_whole_and_creates_with_the_base_reserve() {
    let state = |balance_drops, destination_exists| XrpPaymentState {
        sender: XrpReserveState {
            exists: true,
            balance_drops,
            count: XrpReserveCount {
                accounts: 1,
                objects: 2,
            },
            reserve_base: BASE_RESERVE,
            reserve_increment: OWNER_RESERVE,
        },
        destination_exists,
    };
    let check = |balance, exists, amount| {
        validate_xrp_payment(
            Chain::Xrp,
            &state(balance, exists),
            "rDestination",
            amount,
            FEE,
        )
    };
    // A reserve of 1.4 XRP.
    assert!(check(3_400_000, true, 2_000_000 - FEE).is_ok());
    assert!(check(3_400_000, true, 2_000_000 - FEE + 1).is_err());
    assert!(check(3_400_000, false, BASE_RESERVE).is_ok());
    assert!(check(3_400_000, false, BASE_RESERVE - 1).is_err());
}
