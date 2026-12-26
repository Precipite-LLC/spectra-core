//! A Filecoin transfer built, signed and broadcast against a mock Lotus node.
use super::*;
use crate::service::send_stage_support::{Secret, Wallet, node_at, refusal};
use serde_json::{Value, json};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

const PHRASE: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
const SENDER: &str = "f1qode47ievxlxzk6z2viuovedabmn3tq6t57uqhq";
const RECIPIENT: &str = "f12oiips7bvuo3owfeietpqwhb6jf2zlcyoitbvra";
const ETHEREUM: &str = "f410froq7cckvdpkdfabqcjsfvqjw3xle3otsxy5tvsy";
/// Actor addresses: one whose actor has no f410f address, one whose actor
/// has, and one no actor holds.
const ACTOR: &str = "f2ceirceirceirceirceirceirceirceirbcteffa";
const EVM_ACTOR: &str = "f2eirceirceirceirceirceirceirceirccemanvi";
const NO_ACTOR: &str = "f2gmztgmztgmztgmztgmztgmztgmztgmztx2r2hwq";
const GENESIS: &str = "bafy2bzacecnamqgqmifpluoeldx7zzglxcljo6oja4vrmtj7432rphldpdmm2";
const GAS_LIMIT: u64 = 1_526_328;
const PREMIUM: u64 = 100_022;

/// The epoch the chain is at while a test runs.
const SENT_AT: u64 = 5_000;

/// The tipset at `height`, or the last below it: odd epochs have none.
fn tipset(height: u64) -> Value {
    let height = height - height % 2;
    let now = crate::store::now_unix() as u64;
    json!({"Cids": [{"/": format!("tipset-{height}")}], "Height": height,
           "Blocks": [{"Timestamp": now + 30 * height - 30 * SENT_AT}]})
}

/// The height of a tipset by the CID of its block, as [`tipset`] names it.
fn height_of(cid: &Value) -> Option<u64> {
    cid["/"].as_str()?.strip_prefix("tipset-")?.parse().ok()
}

/// What the mock node holds, which a test moves between stages.
struct Node {
    network: &'static str,
    genesis: &'static str,
    /// The sender's balance in attoFIL.
    balance: AtomicU64,
    /// What `MpoolGetNonce` answers: the next nonce, pending messages counted.
    next_nonce: AtomicU64,
    /// What `StateGetActor` answers for the sender: executed messages only.
    executed_nonce: AtomicU64,
    fee_cap: AtomicU64,
    /// Gas an estimate adds for each byte of the message's value, and for
    /// a recipient with no actor yet, which the message creates.
    gas_per_value_byte: AtomicU64,
    new_actor_gas: AtomicU64,
    /// Whether `StateGetActor` names an actor's `f410f` address.
    names_delegated: std::sync::atomic::AtomicBool,
    /// Whether `StateSearchMsg` finds the pushed message mined.
    mined: std::sync::atomic::AtomicBool,
    /// The one message it finds mined otherwise.
    landed: Mutex<Option<String>>,
    /// The head's epoch, `SENT_AT` when a test starts.
    head: AtomicU64,
    /// The epoch of the tipset that used nonce 7, and the message's CID.
    used: Mutex<Option<(u64, String)>>,
    pushed: Mutex<Vec<Value>>,
}

impl Node {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            network: "mainnet",
            genesis: GENESIS,
            balance: AtomicU64::new(5_000_000_000_000_000_000),
            next_nonce: AtomicU64::new(7),
            executed_nonce: AtomicU64::new(7),
            fee_cap: AtomicU64::new(101_213),
            gas_per_value_byte: AtomicU64::new(0),
            new_actor_gas: AtomicU64::new(0),
            names_delegated: true.into(),
            mined: false.into(),
            landed: Mutex::new(None),
            head: AtomicU64::new(SENT_AT),
            used: Mutex::new(None),
            pushed: Mutex::new(Vec::new()),
        })
    }
}

