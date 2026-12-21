//! A payment of lumens the ledger would reject, keeping its fee, is refused
//! before it is built and again before it is signed: one to an account that
//! is not on the network, which a payment does not create, and one the
//! sender's available balance does not cover with the fee. The preview's
//! spendable balance and maximum keep the account's minimum balance and its
//! offers' selling liabilities, read from the latest ledger. A signed
//! payment is known by the hash core computes from its bytes.
use super::*;
use crate::send::stages::{SendStage, SubmissionOutcome};
use crate::service::send_stage_support::{Secret, Wallet, node, refusal};
use serde_json::{Value, json};
use std::sync::Mutex;

/// What the mock ledger holds, which a test changes between stages.
struct Ledger {
    balance: &'static str,
    selling_liabilities: &'static str,
    subentries: u32,
    destination_exists: bool,
    /// What a submission is answered with, or no answer (404).
    submit: Option<Value>,
    /// The sender's sequence number, or no account (404).
    sequence: Option<&'static str>,
    /// When the last ledger Horizon has read closed.
    closed_at: &'static str,
    /// What a read of a transaction finds, once `unfound_reads` more reads
    /// have found nothing.
    found: Option<Value>,
    unfound_reads: usize,
}

fn vectors() -> Value {
    serde_json::from_str(include_str!("../../../tests/fixtures/payment-memos.json")).unwrap()
}

fn destination() -> String {
    vectors()["stellar"]["destination"]
        .as_str()
        .unwrap()
        .to_string()
}

/// A Horizon on the test network whose ledger's base reserve is 0.5 XLM and
/// base fee 100 stroops, holding the sender as `ledger` says and the
/// destination while it exists.
async fn horizon(ledger: Arc<Mutex<Ledger>>) -> wiremock::MockServer {
    let destination = format!("/accounts/{}", destination());
    node(move |path, _| {
        let mut ledger = ledger.lock().unwrap();
        let account = |balance: &str, selling: &str, subentries: u32, sequence: &str| {
            json!({"balances": [{"balance": balance, "asset_type": "native",
                    "buying_liabilities": "0.0000000", "selling_liabilities": selling}],
                "sequence": sequence, "subentry_count": subentries,
                "num_sponsoring": 0, "num_sponsored": 0, "data": {}})
        };
        Some(match path {
            "/" => json!({"network_passphrase": "Test SDF Network ; September 2015",
                "history_latest_ledger_closed_at": ledger.closed_at}),
            "/ledgers" => json!({"_embedded": {"records":
                [{"sequence": 1_000, "base_reserve_in_stroops": 5_000_000}]}}),
            "/fee_stats" => json!({"fee_charged": {"mode": "100"}}),
            "/transactions" => return ledger.submit.clone(),
            path if path.starts_with("/transactions/") => {
                if ledger.unfound_reads > 0 {
                    ledger.unfound_reads -= 1;
                    return None;
                }
                return ledger.found.clone();
            }
            path if path == destination => {
                if !ledger.destination_exists {
                    return None;
                }
                account("50.0000000", "0.0000000", 0, "123456789100")
            }
            path if path.starts_with("/accounts/") => account(
                ledger.balance,
                ledger.selling_liabilities,
                ledger.subentries,
                ledger.sequence?,
            ),
            other => panic!("unexpected Horizon request {other}"),
        })
    })
    .await
}

async fn sender(ledger: Ledger) -> (Wallet, wiremock::MockServer, Arc<Mutex<Ledger>>) {
    let ledger = Arc::new(Mutex::new(ledger));
    let server = horizon(ledger.clone()).await;
    let wallet = Wallet::import(
        Chain::StellarTestnet,
        &server.uri(),
        Secret::Key(vectors()["stellar"]["seed"].as_str().unwrap()),
    )
    .await;
    (wallet, server, ledger)
}

/// 5 XLM, one subentry and 1 XLM sold by open offers: a minimum balance of
/// 1.5 XLM, so 2.5 XLM available.
fn funded(destination_exists: bool) -> Ledger {
    Ledger {
        balance: "5.0000000",
        selling_liabilities: "1.0000000",
        subentries: 1,
        destination_exists,
        submit: None,
        sequence: Some("123456789100"),
        closed_at: "2000-01-01T00:00:00Z",
        found: None,
        unfound_reads: 0,
    }
}

#[tokio::test]
async fn a_payment_to_an_account_not_on_the_network_is_refused_before_building() {
    let (wallet, _server, _) = sender(funded(false)).await;
    let error = refusal(wallet.build(wallet.request(&destination(), "1")).await);
    assert_eq!(
        error,
        format!(
            "{} is not on the network, and a payment does not create an account.",
            destination()
        )
    );
    assert!(wallet.built_nothing().await);
}

#[tokio::test]
async fn a_payment_beyond_the_available_balance_is_refused_before_building() {
    let (wallet, _server, _) = sender(funded(true)).await;
    let error = refusal(
        wallet
            .build(wallet.request(&destination(), "2.4999901"))
            .await,
    );
    assert!(error.contains("Insufficient funds"), "{error}");
    assert!(wallet.built_nothing().await);
    // All that is available, less the fee.
    wallet
        .build(wallet.request(&destination(), "2.49999"))
        .await
        .unwrap();
}

