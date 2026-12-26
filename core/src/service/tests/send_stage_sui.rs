//! A Sui send's last epoch against a mock node: signed only with a whole
//! epoch ahead of it, broadcast through it, and closed as never landed on
//! the whole proof alone. And its cancel, which settles with it, and a send
//! that spends the address balance.
use super::*;
use crate::api::sui_graphql::node as graphql;
use crate::send::stages::SubmissionOutcome;
use crate::service::send_stage_support::{Secret, Wallet, node};
use crate::store::persistence_models::TransactionFailure;
use crate::store::wallet_domain::{TransactionKind, TransactionStatus as Status};
use serde_json::{Value, json};
use std::sync::Mutex;

const PHRASE: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

/// What the mock node holds, which a test moves between stages.
struct Ledger {
    epoch: u64,
    /// The oldest epoch whose transactions the node keeps.
    kept: u64,
    /// The last send's digest, which the node answers its submission with.
    digest: Option<String>,
    /// That send's effects, which a status read does not find yet.
    effects: Value,
    /// The digest a status read finds in a checkpoint.
    landed: Option<String>,
    /// Who last asked for its coins.
    owner: String,
    /// Whether the wallet holds its one coin object.
    coin: bool,
    /// What its address balance holds.
    address_balance: u128,
}

fn ledger() -> Arc<Mutex<Ledger>> {
    Arc::new(Mutex::new(Ledger {
        epoch: 10,
        kept: 0,
        digest: None,
        effects: Value::Null,
        landed: None,
        owner: String::new(),
        coin: true,
        address_balance: 0,
    }))
}

/// The wallet's one coin, at the version nothing has used.
fn coin() -> Value {
    graphql::coin(
        &format!("0x{}", "33".repeat(32)),
        7,
        "0x2::sui::SUI",
        200_000_000,
    )
}

fn landed(digest: Option<&str>) -> Value {
    json!({"digest": digest, "status": "SUCCESS", "checkpoint": {"sequenceNumber": 9}})
}

async fn imported(ledger: &Arc<Mutex<Ledger>>) -> (Wallet, wiremock::MockServer) {
    let state = ledger.clone();
    let server = node(move |_, body| {
        let mut ledger = state.lock().unwrap();
        let variables = &body["variables"];
        let data = match body["operationName"].as_str().unwrap() {
            "Chain" => graphql::chain(Chain::Sui),
            "Epoch" => graphql::epoch(ledger.epoch, 1000),
            "Simulate" => graphql::simulated(true, [1_000_000, 1_976_000, 978_120]),
            "Objects" => {
                ledger.owner = variables["owner"].as_str().unwrap().into();
                let coins = ledger.coin.then(coin).into_iter().collect();
                graphql::objects(&ledger.owner, coins)
            }
            "Balance" => {
                let coins = if ledger.coin { 200_000_000 } else { 0 };
                graphql::balance(coins, ledger.address_balance)
            }
            "Object" => graphql::owned(coin(), &ledger.owner),
            "Execute" => graphql::executed(ledger.digest.as_deref().unwrap()),
            "Status" => {
                let digest = variables["digest"].as_str();
                let found = digest.is_some() && digest == ledger.landed.as_deref();
                json!({"transactionEffects": found.then(|| landed(digest))})
            }
            "Between" => {
                let sent = variables["digest"].as_str() == ledger.digest.as_deref();
                let effects = if sent {
                    ledger.effects.clone()
                } else {
                    Value::Null
                };
                graphql::between(effects, ledger.epoch, ledger.kept)
            }
            other => panic!("unexpected Sui operation {other}"),
        };
        Some(json!({"data": data}))
    })
    .await;
    let wallet = Wallet::import(Chain::Sui, &server.uri(), Secret::Phrase(PHRASE)).await;
    (wallet, server)
}

#[tokio::test]
async fn a_send_lands_through_its_last_epoch_or_closes_on_the_whole_proof() {
    for found in [false, true] {
        let ledger = ledger();
        let (wallet, _server) = imported(&ledger).await;
        let recipient = format!("0x{}", "22".repeat(32));
        let built = wallet
            .build(wallet.request(&recipient, "0.1"))
            .await
            .unwrap();
        // Epoch 11, its last, has begun and can end any minute.
        ledger.lock().unwrap().epoch = 11;
        let refusal = wallet.sign(&built).await.unwrap_err().to_string();
        assert!(refusal.contains("epoch changed"), "{refusal}");
        ledger.lock().unwrap().epoch = 10;
        let signed = wallet.sign(&built).await.unwrap();
        {
            let mut ledger = ledger.lock().unwrap();
            ledger.digest = signed.transaction_hash.clone();
            ledger.epoch = 11;
        }
        let sent = wallet.broadcast(&signed).await.unwrap();
        assert_eq!(sent.attempts[0].outcome, SubmissionOutcome::Accepted);

        let service = &wallet.service;
        let poll = || async {
            for tracker in service.status_trackers.write().await.values_mut() {
                tracker.next_check_at_unix = 0.0;
            }
            service.poll_pending_transactions(Chain::Sui).await.unwrap()
        };
        let record = || async {
            service
                .transaction(built.id.clone())
                .await
                .unwrap()
                .unwrap()
        };
        // Its last epoch still runs; the node keeps nothing from epoch 10,
        // which the send could have landed in.
        for (epoch, kept) in [(11, 0), (12, 11)] {
            {
                let mut ledger = ledger.lock().unwrap();
                (ledger.epoch, ledger.kept) = (epoch, kept);
            }
            assert!(poll().await.is_empty(), "{epoch} {kept}");
            assert_eq!(record().await.status, Status::Pending);
        }
        {
            let mut ledger = ledger.lock().unwrap();
            ledger.kept = 10;
            if found {
                ledger.effects = landed(signed.transaction_hash.as_deref());
            }
        }
        assert_eq!(poll().await.len(), 1);
        let closed = record().await;
        if found {
            assert_eq!(closed.status, Status::Confirmed);
        } else {
            assert_eq!(closed.status, Status::Failed);
            assert_eq!(closed.failure_reason, Some(TransactionFailure::Expired));
        }
    }
}