/// The CID the message Lotus is handed lands under, as a node computes it.
fn pushed_cid(pushed: &Value) -> String {
    let message = &pushed["Message"];
    let digits = |field: &str| message[field].as_str().unwrap().parse::<u128>().unwrap();
    let prepared = crate::send::filecoin::PreparedFilecoinMessage {
        sender: message["From"].as_str().unwrap().into(),
        recipient: message["To"].as_str().unwrap().into(),
        nonce: message["Nonce"].as_u64().unwrap(),
        value: digits("Value"),
        method: message["Method"].as_u64().unwrap(),
        gas_limit: message["GasLimit"].as_u64().unwrap(),
        gas_fee_cap: digits("GasFeeCap"),
        gas_premium: digits("GasPremium"),
    };
    use base64::Engine as _;
    let signature = base64::engine::general_purpose::STANDARD
        .decode(pushed["Signature"]["Data"].as_str().unwrap())
        .unwrap();
    prepared.signed_cid(Chain::Filecoin, &signature).unwrap()
}

/// The gas an estimate answers for `message`: a transfer's, more for each
/// byte its value takes on chain, and more again for creating the actor of
/// a recipient that has none (any but the ones `StateGetActor` answers).
fn estimated_gas(node: &Node, message: &Value) -> u64 {
    let value: u128 = message["Value"].as_str().unwrap().parse().unwrap();
    let value_bytes = match value {
        0 => 0,
        value => 1 + 16 - u64::from(value.leading_zeros() / 8),
    };
    let created = !matches!(message["To"].as_str().unwrap(), SENDER | ACTOR | EVM_ACTOR);
    GAS_LIMIT
        + value_bytes * node.gas_per_value_byte.load(Ordering::SeqCst)
        + if created {
            node.new_actor_gas.load(Ordering::SeqCst)
        } else {
            0
        }
}

fn answer(node: &Node, method: &str, params: &Value) -> Value {
    match method {
        "Filecoin.StateNetworkName" => json!(node.network),
        "Filecoin.ChainGetGenesis" => json!({"Cids": [{"/": node.genesis}], "Blocks": []}),
        // A recipient, as the composer's check of it reads it: nothing held.
        "Filecoin.WalletBalance" if params[0] != SENDER => json!("0"),
        "Filecoin.WalletBalance" => json!(node.balance.load(Ordering::SeqCst).to_string()),
        "Filecoin.MpoolGetNonce" => {
            assert_eq!(params[0], SENDER);
            json!(node.next_nonce.load(Ordering::SeqCst))
        }
        "Filecoin.StateGetActor" => match params[0].as_str().unwrap() {
            SENDER => {
                let nonce = match height_of(&params[1][0]) {
                    // The state a tipset starts from has not run its own.
                    Some(height) => {
                        let used = node.used.lock().unwrap();
                        7 + u64::from(used.as_ref().is_some_and(|(at, _)| height > *at))
                    }
                    None => node.executed_nonce.load(Ordering::SeqCst),
                };
                json!({"Nonce": nonce, "Balance": "0", "DelegatedAddress": null})
            }
            ACTOR => json!({"Nonce": 3, "Balance": "0", "DelegatedAddress": null}),
            EVM_ACTOR => json!({"Nonce": 0, "Balance": "0", "DelegatedAddress":
                node.names_delegated.load(Ordering::SeqCst).then_some(ETHEREUM)}),
            _ => Value::Null,
        },
        "Filecoin.GasEstimateMessageGas" => {
            assert_eq!(params[1]["MaxFee"], "70000000000000000");
            let mut message = params[0].clone();
            message["GasLimit"] = json!(estimated_gas(node, &message));
            message["GasFeeCap"] = json!(node.fee_cap.load(Ordering::SeqCst).to_string());
            message["GasPremium"] = json!(PREMIUM.to_string());
            message
        }
        "Filecoin.MpoolPush" => {
            let pushed = params[0].clone();
            node.pushed.lock().unwrap().push(pushed.clone());
            json!({"/": pushed_cid(&pushed)})
        }
        "Filecoin.StateSearchMsg" => {
            let landed = node.landed.lock().unwrap();
            if !node.mined.load(Ordering::SeqCst) && landed.as_deref() != params[1]["/"].as_str() {
                return Value::Null;
            }
            json!({"Message": params[1].clone(), "Receipt": {"ExitCode": 0}, "Height": 9})
        }
        "Filecoin.ChainHead" => tipset(node.head.load(Ordering::SeqCst)),
        "Filecoin.ChainGetTipSetByHeight" => tipset(params[0].as_u64().unwrap()),
        "Filecoin.ChainGetParentMessages" => {
            let parent = height_of(&params[0]).unwrap() - 2;
            let mut messages = vec![json!({"Cid": {"/": "another-sender"},
                "Message": {"From": RECIPIENT, "Nonce": 7}})];
            let used = node.used.lock().unwrap();
            if let Some((_, cid)) = used.as_ref().filter(|(at, _)| *at == parent) {
                messages.push(json!({"Cid": {"/": cid}, "Message": {"From": SENDER, "Nonce": 7}}));
            }
            json!(messages)
        }
        other => panic!("unexpected method {other}"),
    }
}