/// What the ledger says when the payment is signed is what counts: an offer
/// selling more since the review, or a destination merged away, refuses it.
#[tokio::test]
async fn a_payment_the_ledger_no_longer_admits_is_refused_before_signing() {
    let cases: [(fn(&mut Ledger), &str); 2] = [
        (
            |ledger| ledger.selling_liabilities = "2.0000000",
            "Insufficient funds",
        ),
        (
            |ledger| ledger.destination_exists = false,
            "is not on the network",
        ),
    ];
    for (change, refused) in cases {
        let (wallet, _server, ledger) = sender(funded(true)).await;
        let built = wallet
            .build(wallet.request(&destination(), "2"))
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
        .build(wallet.request(&destination(), "2"))
        .await
        .unwrap();
    wallet.sign(&built).await.unwrap();
}

#[tokio::test]
async fn the_preview_keeps_the_minimum_balance_and_what_offers_sell() {
    let (wallet, _server, _) = sender(funded(true)).await;
    let preview = wallet
        .service
        .fetch_shared_send_preview(Chain::StellarTestnet, wallet.address.clone())
        .await
        .unwrap();
    assert_eq!(preview.estimated_network_fee, "0.00001");
    assert_eq!(preview.spendable_balance, "2.5");
    assert_eq!(preview.max_sendable, "2.49999");

    // A balance under the minimum, as a raised base reserve leaves it,
    // spends nothing.
    let (wallet, _server, _) = sender(Ledger {
        balance: "1.0000000",
        selling_liabilities: "0.0000000",
        ..funded(true)
    })
    .await;
    let preview = wallet
        .service
        .fetch_shared_send_preview(Chain::StellarTestnet, wallet.address.clone())
        .await
        .unwrap();
    assert_eq!(preview.spendable_balance, "0");
    assert_eq!(preview.max_sendable, "0");
}

/// A payment is signed with its hash as its id, the hash its signature
/// signs, which the history record holds from the broadcast on: a
/// submission no Horizon answers leaves it for the status poll, and an
/// answer naming another hash is not taken.
#[tokio::test]
async fn a_signed_payment_is_known_by_the_hash_it_signs() {
    use base64::Engine;
    use sha2::{Digest, Sha256};
    let (wallet, _server, ledger) = sender(funded(true)).await;
    let built = wallet
        .build(wallet.request(&destination(), "2"))
        .await
        .unwrap();
    let signed = wallet.sign(&built).await.unwrap();
    let envelope = base64::engine::general_purpose::STANDARD
        .decode(signed.signed_payload.as_deref().unwrap())
        .unwrap();
    // `ENVELOPE_TYPE_TX`, the transaction and one decorated signature.
    let (tx, signature) = (
        &envelope[4..envelope.len() - 76],
        &envelope[envelope.len() - 64..],
    );
    let mut payload = Sha256::digest(b"Test SDF Network ; September 2015").to_vec();
    payload.extend_from_slice(&2u32.to_be_bytes());
    payload.extend_from_slice(tx);
    let hash: [u8; 32] = Sha256::digest(&payload).into();
    let seed: [u8; 32] = hex::decode(vectors()["stellar"]["seed"].as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    ed25519_dalek::SigningKey::from_bytes(&seed)
        .verifying_key()
        .verify_strict(
            &hash,
            &ed25519_dalek::Signature::from_slice(signature).unwrap(),
        )
        .unwrap();
    let id = hex::encode(hash);
    assert_eq!(signed.transaction_hash.as_deref(), Some(id.as_str()));
    let recorded = || async {
        let history = wallet.service.fetch_all_history_records().await.unwrap();
        assert_eq!(history.len(), 1);
        history[0].transaction_hash.clone()
    };

    let sent = wallet.broadcast(&signed).await.unwrap();
    assert_eq!(sent.attempts[0].outcome, SubmissionOutcome::Uncertain);
    assert_eq!(recorded().await, Some(id.clone()));

    ledger.lock().unwrap().submit = Some(json!({"hash": "ab".repeat(32)}));
    let sent = wallet.broadcast(&signed).await.unwrap();
    let attempt = sent.attempts.last().unwrap();
    assert_eq!(attempt.outcome, SubmissionOutcome::Uncertain);
    assert!(
        attempt.detail.contains("different transaction identifier"),
        "{}",
        attempt.detail
    );
    assert_eq!(recorded().await, Some(id.clone()));

    // Horizon's own hash, in either case, is the payment's.
    ledger.lock().unwrap().submit = Some(json!({"hash": id.to_ascii_uppercase()}));
    let sent = wallet.broadcast(&signed).await.unwrap();
    assert_eq!(
        sent.attempts.last().unwrap().outcome,
        SubmissionOutcome::Accepted
    );
    assert_eq!(sent.transaction_hash, Some(id.clone()));
    assert_eq!(recorded().await, Some(id));
}

/// Sign send `id`'s payment again with time bounds that ended `seconds`
/// ago, as if it had been signed then, and record it so.
async fn signed_before(wallet: &Wallet, id: &str, seconds: u64) {
    use crate::send::payload::SignedPayload;
    use base64::Engine;
    let service = &wallet.service;
    let mut stored = service.load_send_artifact(id.to_string()).await.unwrap();
    let PreparedPayload::Stellar {
        sequence,
        fee_stroops,
        amount_stroops,
    } = stored.prepared
    else {
        panic!("not a payment of lumens");
    };
    let (key, public) =
        stellar_signing_key(vectors()["stellar"]["seed"].as_str().unwrap()).unwrap();
    let signed = crate::send::stellar::build_signed_payment_xdr(
        &stored.view.sender,
        &stored.view.recipient,
        None,
        None,
        amount_stroops,
        fee_stroops,
        sequence,
        crate::store::now_unix() as u64 - seconds,
        b"Test SDF Network ; September 2015",
        &key,
        &public,
    )
    .unwrap();
    let payload =
        SignedPayload::Base64(base64::engine::general_purpose::STANDARD.encode(signed.envelope));
    let hash = hex::encode(signed.hash);
    let submission = stored.submission.as_mut().unwrap();
    submission.payload = payload.clone();
    submission.transaction_hash = Some(hash.clone());
    stored.view.signed_payload = Some(payload.to_string());
    stored.view.transaction_hash = Some(hash.clone());
    stored.signed_digest = stored.submission_digest().unwrap();
    stored.view.revision += 1;
    service.save_send_artifact(&stored, &[]).await.unwrap();
    let mut history = service.transaction(id.to_string()).await.unwrap().unwrap();
    history.transaction_hash = Some(hash);
    service.upsert_history_records(vec![history]).await.unwrap();
}

/// A payment no status read finds closes as failed for its expiry once its
/// time bounds ended a minute before this device's clock and the last
/// ledger a Horizon node has read, and that node still holds the sender's
/// account short of the payment's sequence. Not before, not while the
/// account is gone or its sequence has reached the payment's, and not when
/// the node, asked after, finds the payment: then it takes its outcome.
#[tokio::test]
async fn a_payment_closes_as_expired_only_on_the_whole_proof() {
    use crate::store::persistence_models::TransactionFailure;
    use crate::store::wallet_domain::TransactionStatus as Status;
    for found in [None, Some(true), Some(false)] {
        let (wallet, _server, ledger) = sender(funded(true)).await;
        let built = wallet
            .build(wallet.request(&destination(), "2"))
            .await
            .unwrap();
        let signed = wallet.sign(&built).await.unwrap();
        wallet.broadcast(&signed).await.unwrap();
        let service = &wallet.service;
        let poll = || async {
            for tracker in service.status_trackers.write().await.values_mut() {
                tracker.next_check_at_unix = 0.0;
            }
            service
                .poll_pending_transactions(Chain::StellarTestnet)
                .await
                .unwrap()
        };
        let record = || async {
            service
                .transaction(built.id.clone())
                .await
                .unwrap()
                .unwrap()
        };
        ledger.lock().unwrap().closed_at = "2100-01-01T00:00:00Z";

        // Its time bounds have not ended: open, whatever Horizon says.
        assert!(poll().await.is_empty());
        assert_eq!(record().await.status, Status::Pending);

        // Ended less than a minute ago.
        signed_before(&wallet, &built.id, 50).await;
        assert!(poll().await.is_empty());

        signed_before(&wallet, &built.id, 600).await;
        let gaps: [fn(&mut Ledger); 3] = [
            |ledger| ledger.closed_at = "2000-01-01T00:00:00Z",
            |ledger| ledger.sequence = None,
            |ledger| ledger.sequence = Some("123456789101"),
        ];
        for gap in gaps {
            let mut open = funded(true);
            open.closed_at = "2100-01-01T00:00:00Z";
            gap(&mut open);
            *ledger.lock().unwrap() = open;
            assert!(poll().await.is_empty());
            assert_eq!(record().await.status, Status::Pending);
        }

        let mut whole = funded(true);
        whole.closed_at = "2100-01-01T00:00:00Z";
        if let Some(successful) = found {
            whole.found = Some(json!({"hash": record().await.transaction_hash,
                "ledger": 1_010, "successful": successful}));
            // The status read finds nothing; the read after the window does.
            whole.unfound_reads = 1;
        }
        *ledger.lock().unwrap() = whole;
        assert_eq!(poll().await.len(), 1);
        let closed = record().await;
        match found {
            None => {
                assert_eq!(closed.status, Status::Failed);
                assert_eq!(closed.failure_reason, Some(TransactionFailure::Expired));
            }
            Some(successful) => {
                let status = if successful {
                    Status::Confirmed
                } else {
                    Status::Failed
                };
                assert_eq!(closed.status, status);
                assert_ne!(closed.failure_reason, Some(TransactionFailure::Expired));
                assert_eq!(closed.receipt_block_number, Some(1_010));
            }
        }
    }
}
