//! A Tezos transfer built, signed and broadcast against a mock node.
use super::*;
use crate::derivation::primitives::blake2b;
use crate::derivation::tezos::{base58check, prefix};
use crate::service::send_stage_support::{Secret, Wallet, node_at, refusal};
use serde_json::{Value, json};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const PHRASE: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
/// The phrase's accounts 0, 1 and 2 (`tezos-vectors.json`).
const SENDER: &str = "tz1VQA4RP4fLjEEMW2FR4pE9kAg5abb5h5GL";
const SENDER_KEY: &str = "edpku4US3ZykcZifjzSGFCmFr3zRgCKndE82estE4irj4d5oqDNDvf";
const RECIPIENT: &str = "tz1gvekQVEwFFdxT2KrcY6kZgFK1qMN3mmWF";
const EMPTY: &str = "tz1gud9W8wmESYFsjbyqUcD8ZPC3GHQy3zhD";
const CONTRACT: &str = "KT1H5b7LxEExkFd2Tng77TfuWbM5aPvHstPr";
const PROTOCOL: &str = "PtUSHuaiA2pg9vB3Lruk6qkuvu55J41qxECxUuNRXj3HDFmykQy";
const BRANCH: &str = "BLXuuBECtE1bYReydLQTSD1FgYwmgg6VbEBSRf6nHwxrhdNvff5";
const HEAD: &str = "BMURKx3R8bQUpHZAruDcUgEMKCKxmXGKRiwGSJtkt2Lc3C3r2Vm";

/// What the mock node holds, which a test moves between stages.
struct Node {
    chain_id: &'static str,
    protocol: &'static str,
    head: AtomicU64,
    counter: AtomicU64,
    revealed: AtomicBool,
    balance: AtomicU64,
    /// Milligas a simulation adds to every transfer it runs.
    extra_milligas: AtomicU64,
    /// The one amount, in mutez, a contract's code spends another 1,000 gas
    /// on, or 0 for none.
    costly_amount: AtomicU64,
    /// Whether a simulation answers that the network would not apply it.
    fails: AtomicBool,
    /// The keys the simulated reveals named.
    revealed_keys: Mutex<Vec<String>>,
    /// The mutez its protocol burns a byte of storage at.
    cost_per_byte: AtomicU64,
    /// What it forges any operation into.
    forged: Mutex<String>,
}

impl Node {
    fn new(revealed: bool) -> Arc<Self> {
        Arc::new(Self {
            chain_id: "NetXdQprcVkpaWU",
            protocol: PROTOCOL,
            head: AtomicU64::new(1_000),
            counter: AtomicU64::new(7),
            revealed: AtomicBool::new(revealed),
            balance: AtomicU64::new(5_000_000),
            extra_milligas: AtomicU64::new(0),
            costly_amount: AtomicU64::new(0),
            fails: AtomicBool::new(false),
            revealed_keys: Mutex::new(Vec::new()),
            cost_per_byte: AtomicU64::new(250),
            forged: Mutex::new(String::new()),
        })
    }

    fn simulate(&self, body: &Value) -> Value {
        assert_eq!(body["chain_id"], self.chain_id);
        assert_eq!(body["operation"]["branch"], BRANCH);
        let contents = body["operation"]["contents"].as_array().unwrap();
        let answered: Vec<Value> = contents
            .iter()
            .enumerate()
            .map(|(index, content)| {
                let mut answered = content.clone();
                let result = if self.fails.load(Ordering::SeqCst) {
                    json!({"status": "failed", "errors": [
                        {"kind": "temporary", "id": "proto.026-PtUSHuai.contract.balance_too_low"},
                    ]})
                } else if content["kind"] == "reveal" {
                    self.revealed_keys
                        .lock()
                        .unwrap()
                        .push(content["public_key"].as_str().unwrap().into());
                    json!({"status": "applied", "consumed_milligas": "171000"})
                } else {
                    // The first operation of a batch bears its signature check.
                    let costly = self.costly_amount.load(Ordering::SeqCst).to_string();
                    let milligas = if index == 0 { 2_168_788 } else { 2_101_000 }
                        + self.extra_milligas.load(Ordering::SeqCst)
                        + if content["amount"] == costly {
                            1_000_000
                        } else {
                            0
                        };
                    json!({
                        "status": "applied",
                        "consumed_milligas": milligas.to_string(),
                        "allocated_destination_contract": content["destination"] == EMPTY,
                    })
                };
                answered["metadata"] = json!({"operation_result": result});
                answered
            })
            .collect();
        json!({"contents": answered, "signature": body["operation"]["signature"]})
    }
}