async fn mock(node: Arc<Node>) -> wiremock::MockServer {
    node_at(move |_, body| {
        let result = answer(&node, body["method"].as_str().unwrap(), &body["params"]);
        Some(json!({"jsonrpc": "2.0", "id": body["id"], "result": result}))
    })
    .await
}

async fn wallet(node: Arc<Node>) -> (Wallet, wiremock::MockServer) {
    let server = mock(node).await;
    let wallet = Wallet::import(Chain::Filecoin, &server.uri(), Secret::Phrase(PHRASE)).await;
    assert_eq!(wallet.address, SENDER);
    (wallet, server)
}

async fn prepared(
    wallet: &Wallet,
    artifact: &SendArtifact,
) -> crate::send::filecoin::PreparedFilecoinMessage {
    let stored = wallet
        .service
        .load_send_artifact(artifact.id.clone())
        .await
        .unwrap();
    let PreparedPayload::Filecoin(prepared) = stored.prepared else {
        panic!("not a Filecoin message");
    };
    prepared
}

#[tokio::test]
async fn a_transfer_is_estimated_signed_and_accepted() {
    let node = Node::new();
    let (wallet, _server) = wallet(node.clone()).await;
    let built = wallet
        .build(wallet.request(RECIPIENT, "1.5"))
        .await
        .unwrap();
    let message = prepared(&wallet, &built).await;
    assert_eq!(message.value, 1_500_000_000_000_000_000);
    assert_eq!(message.nonce, 7);
    assert_eq!(message.method, crate::send::filecoin::METHOD_SEND);
    assert_eq!(
        (message.gas_limit, message.gas_fee_cap, message.gas_premium),
        (GAS_LIMIT, 101_213, u128::from(PREMIUM))
    );
    let stored = wallet
        .service
        .load_send_artifact(built.id.clone())
        .await
        .unwrap();
    assert_eq!(
        stored.request.fee_amount.as_deref(),
        Some(crate::amount::decimal::from_units(u128::from(GAS_LIMIT) * 101_213, 18).as_str())
    );

    let signed = wallet.sign(&built).await.unwrap();
    let cid = signed.transaction_hash.clone().unwrap();
    assert!(crate::derivation::filecoin::is_message_cid(&cid), "{cid}");
    let broadcast = wallet.broadcast(&signed).await.unwrap();
    assert_eq!(broadcast.transaction_hash.as_deref(), Some(cid.as_str()));
    assert!(
        broadcast
            .attempts
            .iter()
            .any(|attempt| attempt.outcome == SubmissionOutcome::Accepted)
    );
    let pushed = node.pushed.lock().unwrap()[0].clone();
    assert_eq!(pushed["Message"]["Nonce"], 7);
    assert_eq!(pushed["Message"]["Value"], "1500000000000000000");
    assert_eq!(pushed["Signature"]["Type"], 1);
}