/// What the coin objects lack of an amount and its budget comes from the
/// address balance, and no more than it holds. Two sends alike are two
/// transactions, and each signs as it was reviewed. One that a coin object
/// pays in part can be cancelled; one the address balance pays alone uses up
/// nothing a cancel could take first.
#[tokio::test]
async fn a_send_takes_from_the_address_balance_what_coin_objects_lack() {
    let ledger = ledger();
    let (wallet, _server) = imported(&ledger).await;
    let service = &wallet.service;
    let recipient = format!("0x{}", "22".repeat(32));
    let build = async |amount: &str| wallet.build(wallet.request(&recipient, amount)).await;
    let drawn = async |built: &SendArtifact| {
        service.prepared_json(built).await["Sui"]["draw"]["gas"]
            .as_u64()
            .unwrap_or(0)
    };
    let short = |error: SpectraBridgeError| {
        let error = error.to_string();
        assert!(
            error.contains("Insufficient 0x2::sui::SUI balance"),
            "{error}"
        );
    };

    ledger.lock().unwrap().address_balance = 100_000_000;
    // 0.19 SUI and the budget of 0.01 are what the coin holds.
    assert_eq!(drawn(&build("0.19").await.unwrap()).await, 0);
    let mixed = build("0.29").await.unwrap();
    assert_eq!(drawn(&mixed).await, 100_000_000);
    short(build("0.290000001").await.unwrap_err());

    // Reviewed with more than the address balance holds by the time it is
    // signed.
    ledger.lock().unwrap().address_balance = 99_999_999;
    short(wallet.sign(&mixed).await.unwrap_err());
    ledger.lock().unwrap().address_balance = 100_000_000;
    let submit = async |built: &SendArtifact| {
        let signed = wallet.sign(built).await.unwrap();
        ledger.lock().unwrap().digest = signed.transaction_hash.clone();
        wallet.broadcast(&signed).await.unwrap();
        signed.transaction_hash.unwrap()
    };
    let mixed_hash = submit(&mixed).await;
    let listed = service.replaceable_sends().await.unwrap();
    assert_eq!(listed.len(), 1);

    ledger.lock().unwrap().coin = false;
    let alike = [build("0.02").await.unwrap(), build("0.02").await.unwrap()];
    let hashes = [submit(&alike[0]).await, submit(&alike[1]).await];
    assert_ne!(hashes[0], hashes[1]);
    assert_eq!(drawn(&alike[0]).await, 30_000_000);
    let listed = service.replaceable_sends().await.unwrap();
    assert_eq!(listed.len(), 1, "{mixed_hash} alone");
    assert!(
        service
            .build_send_cancel(alike[0].id.clone())
            .await
            .is_err()
    );
}

/// A pending send's cancel is paid with the send's own gas coin and takes
/// over its reservation. Whichever of the two lands, the other is failed,
/// replaced by it.
#[tokio::test]
async fn a_cancel_and_its_send_settle_whichever_lands() {
    for cancelled in [true, false] {
        let ledger = ledger();
        let (wallet, _server) = imported(&ledger).await;
        let service = &wallet.service;
        let submit = async |built: &SendArtifact| {
            let signed = wallet.sign(built).await.unwrap();
            ledger.lock().unwrap().digest = signed.transaction_hash.clone();
            wallet.broadcast(&signed).await.unwrap();
            signed
        };
        let recipient = format!("0x{}", "22".repeat(32));
        let built = wallet
            .build(wallet.request(&recipient, "0.1"))
            .await
            .unwrap();
        let send = submit(&built).await;
        let listed = service.replaceable_sends().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert!(listed[0].core_priced && !listed[0].can_speed_up);

        let built = service.build_send_cancel(send.id.clone()).await.unwrap();
        let prepared = service.prepared_json(&built).await;
        let sent = service.prepared_json(&send).await;
        assert_eq!(prepared["SuiMerge"]["gas"], sent["Sui"]["objects"]);
        let cancel = submit(&built).await;
        assert!(service.build_send_cancel(cancel.id.clone()).await.is_err());

        let (winner, loser) = if cancelled {
            (&cancel, &send)
        } else {
            (&send, &cancel)
        };
        ledger.lock().unwrap().landed = winner.transaction_hash.clone();
        for tracker in service.status_trackers.write().await.values_mut() {
            tracker.next_check_at_unix = 0.0;
        }
        service.poll_pending_transactions(Chain::Sui).await.unwrap();
        let record = async |artifact: &SendArtifact| {
            service
                .transaction(artifact.id.clone())
                .await
                .unwrap()
                .unwrap()
        };
        assert_eq!(record(&cancel).await.kind, TransactionKind::CancelSend);
        assert_eq!(record(winner).await.status, Status::Confirmed);
        let lost = record(loser).await;
        assert_eq!(lost.status, Status::Failed);
        assert_eq!(
            lost.failure_reason,
            Some(TransactionFailure::Replaced {
                transaction_hash: winner.transaction_hash.clone().unwrap(),
            })
        );
    }
}