async fn mock(node: Arc<Node>) -> wiremock::MockServer {
    node_at(move |url, body| {
        let path = url.path();
        let contracts = "/chains/main/blocks/head/context/contracts/";
        Some(match path {
            "/chains/main/chain_id" => json!(node.chain_id),
            "/chains/main/blocks/head/protocols" => {
                json!({"protocol": node.protocol, "next_protocol": node.protocol})
            }
            "/chains/main/blocks/head/context/constants" => json!({
                "max_operations_time_to_live": 900,
                "cost_per_byte": node.cost_per_byte.load(Ordering::SeqCst).to_string(),
                "origination_size": 257,
                "hard_gas_limit_per_operation": "1040000",
                "hard_storage_limit_per_operation": "60000",
                "hard_gas_limit_per_block": "1040000",
            }),
            _ if path == format!("/chains/main/blocks/{BRANCH}/protocols") => {
                json!({"protocol": node.protocol, "next_protocol": node.protocol})
            }
            _ if path == format!("/chains/main/blocks/{BRANCH}/helpers/forge/operations") => {
                assert_eq!(body["branch"], BRANCH);
                json!(*node.forged.lock().unwrap())
            }
            "/chains/main/blocks/head~2/header" => json!({
                "hash": BRANCH, "level": node.head.load(Ordering::SeqCst) - 2,
            }),
            "/chains/main/blocks/head/header" => json!({
                "hash": HEAD, "level": node.head.load(Ordering::SeqCst),
            }),
            "/chains/main/blocks/head/helpers/scripts/simulate_operation" => node.simulate(body),
            "/injection/operation" => {
                assert_eq!(url.query(), Some("chain=main"));
                let signed = hex::decode(body.as_str().unwrap()).unwrap();
                json!(base58check(&prefix::OPERATION, &blake2b::<32>(&[&signed])))
            }
            _ if path == format!("{contracts}{SENDER}") => json!({
                "balance": node.balance.load(Ordering::SeqCst).to_string(),
                "counter": node.counter.load(Ordering::SeqCst).to_string(),
                "revealed": node.revealed.load(Ordering::SeqCst),
            }),
            // The source's counter in the state the head's grandparent left.
            _ if path
                == format!("/chains/main/blocks/{BRANCH}/context/contracts/{SENDER}/counter") =>
            {
                json!(node.counter.load(Ordering::SeqCst).to_string())
            }
            // The indexer, at the same address, which finds no operation.
            "/v1/head" => json!({"chainId": node.chain_id}),
            _ if path.starts_with("/v1/operations/") => json!([]),
            _ if path == format!("{contracts}{RECIPIENT}") => {
                json!({"balance": "2500000", "counter": "93", "revealed": true})
            }
            _ if path == format!("{contracts}{EMPTY}") => {
                json!({"balance": "0", "counter": "246598707", "revealed": false})
            }
            // What a quote asks about the recipient: an unused address.
            _ if path.starts_with(contracts) && path.ends_with("/balance") => json!("0"),
            _ if path.starts_with("/v1/accounts/") => json!([]),
            other => panic!("unexpected request {other}"),
        })
    })
    .await
}