#[tokio::test]
async fn an_ethereum_style_recipient_is_paid_through_invoke_evm() {
    let node = Node::new();
    let (wallet, _server) = wallet(node).await;
    for (recipient, method) in [
        (ETHEREUM, crate::send::filecoin::METHOD_INVOKE_EVM),
        // An actor with an f410f address, and one with none.
        (EVM_ACTOR, crate::send::filecoin::METHOD_INVOKE_EVM),
        (ACTOR, crate::send::filecoin::METHOD_SEND),
    ] {
        let built = wallet.build(wallet.request(recipient, "1")).await.unwrap();
        assert_eq!(
            prepared(&wallet, &built).await.method,
            method,
            "{recipient}"
        );
    }
    // Nothing creates an actor at an actor address.
    assert!(refusal(wallet.build(wallet.request(NO_ACTOR, "1")).await).contains("No actor"));
}

/// What an actor address names is taken from two nodes, or the only one
/// there is: where one leaves the actor's `f410f` address out, or cannot
/// answer, the send is refused, at its build and again before it is signed,
/// rather than sent to a contract without running its code.
#[tokio::test]
async fn what_an_actor_address_names_takes_two_nodes() {
    let (first, second) = (Node::new(), Node::new());
    let (wallet, server) = wallet(first).await;
    let other = mock(second.clone()).await;
    let serve = |endpoints: Vec<String>| {
        wallet.service.serve(vec![crate::service::ChainEndpoints {
            chain_id: Chain::Filecoin,
            endpoints,
            capabilities: EndpointCapability::ALL.to_vec(),
        }])
    };
    let refused = format!("Filecoin servers do not agree on what {EVM_ACTOR} is. Try again later.");
    serve(vec![server.uri(), other.uri()]).await.unwrap();
    let request = || wallet.request(EVM_ACTOR, "1");
    let built = wallet.build(request()).await.unwrap();
    assert_eq!(
        prepared(&wallet, &built).await.method,
        crate::send::filecoin::METHOD_INVOKE_EVM
    );
    second.names_delegated.store(false, Ordering::SeqCst);
    assert_eq!(refusal(wallet.build(request()).await), refused);
    assert_eq!(refusal(wallet.sign(&built).await), refused);
    // An address that says what it is needs no node's word.
    wallet.build(wallet.request(ETHEREUM, "1")).await.unwrap();
    serve(vec![server.uri(), "http://127.0.0.1:1".into()])
        .await
        .unwrap();
    assert_eq!(
        refusal(wallet.build(request()).await),
        format!(
            "Spectra asks two Filecoin servers what {EVM_ACTOR} is before it pays it, and fewer \
             than two answered. Try again later."
        )
    );
}

/// An ID address is refused, whether or not an actor holds its number: it
/// carries no checksum, and a reorganization can give its number to
/// another actor.
#[tokio::test]
async fn an_id_address_is_refused() {
    let node = Node::new();
    let (wallet, _server) = wallet(node.clone()).await;
    for id in ["f01234", "f09999"] {
        assert_eq!(
            refusal(wallet.build(wallet.request(id, "1")).await),
            format!(
                "{id} is an ID address: it carries no checksum, and the actor it names can \
                 change. Send to that actor's own address."
            )
        );
    }
    assert!(node.pushed.lock().unwrap().is_empty());
}

#[tokio::test]
async fn what_the_network_would_refuse_is_refused_before_signing() {
    let node = Node::new();
    let (wallet, _server) = wallet(node.clone()).await;

    // More than the balance, all of it with no FIL left for gas, a token,
    // another network's address.
    assert!(refusal(wallet.build(wallet.request(RECIPIENT, "6")).await).contains("Insufficient"));
    assert!(refusal(wallet.build(wallet.request(RECIPIENT, "5")).await).contains("Insufficient"));
    let token = wallet.token_request(
        RECIPIENT,
        "1",
        "f410froq7cckvdpkdfabqcjsfvqjw3xle3otsxy5tvsy",
        18,
    );
    assert!(wallet.build(token).await.is_err());
    assert!(
        wallet
            .build(wallet.request("t12oiips7bvuo3owfeietpqwhb6jf2zlcyoitbvra", "1"))
            .await
            .is_err()
    );
    // Gas that would cost more than the 0.07 FIL a message may pay.
    node.fee_cap.store(100_000_000_000, Ordering::SeqCst);
    assert!(refusal(wallet.build(wallet.request(RECIPIENT, "1")).await).contains("0.07 FIL"));
    node.fee_cap.store(101_213, Ordering::SeqCst);
    assert!(wallet.built_nothing().await);

    // Another message from the account takes the nonce between review and
    // signing, or spends the FIL.
    let built = wallet.build(wallet.request(RECIPIENT, "1")).await.unwrap();
    node.next_nonce.store(8, Ordering::SeqCst);
    assert!(refusal(wallet.sign(&built).await).contains("nonce"));
    node.next_nonce.store(7, Ordering::SeqCst);
    node.balance
        .store(1_000_000_000_000_000_000, Ordering::SeqCst);
    assert!(refusal(wallet.sign(&built).await).contains("Insufficient"));
}

