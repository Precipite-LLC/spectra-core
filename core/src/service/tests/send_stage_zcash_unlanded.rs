//! A transparent Zcash send no indexer finds, once its expiry height is
//! settled.
use super::*;
use crate::service::send_stage_support::{Secret, Wallet};
use crate::store::persistence_models::TransactionFailure;
use crate::store::wallet_domain::TransactionStatus as Status;
use serde_json::{Value, json};
use std::sync::Mutex;
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

const CHAIN: Chain = Chain::Zcash;
const PHRASE: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

/// What the indexer holds: its tip, whether the wallet's one output is still
/// unspent, and the send's confirmations once `unfound_reads` lookups have
/// found nothing.
struct Indexer {
    tip: u32,
    unspent: bool,
    found: Option<u64>,
    unfound_reads: u32,
}

/// Blockbook over `held`, whose one output pays the first address asked for.
async fn blockbook(held: Arc<Mutex<Indexer>>) -> MockServer {
    let owner = Mutex::new(None::<String>);
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(move |request: &Request| {
            let mut held = held.lock().unwrap();
            let path = request.url.path().to_string();
            let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
            let answer = |value: Value| ResponseTemplate::new(200).set_body_json(value);
            match parts.as_slice() {
                ["api", "v2", "block-index", "0"] => {
                    answer(json!({"blockHash": CHAIN.zcash_genesis().unwrap()}))
                }
                ["api", "v2"] => {
                    let branch =
                        |height| format!("{:08x}", CHAIN.zcash_consensus_branch(height).unwrap());
                    answer(json!({
                        "blockbook": {"coin": "Zcash", "decimals": 8, "bestHeight": held.tip},
                        "backend": {"blocks": held.tip, "consensus":
                            {"chaintip": branch(held.tip), "nextblock": branch(held.tip + 1)}},
                    }))
                }
                ["api", "v2", "utxo", address] => {
                    let mut owner = owner.lock().unwrap();
                    let owner = owner.get_or_insert_with(|| address.to_string());
                    answer(if held.unspent && owner == address {
                        json!([{"txid": "11".repeat(32), "vout": 1, "value": "1000000",
                            "confirmations": 6, "height": 1}])
                    } else {
                        json!([])
                    })
                }
                ["api", "v2", "tx", txid] => match held.found {
                    Some(confirmations) if held.unfound_reads == 0 => answer(json!({
                        "txid": txid, "confirmations": confirmations,
                        "blockHeight": (confirmations > 0).then_some(3_620_050),
                    })),
                    _ => {
                        held.unfound_reads = held.unfound_reads.saturating_sub(1);
                        ResponseTemplate::new(400).set_body_json(
                            json!({"error": format!("Transaction '{txid}' not found")}),
                        )
                    }
                },
                ["api", "v2", "sendtx", ..] => {
                    let raw = String::from_utf8(request.body.clone()).unwrap();
                    let txid = zcash_primitives::transaction::Transaction::read(
                        hex::decode(raw).unwrap().as_slice(),
                        zcash_protocol::consensus::BranchId::Sapling,
                    )
                    .unwrap()
                    .txid();
                    answer(json!({"result": txid.to_string()}))
                }
                _ => panic!("unexpected Blockbook request {path}"),
            }
        })
        .mount(&server)
        .await;
    server
}

/// A transfer no indexer finds closes as failed for its expiry once a tip
/// is the reorganization limit past its expiry height and an input of it is
/// still unspent. Not before, not while its input is spent, not while the
/// indexer holds it unconfirmed, and never once it is confirmed: then it
/// takes its outcome.
#[tokio::test]
async fn a_transfer_closes_as_expired_only_on_the_whole_proof() {
    let held = Arc::new(Mutex::new(Indexer {
        tip: 3_620_000,
        unspent: true,
        found: None,
        unfound_reads: 0,
    }));
    let server = blockbook(held.clone()).await;
    let wallet = Wallet::import(CHAIN, &server.uri(), Secret::Phrase(PHRASE)).await;
    let to = wallet.address.clone();
    let built = wallet.build(wallet.request(&to, "0.001")).await.unwrap();
    let signed = wallet.sign(&built).await.unwrap();
    wallet.broadcast(&signed).await.unwrap();
    let service = &wallet.service;
    let poll = || async {
        for tracker in service.status_trackers.write().await.values_mut() {
            tracker.next_check_at_unix = 0.0;
        }
        service.poll_pending_transactions(CHAIN).await.unwrap()
    };
    let record = || async {
        service
            .transaction(built.id.clone())
            .await
            .unwrap()
            .unwrap()
    };
    // Built at 3,620,000, so it expires at 3,620,121.
    let settled = 3_620_121 + 1_000;
    let stored = service.load_send_artifact(built.id.clone()).await.unwrap();
    for (tip, unspent, found) in [
        (settled - 1, true, None),
        (settled, false, None),
        (settled, true, Some(0)),
    ] {
        {
            let mut held = held.lock().unwrap();
            (held.tip, held.unspent, held.found) = (tip, unspent, found);
            // The status read finds nothing; the read after the window may.
            held.unfound_reads = 1;
        }
        assert!(poll().await.is_empty(), "{tip} {unspent} {found:?}");
        assert_eq!(record().await.status, Status::Pending);
    }
    {
        let mut held = held.lock().unwrap();
        (held.unspent, held.found, held.unfound_reads) = (false, Some(1_071), 0);
    }
    assert_eq!(
        service.zcash_unlanded(CHAIN, &stored).await.unwrap(),
        UnlandedSend::Landed(
            crate::api::transaction_status::TransactionStatus::Confirmed {
                succeeded: true,
                block: Some(3_620_050),
            }
        )
    );
    {
        let mut held = held.lock().unwrap();
        (held.unspent, held.found) = (true, None);
    }
    assert_eq!(poll().await.len(), 1);
    let closed = record().await;
    assert_eq!(closed.status, Status::Failed);
    assert_eq!(closed.failure_reason, Some(TransactionFailure::Expired));
}