async fn wallet(node: &Arc<Node>) -> (Wallet, wiremock::MockServer) {
    let server = mock(node.clone()).await;
    let wallet = Wallet::import(Chain::Tezos, &server.uri(), Secret::Phrase(PHRASE)).await;
    assert_eq!(wallet.address, SENDER);
    (wallet, server)
}

async fn prepared(wallet: &Wallet, id: &str) -> (PreparedTezosTransfer, Option<String>) {
    let stored = wallet.service.load_send_artifact(id.into()).await.unwrap();
    let PreparedPayload::Tezos(prepared) = stored.prepared else {
        panic!("not a Tezos transfer");
    };
    (prepared, stored.request.fee_amount)
}

/// The signature `signed` carries verifies, under the generic-operation
/// watermark, with the sender's key.
fn assert_signed_by_sender(signed: &str) {
    use ed25519_dalek::Verifier as _;
    let signed = hex::decode(signed).unwrap();
    let (forged, signature) = signed.split_at(signed.len() - 64);
    let key: [u8; 32] = crate::derivation::tezos::decode_base58check(SENDER_KEY, &prefix::EDPK, 32)
        .unwrap()
        .try_into()
        .unwrap();
    ed25519_dalek::VerifyingKey::from_bytes(&key)
        .unwrap()
        .verify(
            &blake2b::<32>(&[&[0x03], forged]),
            &ed25519_dalek::Signature::from_slice(signature).unwrap(),
        )
        .unwrap();
}

#[tokio::test]
async fn a_revealed_account_sends_within_its_simulated_limits() {
    let node = Node::new(true);
    let (wallet, _server) = wallet(&node).await;
    let built = wallet
        .build(wallet.request(RECIPIENT, "1.5"))
        .await
        .unwrap();
    let (prepared, fee_amount) = prepared(&wallet, &built.id).await;
    assert_eq!(prepared.reveal, None);
    assert_eq!(prepared.amount, 1_500_000);
    assert_eq!(prepared.protocol, PROTOCOL);
    assert_eq!(prepared.branch, BRANCH);
    assert_eq!(prepared.expires_at_level, 998 + 600);
    // 2,168.788 gas simulated, and octez-client's 100 of headroom.
    assert_eq!(prepared.transaction.gas_limit, 2_269);
    assert_eq!(prepared.transaction.storage_limit, 0);
    assert_eq!(prepared.transaction.counter, 8);
    let size = prepared.forge(&[0; 32]).unwrap().len() as u64 + 64;
    let fee = 100 + size + 227 + 100;
    assert_eq!(prepared.total_fee(), u128::from(fee));
    assert_eq!(
        fee_amount.as_deref(),
        Some(crate::amount::decimal::from_units(u128::from(fee), 6).as_str())
    );
    assert!(node.revealed_keys.lock().unwrap().is_empty());

    let signed = wallet.sign(&built).await.unwrap();
    let hash = signed.transaction_hash.clone().unwrap();
    assert!(hash.starts_with('o'));
    assert_signed_by_sender(signed.signed_payload.as_deref().unwrap());
    let broadcast = wallet.broadcast(&signed).await.unwrap();
    assert_eq!(broadcast.transaction_hash.as_deref(), Some(hash.as_str()));
    assert!(
        broadcast
            .attempts
            .iter()
            .any(|attempt| attempt.outcome == SubmissionOutcome::Accepted)
    );
}