#[tokio::test]
async fn a_node_on_another_network_is_refused() {
    for node in [
        Arc::new(Node {
            network: "calibrationnet",
            ..Arc::try_unwrap(Node::new()).ok().unwrap()
        }),
        Arc::new(Node {
            genesis: "bafy2bzacecyaggy24wol5ruvs6qm73gjibs2l2iyhcqmvi7r7a4ph7zx3yqd4",
            ..Arc::try_unwrap(Node::new()).ok().unwrap()
        }),
    ] {
        let (wallet, _server) = wallet(node).await;
        wallet.service.network_checks.forget();
        assert!(wallet.build(wallet.request(RECIPIENT, "1")).await.is_err());
        assert!(wallet.built_nothing().await);
    }
}

#[tokio::test]
async fn a_message_whose_nonce_the_chain_used_is_not_sent_again() {
    let node = Node::new();
    let (wallet, _server) = wallet(node.clone()).await;
    let built = wallet.build(wallet.request(RECIPIENT, "1")).await.unwrap();
    let signed = wallet.sign(&built).await.unwrap();
    wallet.broadcast(&signed).await.unwrap();

    // Another message with its nonce executed: this one can never land.
    node.executed_nonce.store(8, Ordering::SeqCst);
    assert!(refusal(wallet.broadcast(&signed).await).contains("expired"));
    // It is the one that executed.
    node.mined.store(true, Ordering::SeqCst);
    assert!(refusal(wallet.broadcast(&signed).await).contains("already confirmed"));
    assert_eq!(node.pushed.lock().unwrap().len(), 1);
}

