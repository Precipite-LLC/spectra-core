//! SOL transfers against a Solana node: the sender's SOL and the recipient
//! read before a transfer is built and again before it is signed.
use super::*;
use crate::send::stages::SendStage;
use crate::service::send_stage_support::{Secret, Wallet, node, refusal};
use serde_json::{Value, json};
use std::sync::Mutex;

/// The key of the token fixture's owner, `AKnL4NNf3DGWZJS6cPknBuEGnVsV4A4m5tgebLHaRSZ9`.
const KEY: &str = "0101010101010101010101010101010101010101010101010101010101010101";
/// A wallet address on the curve: the token fixture's recipient.
const RECIPIENT: &str = "3JF3sEqM796hk5WFqA6EtmEwJQ9quALszsfJyvXNQKy3";
/// An empty account's rent exemption the node answers.
const KEPT: u64 = 890_880;
const FEE: u64 = 5_000;

/// What the node holds: the sender's lamports, and whether the recipient's
/// account exists.
struct Ledger {
    sol: u64,
    recipient: bool,
}

async fn sol_wallet(ledger: Arc<Mutex<Ledger>>) -> (Wallet, wiremock::MockServer) {
    let server = node(move |_, body| {
        let ledger = ledger.lock().unwrap();
        let params = &body["params"];
        let result = match body["method"].as_str().unwrap() {
            "getGenesisHash" => json!(Chain::Solana.solana_genesis_hash().unwrap()),
            "getAccountInfo" => {
                assert_eq!(params[0], RECIPIENT);
                let value = if ledger.recipient {
                    json!({"owner": "11111111111111111111111111111111", "data": ["", "base64"]})
                } else {
                    Value::Null
                };
                json!({"context": {"slot": 1}, "value": value})
            }
            "getBalance" => json!({"context": {"slot": 1}, "value": ledger.sol}),
            "getMinimumBalanceForRentExemption" => {
                assert_eq!(params[0], 0);
                json!(KEPT)
            }
            "getLatestBlockhash" => {
                json!({"value": {"blockhash": bs58::encode([5u8; 32]).into_string(),
                "lastValidBlockHeight": 100}})
            }
            "isBlockhashValid" => json!({"value": true}),
            other => panic!("unexpected Solana request {other}"),
        };
        Some(json!({"jsonrpc": "2.0", "id": body["id"], "result": result}))
    })
    .await;
    let wallet = Wallet::import(Chain::Solana, &server.uri(), Secret::Key(KEY)).await;
    (wallet, server)
}

/// A SOL transfer reviewed while the sender's SOL paid it and the recipient
/// took it is signed only while both still hold: a balance that no longer
/// pays the amount and fee, or would be left below an empty account's rent
/// exemption, and a recipient account closed since with the amount below
/// what opens it, each refuse signing.
#[tokio::test]
async fn a_sol_transfer_is_signed_only_while_it_can_still_land() {
    let ledger = Arc::new(Mutex::new(Ledger {
        sol: 1_000_000_000,
        recipient: true,
    }));
    let (wallet, _server) = sol_wallet(ledger.clone()).await;
    let built = wallet
        .build(wallet.request(RECIPIENT, "0.0005"))
        .await
        .unwrap();
    let changes: [(fn(&mut Ledger), &str); 3] = [
        (
            |ledger| ledger.sol = 500_000 + FEE - 1,
            "Insufficient SOL for the amount plus the network fee (requires 0.000505 SOL).",
        ),
        (
            |ledger| ledger.sol = 500_000 + FEE + 1,
            "Insufficient SOL to leave the 0.00089088 SOL the account must keep after this send (requires 0.00139588 SOL).",
        ),
        (
            |ledger| ledger.recipient = false,
            "3JF3sEqM796hk5WFqA6EtmEwJQ9quALszsfJyvXNQKy3 is not on the network yet: a payment of at least 0.00089088 SOL creates it.",
        ),
    ];
    for (change, words) in changes {
        *ledger.lock().unwrap() = Ledger {
            sol: 1_000_000_000,
            recipient: true,
        };
        change(&mut ledger.lock().unwrap());
        assert_eq!(refusal(wallet.sign(&built).await), words);
        assert_eq!(wallet.stored(&built).await.stage, SendStage::Prepared);
    }
    *ledger.lock().unwrap() = Ledger {
        sol: 1_000_000_000,
        recipient: true,
    };
    assert_eq!(wallet.sign(&built).await.unwrap().stage, SendStage::Signed);
}

/// A balance the fee alone would leave below an empty account's rent
/// exemption sends nothing, all of it included, and nothing is built.
#[tokio::test]
async fn a_sol_transfer_the_fee_strands_is_not_built() {
    let ledger = Arc::new(Mutex::new(Ledger {
        sol: FEE + KEPT - 1,
        recipient: true,
    }));
    let (wallet, _server) = sol_wallet(ledger).await;
    for amount in ["0.000890879", "0.000000001"] {
        let error = refusal(wallet.build(wallet.request(RECIPIENT, amount)).await);
        assert!(
            error.contains("must keep after this send"),
            "{amount}: {error}"
        );
    }
    assert!(wallet.built_nothing().await);
}

/// What the node says of the transfer's window: whether its finalized bank
/// takes the blockhash, when that bank's block and the first block it holds
/// were produced, the slot its history reaches, and the transfer's outcome
/// once `unfound_reads` lookups have found nothing.
struct Window {
    valid: bool,
    finalized_at: i64,
    first_at: i64,
    history: u64,
    found: Option<bool>,
    unfound_reads: u32,
    window_reads: u32,
}