#[tokio::test]
async fn an_unrevealed_account_reveals_its_key_with_its_first_transfer() {
    let node = Node::new(false);
    let (wallet, _server) = wallet(&node).await;
    let built = wallet.build(wallet.request(EMPTY, "1")).await.unwrap();
    let (prepared, fee_amount) = prepared(&wallet, &built.id).await;
    // The protocol's own costs: the reveal's 171 gas and a transfer's 2,101,
    // each with 100 of headroom, and the empty recipient's 257 bytes.
    let reveal = prepared.reveal.unwrap();
    assert_eq!(
        (reveal.counter, reveal.gas_limit, reveal.storage_limit),
        (8, 271, 0)
    );
    assert_eq!(prepared.transaction.counter, 9);
    assert_eq!(prepared.transaction.gas_limit, 2_201);
    assert_eq!(prepared.transaction.storage_limit, 257);
    let burn = 257 * 250;
    assert_eq!(prepared.max_burn(Chain::Tezos).unwrap(), burn);
    assert_eq!(
        fee_amount.as_deref(),
        Some(crate::amount::decimal::from_units(prepared.total_fee() + burn, 6).as_str())
    );
    // Nothing was simulated before the key was at hand.
    assert!(node.revealed_keys.lock().unwrap().is_empty());

    let signed = wallet.sign(&built).await.unwrap();
    assert_eq!(*node.revealed_keys.lock().unwrap(), [SENDER_KEY]);
    assert_signed_by_sender(signed.signed_payload.as_deref().unwrap());
    let broadcast = wallet.broadcast(&signed).await.unwrap();
    assert_eq!(broadcast.transaction_hash, signed.transaction_hash);
}

#[tokio::test]
async fn what_the_network_would_refuse_is_refused_before_signing() {
    let node = Node::new(true);
    let (wallet, _server) = wallet(&node).await;

    // A token, more than the account holds, an address that is no Tezos
    // account's.
    let token = wallet.token_request(RECIPIENT, "1", CONTRACT, 6);
    assert!(wallet.build(token).await.is_err());
    assert!(refusal(wallet.build(wallet.request(RECIPIENT, "5")).await).contains("Insufficient"));
    assert!(
        wallet
            .build(wallet.request("tz1VQA4RP4fLjEEMW2FR4pE9kAg5abb5h5GM", "1"))
            .await
            .is_err()
    );
    assert!(wallet.built_nothing().await);

    // Another transaction from the account lands between review and
    // signing.
    let built = wallet.build(wallet.request(RECIPIENT, "1")).await.unwrap();
    node.counter.store(8, Ordering::SeqCst);
    assert!(refusal(wallet.sign(&built).await).contains("counter"));
    node.counter.store(7, Ordering::SeqCst);

    // No block above the head can include it: the last that could is one
    // above the branch's 600 live blocks.
    node.head.store(998 + 600 + 1, Ordering::SeqCst);
    assert!(refusal(wallet.sign(&built).await).contains("expired"));
    node.head.store(1_000, Ordering::SeqCst);

    // The exact batch now needs more gas than was reviewed, or would fail.
    node.extra_milligas.store(150_000, Ordering::SeqCst);
    assert!(refusal(wallet.sign(&built).await).contains("more gas"));
    node.extra_milligas.store(0, Ordering::SeqCst);
    node.fails.store(true, Ordering::SeqCst);
    assert!(refusal(wallet.sign(&built).await).contains("balance_too_low"));
    node.fails.store(false, Ordering::SeqCst);

    // The balance falls below what the transfer can cost.
    node.balance.store(1_000_000, Ordering::SeqCst);
    assert!(refusal(wallet.sign(&built).await).contains("Insufficient"));
    node.balance.store(5_000_000, Ordering::SeqCst);
    assert!(wallet.sign(&built).await.is_ok());
}