/// A pending message is sped up or cancelled by another at its nonce, at a
/// premium past every one signed there: a quarter more and one attoFIL. The
/// one a node took reads as standing in for the other, until a block holds
/// one of them.
#[tokio::test]
async fn a_pending_message_is_replaced_at_its_nonce() {
    use crate::store::persistence_models::TransactionFailure;
    use crate::store::wallet_domain::TransactionKind;
    let node = Node::new();
    let (wallet, _server) = wallet(node.clone()).await;
    let service = &wallet.service;
    let built = wallet
        .build(wallet.request(RECIPIENT, "1.5"))
        .await
        .unwrap();
    let first = wallet.sign(&built).await.unwrap();
    wallet.broadcast(&first).await.unwrap();
    // The pool counts it, so the account's next message comes after it.
    node.next_nonce.store(8, Ordering::SeqCst);
    let listed = service.replaceable_sends().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].core_priced && listed[0].can_speed_up);
    assert_eq!(listed[0].recorded_nonce, Some(7));

    let replace = |id: &str, cancel| service.build_nonce_replacement(id.to_string(), cancel);
    let faster = replace(&first.id, false).await.unwrap();
    let message = prepared(&wallet, &faster).await;
    assert_eq!(
        (message.nonce, message.recipient.as_str(), message.value),
        (7, RECIPIENT, 1_500_000_000_000_000_000)
    );
    assert_eq!(
        (message.gas_premium, message.gas_fee_cap),
        (125_028, 125_028)
    );
    wallet.sign(&faster).await.unwrap();

    // The speed-up was signed and not sent, and may be sent yet.
    let cancel = replace(&first.id, true).await.unwrap();
    let message = prepared(&wallet, &cancel).await;
    assert_eq!(
        (message.nonce, message.recipient.as_str(), message.value),
        (7, SENDER, 0)
    );
    assert_eq!(message.gas_premium, 156_286);
    let cancel = wallet.sign(&cancel).await.unwrap();
    wallet.broadcast(&cancel).await.unwrap();
    let record = async |artifact: &SendArtifact| {
        service
            .transaction(artifact.id.clone())
            .await
            .unwrap()
            .unwrap()
    };
    let replaced_by = |artifact: &SendArtifact| {
        Some(TransactionFailure::Replaced {
            transaction_hash: artifact.transaction_hash.clone().unwrap(),
        })
    };
    assert_eq!(record(&first).await.failure_reason, replaced_by(&cancel));
    let standing = record(&cancel).await;
    assert_eq!(
        (standing.kind, standing.status),
        (TransactionKind::CancelSend, TransactionStatus::Pending)
    );
    assert!(refusal(replace(&cancel.id, false).await).contains("only be cancelled again"));

    // The first was mined all the same.
    node.executed_nonce.store(8, Ordering::SeqCst);
    *node.landed.lock().unwrap() = first.transaction_hash.clone();
    service
        .poll_pending_transactions(Chain::Filecoin)
        .await
        .unwrap();
    assert_eq!(record(&first).await.status, TransactionStatus::Confirmed);
    let cancelled = record(&cancel).await;
    assert_eq!(cancelled.status, TransactionStatus::Failed);
    assert_eq!(cancelled.failure_reason, replaced_by(&first));
}

/// A message whose nonce another used is closed by the tipset that used it,
/// once 900 epochs are above that one. One the node's own search misses,
/// though that tipset holds it, is not taken for lost. The store is one moved
/// to another device, where a send is followed as in its own.
#[tokio::test]
async fn a_nonce_used_outside_the_wallet_closes_the_message_at_it() {
    use crate::store::persistence_models::TransactionFailure;
    let node = Node::new();
    let (wallet, _server) = wallet(node.clone()).await;
    let built = wallet.build(wallet.request(RECIPIENT, "1")).await.unwrap();
    let signed = wallet.sign(&built).await.unwrap();
    wallet.broadcast(&signed).await.unwrap();
    wallet.move_to_another_device();
    node.executed_nonce.store(8, Ordering::SeqCst);
    let own = signed.transaction_hash.clone().unwrap();
    let other = "bafy2bzaceb67vico2p7pkprydl5aq2eswryku4sgjznhwx4u5mcqhk3wrb7hw".to_string();
    let at = SENT_AT + 10;
    for (cid, above, expected) in [
        (&other, 800, (TransactionStatus::Pending, None)),
        (&own, 2_000, (TransactionStatus::Pending, None)),
        (
            &other,
            2_000,
            (
                TransactionStatus::Failed,
                Some(TransactionFailure::NonceUsedElsewhere),
            ),
        ),
    ] {
        *node.used.lock().unwrap() = Some((at, cid.clone()));
        node.head.store(at + above, Ordering::SeqCst);
        wallet.service.status_trackers.write().await.clear();
        wallet
            .service
            .poll_pending_transactions(Chain::Filecoin)
            .await
            .unwrap();
        let record = wallet.service.transaction(signed.id.clone()).await;
        let record = record.unwrap().unwrap();
        assert_eq!((record.status, record.failure_reason), expected, "{above}");
    }
}

/// Nothing is built in the place of a message whose nonce the chain has
/// run, or behind one the node lacks.
#[tokio::test]
async fn a_message_no_pool_would_replace_is_not_replaced() {
    let node = Node::new();
    let (wallet, _server) = wallet(node.clone()).await;
    let built = wallet.build(wallet.request(RECIPIENT, "1")).await.unwrap();
    let signed = wallet.sign(&built).await.unwrap();
    wallet.broadcast(&signed).await.unwrap();
    let cancel = || {
        wallet
            .service
            .build_nonce_replacement(signed.id.clone(), true)
    };
    node.next_nonce.store(6, Ordering::SeqCst);
    node.executed_nonce.store(6, Ordering::SeqCst);
    assert!(refusal(cancel().await).contains("replace that one first"));
    node.next_nonce.store(8, Ordering::SeqCst);
    node.executed_nonce.store(8, Ordering::SeqCst);
    assert!(refusal(cancel().await).contains("nothing to replace"));
}