/// A transfer no status read finds closes as failed for its expiry ten
/// minutes after its build, once one node's finalized bank, dated as long
/// after it, refuses its blockhash and the history that node holds from
/// before the build through that bank has no such signature. Not before, not
/// from a node still short of the blockhash or without that history, and not
/// when the history holds the signature: then it takes its outcome.
#[tokio::test]
async fn a_transfer_closes_as_expired_only_on_the_whole_proof() {
    use crate::store::persistence_models::TransactionFailure;
    use crate::store::wallet_domain::TransactionStatus as Status;
    const FINALIZED: u64 = 900;
    const FIRST: u64 = 100;
    let now = crate::store::now_unix() as i64;
    let built_at = now - 1_000;
    let whole = move || Window {
        valid: false,
        finalized_at: built_at + 600,
        first_at: built_at - 600,
        history: FINALIZED,
        found: None,
        unfound_reads: 0,
        window_reads: 0,
    };
    for found in [None, Some(true), Some(false)] {
        let window = Arc::new(Mutex::new(whole()));
        let node_window = window.clone();
        let server = node(move |_, body| {
            let mut window = node_window.lock().unwrap();
            let params = &body["params"];
            let result = match body["method"].as_str().unwrap() {
                "getGenesisHash" => json!(Chain::Solana.solana_genesis_hash().unwrap()),
                "getAccountInfo" => json!({"context": {"slot": 1}, "value":
                    {"owner": "11111111111111111111111111111111", "data": ["", "base64"]}}),
                "getBalance" => json!({"context": {"slot": 1}, "value": 1_000_000_000}),
                "getMinimumBalanceForRentExemption" => json!(KEPT),
                "getLatestBlockhash" => {
                    json!({"value": {"blockhash": bs58::encode([5u8; 32]).into_string(),
                        "lastValidBlockHeight": 100}})
                }
                "isBlockhashValid" if params[1]["commitment"] == "finalized" => {
                    window.window_reads += 1;
                    json!({"context": {"slot": FINALIZED}, "value": window.valid})
                }
                "isBlockhashValid" => json!({"value": true}),
                "sendTransaction" => {
                    let raw = STANDARD.decode(params[0].as_str().unwrap()).unwrap();
                    json!(bs58::encode(&raw[1..65]).into_string())
                }
                "getFirstAvailableBlock" => json!(FIRST),
                "getBlockTime" if params[0] == FIRST => json!(window.first_at),
                "getBlockTime" => {
                    assert_eq!(params[0], FINALIZED);
                    json!(window.finalized_at)
                }
                "getSignatureStatuses" => {
                    let row = match window.found {
                        _ if window.unfound_reads > 0 => {
                            window.unfound_reads -= 1;
                            Value::Null
                        }
                        None => Value::Null,
                        Some(applied) => json!({"slot": 500, "confirmationStatus": "finalized",
                            "err": if applied { Value::Null } else { json!("AccountInUse") }}),
                    };
                    json!({"context": {"slot": window.history}, "value": [row]})
                }
                other => panic!("unexpected Solana request {other}"),
            };
            Some(json!({"jsonrpc": "2.0", "id": body["id"], "result": result}))
        })
        .await;
        let wallet = Wallet::import(Chain::Solana, &server.uri(), Secret::Key(KEY)).await;
        let built = wallet
            .build(wallet.request(RECIPIENT, "0.0005"))
            .await
            .unwrap();
        let signed = wallet.sign(&built).await.unwrap();
        wallet.broadcast(&signed).await.unwrap();
        let service = &wallet.service;
        // The transfer as if it had been built at `at`.
        let build_at = |at: i64| async move {
            let mut stored = service.load_send_artifact(signed.id.clone()).await.unwrap();
            stored.view.created_at = at as f64;
            stored.view.review_digest = stored.digest().unwrap();
            stored.view.revision += 1;
            service.save_send_artifact(&stored, &[]).await.unwrap();
        };
        let poll = || async {
            for tracker in service.status_trackers.write().await.values_mut() {
                tracker.next_check_at_unix = 0.0;
            }
            service
                .poll_pending_transactions(Chain::Solana)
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
        if found.is_none() {
            // Built just now: open, and the node is asked nothing more.
            assert!(poll().await.is_empty());
            assert_eq!(record().await.status, Status::Pending);
            assert_eq!(window.lock().unwrap().window_reads, 0);
        }
        build_at(built_at).await;
        if found.is_none() {
            let gaps: [fn(&mut Window); 4] = [
                |window| window.valid = true,
                |window| window.finalized_at -= 1,
                |window| window.first_at += 1,
                |window| window.history -= 1,
            ];
            for (index, gap) in gaps.into_iter().enumerate() {
                gap(&mut window.lock().unwrap());
                assert!(poll().await.is_empty(), "{index}");
                assert_eq!(record().await.status, Status::Pending);
                *window.lock().unwrap() = whole();
            }
        }
        window.lock().unwrap().found = found;
        // The status read finds nothing; the read after the window does.
        window.lock().unwrap().unfound_reads = 1;
        assert_eq!(poll().await.len(), 1);
        let closed = record().await;
        match found {
            None => {
                assert_eq!(closed.status, Status::Failed);
                assert_eq!(closed.failure_reason, Some(TransactionFailure::Expired));
            }
            Some(applied) => {
                let status = if applied {
                    Status::Confirmed
                } else {
                    Status::Failed
                };
                assert_eq!(closed.status, status);
                assert_ne!(closed.failure_reason, Some(TransactionFailure::Expired));
                assert_eq!(closed.receipt_block_number, Some(500));
            }
        }
    }
}