/// The maximum a quote offers builds, to the recipient named or, with none
/// named, to any tz address, an empty one included. An amount's Zarith
/// encoding grows with it, and the fee with its bytes, so a maximum priced
/// on an amount of 1 or on a transfer to the sender itself was refused as
/// insufficient.
#[tokio::test]
async fn the_quoted_maximum_builds() {
    for revealed in [true, false] {
        let node = Node::new(revealed);
        let (wallet, _server) = wallet(&node).await;
        for (named, to) in [
            (Some(RECIPIENT), RECIPIENT),
            (Some(EMPTY), EMPTY),
            (None, EMPTY),
            (None, RECIPIENT),
        ] {
            let quote = wallet
                .service
                .preview_tezos_send(Chain::Tezos, SENDER, named)
                .await
                .unwrap();
            let built = wallet
                .build(wallet.request(to, &quote.max_sendable))
                .await
                .unwrap_or_else(|error| panic!("{revealed} {named:?} {to}: {error}"));
            let (prepared, _) = prepared(&wallet, &built.id).await;
            let debited = prepared.most_debited(Chain::Tezos).unwrap();
            assert!(debited <= 5_000_000, "{revealed} {named:?} {to}");
            // To the recipient named, nothing is left over.
            if named == Some(to) {
                assert_eq!(debited, 5_000_000, "{revealed} {to}");
            }
        }
    }
}

/// A quote says what it priced: the transfer to the recipient named, a
/// contract included, or with none named one to a tz address, which a
/// transfer to a contract can exceed.
#[tokio::test]
async fn a_quote_says_whether_it_priced_the_recipient() {
    let node = Node::new(true);
    let (wallet, _server) = wallet(&node).await;
    let basis = |named: Option<&'static str>| {
        let service = wallet.service.clone();
        async move {
            service
                .preview_tezos_send(Chain::Tezos, SENDER, named)
                .await
                .unwrap()
                .fee_basis
                .unwrap()
                .template
        }
    };
    for named in [RECIPIENT, CONTRACT] {
        assert_eq!(
            basis(Some(named)).await,
            "Gas and storage burn of this transfer at the network's minimal fee"
        );
    }
    assert_eq!(
        basis(None).await,
        "Gas at the network's minimal fee, and the storage burn of creating an empty tz recipient; a contract is priced once entered"
    );
}

/// A transfer is built at no more than its quote said: where the network
/// asks for more gas than it did, the build is refused and nothing is left
/// to sign; at the quoted gas, or less, it is built, and its review states
/// what it costs.
#[tokio::test]
async fn a_transfer_dearer_than_its_quote_is_refused() {
    let node = Node::new(true);
    let (wallet, _server) = wallet(&node).await;
    let holding = wallet.service.hold_coin(&wallet.id, "5").await;
    let units = |amount: &str| crate::amount::decimal::to_units(amount, 6).unwrap();
    node.extra_milligas.store(100_000, Ordering::SeqCst);
    let request = wallet
        .service
        .quoted_request(&wallet.id, &holding, "1", RECIPIENT)
        .await
        .unwrap();
    let quoted = units(request.fee_amount.as_deref().unwrap());

    node.extra_milligas.store(300_000, Ordering::SeqCst);
    let refused = refusal(wallet.build(request.clone()).await);
    assert!(refused.contains("Network fee changed"), "{refused}");
    assert!(wallet.built_nothing().await);

    for extra in [100_000, 0] {
        node.extra_milligas.store(extra, Ordering::SeqCst);
        let built = wallet.build(request.clone()).await.unwrap();
        let (prepared, fee_amount) = prepared(&wallet, &built.id).await;
        assert!(prepared.total_fee() <= quoted, "{extra}");
        assert_eq!(units(&fee_amount.unwrap()), prepared.total_fee());
    }
}

/// What a contract's code costs can turn on the amount it is paid, so its
/// quote prices that amount beside the least and the most, and the build of
/// it is within the quote.
#[tokio::test]
async fn a_contract_is_quoted_at_the_amount_it_is_paid() {
    let node = Node::new(true);
    let (wallet, _server) = wallet(&node).await;
    let holding = wallet.service.hold_coin(&wallet.id, "5").await;
    node.costly_amount.store(1_000_000, Ordering::SeqCst);
    let request = wallet
        .service
        .quoted_request(&wallet.id, &holding, "1", CONTRACT)
        .await
        .unwrap();
    let built = wallet.build(request.clone()).await.unwrap();
    let (prepared, _) = prepared(&wallet, &built.id).await;
    assert_eq!(prepared.transaction.gas_limit, 3_269);
    assert_eq!(
        crate::amount::decimal::to_units(request.fee_amount.as_deref().unwrap(), 6),
        Some(prepared.total_fee())
    );
}