#[tokio::test]
async fn a_quote_is_the_most_a_transfer_can_cost_and_what_is_left_after_it() {
    let node = Node::new();
    let (wallet, _server) = wallet(node.clone()).await;
    let units = |amount: u128| crate::amount::decimal::from_units(amount, 18);
    let balance = 5_000_000_000_000_000_000u128;
    let fee = u128::from(GAS_LIMIT) * 101_213;
    let max_fee = crate::send::filecoin::MAX_FEE;
    let preview = wallet
        .service
        .preview_filecoin_send(
            Chain::Filecoin,
            SENDER,
            Some((RECIPIENT, 1_500_000_000_000_000_000)),
        )
        .await
        .unwrap();
    assert_eq!(preview.estimated_network_fee, units(fee));
    assert_eq!(preview.spendable_balance, units(balance));
    assert_eq!(preview.max_sendable, units(balance - fee));
    // With no recipient named, what one costs is not known: the quote is
    // the most any message may pay.
    let unnamed = wallet
        .service
        .fetch_shared_send_preview(Chain::Filecoin, SENDER.into())
        .await
        .unwrap();
    assert_eq!(unnamed.estimated_network_fee, units(max_fee));
    assert_eq!(unnamed.max_sendable, units(balance - max_fee));
    // With no FIL there is nothing a node can run.
    node.balance.store(0, Ordering::SeqCst);
    let empty = wallet
        .service
        .preview_filecoin_send(
            Chain::Filecoin,
            SENDER,
            Some((RECIPIENT, 1_500_000_000_000_000_000)),
        )
        .await
        .unwrap();
    assert_eq!(empty.estimated_network_fee, units(max_fee));
    assert_eq!(empty.max_sendable, units(0));
}

/// The maximum a quote offers builds: to the recipient named, with nothing
/// left over, and with none named to any recipient. A message's gas grows
/// with its value's bytes and with creating its recipient's actor, so a
/// maximum priced on a transfer of 1 to the sender itself was refused as
/// insufficient.
#[tokio::test]
async fn the_quoted_maximum_builds() {
    let node = Node::new();
    node.gas_per_value_byte.store(1_300, Ordering::SeqCst);
    node.new_actor_gas.store(2_000_000, Ordering::SeqCst);
    let (wallet, _server) = wallet(node.clone()).await;
    let balance = 5_000_000_000_000_000_000u128;
    let unnamed = wallet
        .service
        .fetch_shared_send_preview(Chain::Filecoin, SENDER.into())
        .await
        .unwrap();
    // A key's account and an Ethereum-style one with no actor yet, and
    // actors that exist.
    for to in [RECIPIENT, ETHEREUM, ACTOR, EVM_ACTOR] {
        let named = wallet
            .service
            .preview_filecoin_send(Chain::Filecoin, SENDER, Some((to, 1)))
            .await
            .unwrap();
        for (quote, exact) in [(&named, true), (&unnamed, false)] {
            let built = wallet
                .build(wallet.request(to, &quote.max_sendable))
                .await
                .unwrap_or_else(|error| panic!("{to} {exact}: {error}"));
            let cost = prepared(&wallet, &built).await.maximum_cost().unwrap();
            assert!(cost <= balance, "{to} {exact}");
            if exact {
                assert_eq!(cost, balance, "{to}");
            }
        }
    }
}

/// The quote is the most the message the build makes can cost: of the
/// amount entered, not of the balance.
#[tokio::test]
async fn a_quote_is_the_fee_the_build_prices() {
    let node = Node::new();
    node.gas_per_value_byte.store(1_300, Ordering::SeqCst);
    let (wallet, _server) = wallet(node.clone()).await;
    let mut fees = Vec::new();
    for (amount, units) in [("0.000000000000000001", 1), ("4", 4 * 10u128.pow(18))] {
        let quote = wallet
            .service
            .preview_filecoin_send(Chain::Filecoin, SENDER, Some((RECIPIENT, units)))
            .await
            .unwrap();
        let mut request = wallet.request(RECIPIENT, amount);
        request.fee_amount = Some(quote.estimated_network_fee.clone());
        let built = wallet.build(request).await.unwrap();
        let fee = prepared(&wallet, &built).await.maximum_fee().unwrap();
        assert_eq!(
            crate::amount::decimal::from_units(fee, 18),
            quote.estimated_network_fee
        );
        fees.push(fee);
    }
    assert!(fees[0] < fees[1]);
}

/// A message never pays more than the fee reviewed: an estimate up to a
/// third above it has its fee cap cut to what the review pays for, and
/// its premium to that cap; one further above is refused.
#[tokio::test]
async fn a_build_priced_above_its_review_is_refused() {
    let node = Node::new();
    let (wallet, _server) = wallet(node.clone()).await;
    let reviewed = u128::from(GAS_LIMIT) * 90_000;
    let build = |fee_cap: u64| {
        node.fee_cap.store(fee_cap, Ordering::SeqCst);
        let mut request = wallet.request(RECIPIENT, "1");
        request.fee_amount = Some(crate::amount::decimal::from_units(reviewed, 18));
        wallet.build(request)
    };
    for asked in [101_213, 120_000] {
        let built = build(asked).await.unwrap();
        let message = prepared(&wallet, &built).await;
        assert_eq!((message.gas_fee_cap, message.gas_premium), (90_000, 90_000));
        assert_eq!(message.maximum_fee(), Some(reviewed));
        let stored = wallet.service.load_send_artifact(built.id).await.unwrap();
        assert_eq!(
            stored.request.fee_amount,
            Some(crate::amount::decimal::from_units(reviewed, 18))
        );
    }
    assert_eq!(
        refusal(build(120_001).await),
        "Network fee changed; build and review again"
    );
    assert_eq!(wallet.service.list_sends().await.unwrap().len(), 2);
}

/// The composer's quote prices the transfer to the recipient named, as the
/// build does, rather than the most any message may pay; none named, or one
/// the quote cannot price (an ID address, which the build refuses), leaves that most standing rather than failing the quote, and
/// the quote says which of the two it is (one entered was said to be none).
#[tokio::test]
async fn the_composers_quote_prices_the_recipient_named() {
    let node = Node::new();
    let (wallet, _server) = wallet(node.clone()).await;
    let mut state = wallet.service.stored_wallet(&wallet.id).await.unwrap();
    let mut coin = Chain::Filecoin.native_holding_template();
    coin.amount = "5".into();
    let holding = coin.deployment_id();
    state.holdings = vec![coin];
    wallet.service.upsert_wallet(state).await.unwrap();
    let fee = |destination: &str| {
        let service = wallet.service.clone();
        let (id, holding) = (wallet.id.clone(), holding.clone());
        let destination = destination.to_string();
        async move {
            let preview = service
                .preview_owned_send(id, holding, "1".into(), destination, None, None, None)
                .await
                .unwrap()
                .unwrap()
                .preview;
            (
                preview.estimated_network_fee,
                preview.fee_basis.unwrap().template,
            )
        }
    };
    let units = |amount: u128| crate::amount::decimal::from_units(amount, 18);
    let most = units(crate::send::filecoin::MAX_FEE);
    assert_eq!(
        fee(RECIPIENT).await,
        (
            units(u128::from(GAS_LIMIT) * 101_213),
            "Gas limit at the fee cap: the most a transfer can cost".into()
        )
    );
    assert_eq!(
        fee("").await,
        (
            most.clone(),
            "No recipient yet: the most any message may pay".into()
        )
    );
    assert_eq!(
        fee("f01234").await,
        (
            most,
            "This recipient could not be priced: the most any message may pay".into()
        )
    );
}