#[tokio::test]
async fn an_unrevealed_account_cannot_first_pay_a_contract() {
    let node = Node::new(false);
    let (wallet, _server) = wallet(&node).await;
    assert!(refusal(wallet.build(wallet.request(CONTRACT, "1")).await).contains("revealed"));
    assert!(wallet.built_nothing().await);
}

#[tokio::test]
async fn another_network_is_refused() {
    let node = Arc::new(Node {
        chain_id: "NetXnHfVqm9iesp",
        ..Arc::try_unwrap(Node::new(true)).ok().unwrap()
    });
    let (wallet, _server) = wallet(&node).await;
    assert!(wallet.build(wallet.request(RECIPIENT, "1")).await.is_err());
    assert!(wallet.built_nothing().await);
}

/// Under a protocol the registry does not list, a transfer is sent while the
/// network states constants within the listed ones and forges the transfer
/// into core's own bytes, and is refused before signing otherwise.
#[tokio::test]
async fn an_unlisted_protocol_is_signed_for_only_as_its_nodes_forge() {
    const NEXT: &str = "PtTALLiNtPec7mE7yY4m3k26J8Qukef3E3ehzhfXgFZKGtDdAXu";
    let node = Arc::new(Node {
        protocol: NEXT,
        counter: AtomicU64::new(6),
        ..Arc::try_unwrap(Node::new(true)).ok().unwrap()
    });
    let (wallet, _server) = wallet(&node).await;
    let build = || wallet.build(wallet.request(RECIPIENT, "1.5"));
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/tezos-vectors.json")).unwrap();
    let forged = vectors["operations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|operation| operation["name"] == "transfer at the least fee")
        .and_then(|operation| operation["forged"].as_str())
        .unwrap();
    let other = format!("{forged}00");

    *node.forged.lock().unwrap() = other.clone();
    assert!(refusal(build().await).contains(NEXT));
    *node.forged.lock().unwrap() = forged.into();
    node.cost_per_byte.store(251, Ordering::SeqCst);
    assert!(refusal(build().await).contains(NEXT));
    assert!(wallet.built_nothing().await);

    node.cost_per_byte.store(250, Ordering::SeqCst);
    let built = build().await.unwrap();
    let (prepared, _) = prepared(&wallet, &built.id).await;
    assert_eq!(prepared.protocol, NEXT);
    assert_eq!(prepared.total_fee(), 577);
    assert_eq!(prepared.expires_at_level, 998 + 900);
    // Nothing is signed that the network no longer forges alike.
    *node.forged.lock().unwrap() = other;
    assert!(refusal(wallet.sign(&built).await).contains(NEXT));
    *node.forged.lock().unwrap() = forged.into();
    let signed = wallet.sign(&built).await.unwrap();
    let payload = signed.signed_payload.as_deref().unwrap();
    assert!(payload.starts_with(forged));
    assert_signed_by_sender(payload);
}

/// A signed transfer is expired, its counter free and its rebroadcast
/// refused, once the block two below the head is the last that can include
/// it (its branch's level, `max_operations_ttl` and one more). While only
/// the head has reached that level, another block there could still include
/// it, so it goes again.
#[tokio::test]
async fn a_signed_transfer_expires_with_the_final_block_that_could_include_it() {
    let node = Node::new(true);
    let (wallet, server) = wallet(&node).await;
    wallet.add_endpoint("tezos-rpc", &server.uri()).await;
    wallet.add_endpoint("tzkt", &server.uri()).await;
    let built = wallet.build(wallet.request(RECIPIENT, "1")).await.unwrap();
    let signed = wallet.sign(&built).await.unwrap();
    wallet.broadcast(&signed).await.unwrap();
    let last = 998 + 600 + 1;
    for (head, expired) in [(last - 1, false), (last + 1, false), (last + 2, true)] {
        node.head.store(head, Ordering::SeqCst);
        let stored = wallet
            .service
            .load_send_artifact(signed.id.clone())
            .await
            .unwrap();
        assert_eq!(
            wallet
                .service
                .signed_send_expired(Chain::Tezos, &stored)
                .await
                .unwrap(),
            expired,
            "{head}"
        );
    }
    assert!(refusal(wallet.broadcast(&signed).await).contains("expired"));
    node.head.store(last + 1, Ordering::SeqCst);
    wallet.broadcast(&signed).await.unwrap();
}

/// One server's word does not expire a signed transfer where the network has
/// another: the second must say so too, and while it cannot be asked nothing
/// is settled. That the transfer still may land is one server's word. (The
/// first answer decided.)
#[tokio::test]
async fn one_server_does_not_expire_a_signed_transfer() {
    let (ahead, behind) = (Node::new(true), Node::new(true));
    let (wallet, server) = wallet(&ahead).await;
    let other = mock(behind.clone()).await;
    let built = wallet.build(wallet.request(RECIPIENT, "1")).await.unwrap();
    let signed = wallet.sign(&built).await.unwrap();
    let service = &wallet.service;
    let serve = |url: String| {
        service.serve(vec![crate::service::ChainEndpoints {
            capabilities: EndpointCapability::ALL.to_vec(),
            chain_id: Chain::Tezos,
            endpoints: vec![server.uri(), url],
        }])
    };
    serve(other.uri()).await.unwrap();
    let stored = service.load_send_artifact(signed.id.clone()).await.unwrap();
    let expired = || service.signed_send_expired(Chain::Tezos, &stored);
    let past = 998 + 600 + 3;
    ahead.head.store(past, Ordering::SeqCst);
    assert!(!expired().await.unwrap());
    behind.head.store(past, Ordering::SeqCst);
    assert!(expired().await.unwrap());
    serve("http://127.0.0.1:1".into()).await.unwrap();
    assert!(expired().await.is_err());
}

/// A transfer no status read finds closes as failed for its expiry once a
/// node's head is two blocks past the last level that can include it (its
/// branch's level, `max_operations_ttl` and one more) and the source's
/// counter in the state that block left is still below the transfer's.
/// Not before, and not while the counter has reached the transfer's. The
/// store is one moved to another device.
#[tokio::test]
async fn a_transfer_closes_as_expired_only_on_the_whole_proof() {
    use crate::store::persistence_models::TransactionFailure;
    use crate::store::wallet_domain::TransactionStatus as Status;
    let node = Node::new(true);
    let (wallet, server) = wallet(&node).await;
    wallet.add_endpoint("tezos-rpc", &server.uri()).await;
    wallet.add_endpoint("tzkt", &server.uri()).await;
    let built = wallet
        .build(wallet.request(RECIPIENT, "1.5"))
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
            .poll_pending_transactions(Chain::Tezos)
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
    wallet.move_to_another_device();
    // Branch 998, so level 998 + 600 + 1 is the last that can include it.
    let last = 998 + 600 + 1;

    // The block two below the head is short of that level.
    node.head.store(last + 1, Ordering::SeqCst);
    assert!(poll().await.is_empty());
    assert_eq!(record().await.status, Status::Pending);
    // The counter has reached the transfer's.
    node.head.store(last + 2, Ordering::SeqCst);
    node.counter.store(8, Ordering::SeqCst);
    assert!(poll().await.is_empty());
    assert_eq!(record().await.status, Status::Pending);

    node.counter.store(7, Ordering::SeqCst);
    assert_eq!(poll().await.len(), 1);
    let closed = record().await;
    assert_eq!(closed.status, Status::Failed);
    assert_eq!(closed.failure_reason, Some(TransactionFailure::Expired));
}
