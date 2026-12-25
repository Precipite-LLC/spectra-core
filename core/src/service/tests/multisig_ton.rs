//! A TON multisig v2 (`ton-multisig.json`, its code the contract's build)
//! against a toncenter whose multisig and order states the test sets: the
//! account as the contract holds it, the order a session builds, and each
//! proposal and approval the contract would refuse, refused before anything
//! is sent. What a proposal and an approval attach is checked in the wallet
//! message sent, the approval against @ton/core's.

use super::*;
use crate::derivation::ton::TonWalletVersion;
use crate::secrets::backends::InMemorySecretStore;
use crate::secrets::wallet::store_seed_phrase;
use base64::engine::general_purpose::STANDARD;
use serde_json::Value;
use std::sync::Mutex;
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

const TON: u64 = 1_000_000_000;

fn fixture() -> Value {
    serde_json::from_str(include_str!("../../../tests/fixtures/ton-multisig.json")).unwrap()
}

fn mnemonic(index: usize) -> (String, [u8; 32]) {
    let fixture: Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/ton-mnemonics.json")).unwrap();
    let entry = &fixture["mnemonics"][index];
    (
        entry["mnemonic"].as_str().unwrap().into(),
        hex::decode(entry["public_key"].as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap(),
    )
}

fn boc(value: &Value) -> Cell {
    cell_from_boc(&hex::decode(value["boc_hex"].as_str().unwrap()).unwrap()).unwrap()
}

fn account(address: &str) -> TonAccount {
    account_of(address).unwrap()
}

/// An order deployed at its number: its approvals by index, whether it was
/// sent for execution, and what it carries.
struct Order {
    approvals: Vec<u8>,
    sent: bool,
    expiration: u64,
    order: Cell,
}

/// What the loopback toncenter holds: the multisig's balance, its order 5
/// once deployed, every external message sent, base64, whether it refuses
/// the next, and the traces its indexer answers.
struct Toncenter {
    balance: u64,
    order: Option<Order>,
    sent: Vec<String>,
    refuses: bool,
    traces: Vec<Value>,
}

/// Order 5's data as the Order contract keeps it.
fn order_data(order: &Order) -> Cell {
    let multisig = account(fixture()["multisig"]["raw"].as_str().unwrap());
    let mask = order
        .approvals
        .iter()
        .fold(0u64, |mask, index| mask | 1 << index);
    let mut data = Cell::default();
    data.address(multisig.0, &multisig.1).unwrap();
    for word in [0, 0, 0, 5] {
        data.uint(word, 64).unwrap();
    }
    data.uint(2, 8)
        .unwrap()
        .uint(u64::from(order.sent), 1)
        .unwrap()
        .reference(boc(&fixture()["multisig"]["signers_cell"]))
        .unwrap();
    for word in [0, 0, 0, mask] {
        data.uint(word, 64).unwrap();
    }
    data.uint(order.approvals.len() as u64, 8)
        .unwrap()
        .uint(order.expiration, 48)
        .unwrap()
        .reference(order.order.clone())
        .unwrap();
    data
}

async fn toncenter() -> (MockServer, Arc<Mutex<Toncenter>>) {
    let live = Arc::new(Mutex::new(Toncenter {
        balance: 3 * TON,
        order: None,
        sent: Vec::new(),
        refuses: false,
        traces: Vec::new(),
    }));
    let state = live.clone();
    let fixture = fixture();
    let multisig = account(fixture["multisig"]["raw"].as_str().unwrap());
    let order_address = ton::order_address(&multisig, 5).unwrap();
    let code = STANDARD.encode(include_bytes!(
        "../../../tests/fixtures/ton-multisig-code.boc"
    ));
    let data = STANDARD.encode(
        hex::decode(
            fixture["multisig"]["data_at_next_order_seqno"]["boc_hex"]
                .as_str()
                .unwrap(),
        )
        .unwrap(),
    );
    let (root_hash, file_hash) = Chain::Ton.ton_zero_state().unwrap();
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(move |request: &Request| {
            let mut live = state.lock().unwrap();
            let query: HashMap<String, String> = request.url.query_pairs().into_owned().collect();
            let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
            let address = query
                .get("address")
                .or(body["address"].as_str().map(str::to_string).as_ref())
                .map(|address| account(address));
            let information = |address: TonAccount| {
                if address == multisig {
                    json!({"state": "active", "balance": live.balance.to_string(),
                        "code": code, "data": data})
                } else if address == order_address {
                    match &live.order {
                        Some(order) => json!({"state": "active", "balance": "0", "code": "",
                            "data": STANDARD.encode(order_data(order).to_boc().unwrap())}),
                        None => json!({"state": "uninitialized", "balance": "0",
                            "code": "", "data": ""}),
                    }
                } else {
                    // A signer's W5 wallet, its next seqno 4.
                    let mut held = Cell::default();
                    held.uint(1, 1).unwrap().uint(4, 32).unwrap();
                    held.uint(0, 32).unwrap().bytes(&[7; 32]).unwrap();
                    held.uint(0, 1).unwrap();
                    json!({"state": "active", "balance": (2 * TON).to_string(),
                        "code": "", "data": STANDARD.encode(held.to_boc().unwrap()),
                        "sync_utime": u32::MAX})
                }
            };
            let indexed = match request.url.path() {
                "/v3/masterchainInfo" => {
                    let (id, root, file) = Chain::Ton.ton_first_block().unwrap();
                    Some(
                        json!({"first": {"workchain": -1, "shard": "8000000000000000",
                        "seqno": 1, "global_id": id, "root_hash": root, "file_hash": file}}),
                    )
                }
                "/v3/traces" => Some(json!({ "traces": live.traces })),
                _ => None,
            };
            if let Some(answer) = indexed {
                return ResponseTemplate::new(200).set_body_json(answer);
            }
            let result = match request.url.path() {
                "/getMasterchainInfo" => json!({"init": {"workchain": -1, "seqno": 0,
                    "root_hash": root_hash, "file_hash": file_hash}}),
                "/getAddressInformation" => information(address.unwrap()),
                "/getAddressBalance" => information(address.unwrap())["balance"].clone(),
                "/runGetMethod" => {
                    assert_eq!(body["method"], "seqno");
                    json!({"exit_code": 0, "stack": [["num", "0x4"]]})
                }
                "/sendBocReturnHash" if live.refuses => return ResponseTemplate::new(400),
                "/sendBocReturnHash" => {
                    let sent = body["boc"].as_str().unwrap();
                    live.sent.push(sent.into());
                    let message = STANDARD.decode(sent).unwrap();
                    json!({"hash": STANDARD.encode(
                        crate::derivation::ton::boc_root_hash(&message).unwrap())})
                }
                other => panic!("unexpected {other}"),
            };
            ResponseTemplate::new(200).set_body_json(json!({"ok": true, "result": result}))
        })
        .mount(&server)
        .await;
    (server, live)
}

/// The watched multisig; signers 0 and 2's W5 wallets; and a v4R2 wallet
/// of signer 1's key, which is not the signer's account.
async fn wallets() -> (
    Arc<WalletService>,
    MockServer,
    Arc<Mutex<Toncenter>>,
    crate::test_support::TempPath,
) {
    let (server, live) = toncenter().await;
    let service = WalletService::serving(vec![ChainEndpoints {
        capabilities: EndpointCapability::ALL.to_vec(),
        chain_id: Chain::Ton,
        endpoints: vec![server.uri()],
    }])
    .unwrap();
    let db = crate::test_support::temp_path("ton-multisig.sqlite");
    service.opened(db.to_string_lossy().into()).await.unwrap();
    let secrets = Arc::new(InMemorySecretStore::new());
    service.set_secret_store(secrets.clone());
    let fixture = fixture();
    let mut wallets = vec![(
        WalletState::single_address(
            "vault",
            "Vault",
            Chain::Ton,
            fixture["multisig"]["address"].as_str().unwrap(),
            None,
            true,
        ),
        None,
    )];
    for (id, index, version) in [
        ("t0", 0, TonWalletVersion::W5),
        ("t2", 2, TonWalletVersion::W5),
        ("outsider", 1, TonWalletVersion::V4R2),
    ] {
        let (phrase, public) = mnemonic(index);
        let address = version.address(&public, Chain::Ton).unwrap();
        assert_eq!(
            account(&address) == account(fixture["signers"][index]["raw"].as_str().unwrap()),
            version == TonWalletVersion::W5
        );
        wallets.push((
            WalletState::single_address(id, id, Chain::Ton, address, None, false),
            Some(phrase),
        ));
    }
    for (wallet, phrase) in wallets {
        if let Some(phrase) = phrase {
            store_seed_phrase(&*secrets, &wallet.id, &phrase, &Default::default(), None).unwrap();
        }
        service.upsert_wallet(wallet).await.unwrap();
    }
    (service, server, live, db)
}

fn destination() -> TonAccount {
    (0, [0x55; 32])
}

fn spend(tons: u64) -> MultisigSpend {
    MultisigSpend {
        to_address: friendly_address(0, &destination().1, false),
        amount: tons.to_string(),
        fee_rate: None,
        expires_in_secs: None,
        memo: None,
    }
}

/// The internal message an external W5 message carries: its destination,
/// bounce flag, value, body opcode, and its cell's hash.
fn carried(external: &str) -> (TonAccount, bool, u128, u64, String) {
    let external = cell_from_boc(&STANDARD.decode(external).unwrap()).unwrap();
    let body = external.reader().reference().unwrap();
    let actions = body.reader().reference().unwrap();
    let mut list = actions.reader();
    list.reference().unwrap();
    let message = list.reference().unwrap();
    let mut read = message.reader();
    assert_eq!(read.uint(1).unwrap(), 0, "an internal message");
    read.bit().unwrap();
    let bounce = read.bit().unwrap();
    read.bit().unwrap();
    assert_eq!(read.uint(2).unwrap(), 0);
    let destination = read.address().unwrap();
    let value = read.coins().unwrap();
    assert!(!read.bit().unwrap(), "no other currencies");
    read.coins().unwrap();
    read.coins().unwrap();
    read.uint(64).unwrap();
    read.uint(32).unwrap();
    assert!(!read.bit().unwrap(), "no state init");
    let op = match read.bit().unwrap() {
        true => read.reference().unwrap().reader().uint(32).unwrap(),
        false => read.uint(32).unwrap(),
    };
    (
        destination,
        bounce,
        value,
        op,
        hex::encode(message.hash_depth().0),
    )
}

async fn sign(
    service: &WalletService,
    session: &MultisigSession,
    signer: &str,
) -> Result<MultisigSession, String> {
    service
        .sign_multisig(
            session.id.clone(),
            session.review_digest.clone(),
            Some(signer.into()),
            None,
        )
        .await
        .map_err(|error| error.to_string())
}

/// Order 5 as the multisig deploys it on signer 0's proposal.
fn deployed(proposed: &MultisigSession) -> Order {
    let shared: Value = serde_json::from_str(&proposed.data).unwrap();
    let order = STANDARD.decode(shared["order"].as_str().unwrap()).unwrap();
    Order {
        approvals: vec![0],
        sent: false,
        expiration: proposed.expires_at.unwrap(),
        order: cell_from_boc(&order).unwrap(),
    }
}

/// The indexer's committed trace of the external message `hash` to the first
/// of `accounts`: each sends the next `nanotons`, and the last sends nothing.
fn trace_through(hash: &str, accounts: &[TonAccount], nanotons: u64) -> Value {
    let message = |to: usize| match to.checked_sub(1) {
        None => json!({"hash": hash, "source": null, "destination": raw(&accounts[to])}),
        Some(from) => json!({"hash": STANDARD.encode([to as u8; 32]),
            "source": raw(&accounts[from]), "destination": raw(&accounts[to]),
            "value": nanotons.to_string(), "bounce": true, "bounced": false}),
    };
    let transactions: serde_json::Map<String, Value> = (0..accounts.len())
        .map(|at| {
            let sends = if at + 1 < accounts.len() {
                vec![message(at + 1)]
            } else {
                Vec::new()
            };
            let transaction = json!({
                "account": raw(&accounts[at]), "mc_block_seqno": 90, "emulated": false,
                "finality": "finalized", "in_msg": message(at), "out_msgs": sends,
                "description": {"aborted": false,
                    "compute_ph": {"skipped": false, "success": true, "exit_code": 0},
                    "action": {"success": true, "valid": true, "no_funds": false,
                        "result_code": 0, "skipped_actions": 0}},
            });
            (STANDARD.encode([0x80 + at as u8; 32]), transaction)
        })
        .collect();
    json!({"external_hash": hash, "is_incomplete": false,
        "trace": {"tx_hash": STANDARD.encode([0x80; 32])},
        "trace_info": {"trace_state": "complete", "pending_messages": 0},
        "transactions": transactions})
}

#[tokio::test]
async fn the_contracts_signers_read_each_named_by_its_own_wallet_here() {
    let (service, _server, _, _database) = wallets().await;
    let account = service.multisig_account("vault".into()).await.unwrap();
    let fixture = fixture();
    assert_eq!(account.scheme, MultisigScheme::TonMultisig);
    let [permission] = account.permissions.as_slice() else {
        panic!("{account:?}");
    };
    assert_eq!(permission.threshold, 2);
    // Signer 1's key is held here, but in another wallet version: that
    // wallet is not the signer's account.
    assert_eq!(
        permission
            .signers
            .iter()
            .map(|signer| (signer.signer.clone(), signer.wallet_id.clone()))
            .collect::<Vec<_>>(),
        [
            (
                fixture["signers"][0]["address"]
                    .as_str()
                    .unwrap()
                    .to_string(),
                Some("t0".into())
            ),
            (
                fixture["signers"][1]["address"]
                    .as_str()
                    .unwrap()
                    .to_string(),
                None
            ),
            (
                fixture["signers"][2]["address"]
                    .as_str()
                    .unwrap()
                    .to_string(),
                Some("t2".into())
            ),
        ]
    );
    assert_eq!(account.signer_wallet_ids, ["t0", "t2"]);
    let [warning] = account.warnings.as_slice() else {
        panic!("{account:?}");
    };
    assert!(warning.to_string().starts_with("Proposers"));
}

#[tokio::test]
async fn an_order_is_built_only_within_what_the_multisig_holds_and_awaits_its_proposal() {
    let (service, _server, live, _database) = wallets().await;
    let refusal = service
        .create_multisig("vault".into(), spend(4))
        .await
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("cannot pay this"), "{refusal}");
    // The multisig itself is no recipient, whichever way it is written.
    let (workchain, id) = account(fixture()["multisig"]["raw"].as_str().unwrap());
    for own in [
        format!("{workchain}:{}", hex::encode(id)),
        friendly_address(workchain, &id, false),
        friendly_address(workchain, &id, true),
    ] {
        let itself = MultisigSpend {
            to_address: own,
            ..spend(1)
        };
        let refusal = service
            .create_multisig("vault".into(), itself)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(refusal, "The recipient is this wallet's own address.");
    }
    let brief = MultisigSpend {
        expires_in_secs: Some(60),
        ..spend(1)
    };
    let refusal = service
        .create_multisig("vault".into(), brief)
        .await
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("ten minutes to a year"), "{refusal}");
    assert!(
        service
            .multisig_sessions("vault".into())
            .await
            .unwrap()
            .is_empty()
    );

    let created = service
        .create_multisig("vault".into(), spend(1))
        .await
        .unwrap();
    // No number until proposed; the destination's own bounce flag; a week to
    // gather approvals.
    assert_eq!(created.sequence, None);
    let [output] = created.outputs.as_slice() else {
        panic!("{created:?}");
    };
    assert_eq!(output.address, friendly_address(0, &destination().1, false));
    assert_eq!(output.value, TON.to_string());
    let now = crate::store::now_unix() as u64;
    let expires = created.expires_at.unwrap();
    assert!(
        (now + 7 * 86_400 - 10..=now + 7 * 86_400).contains(&expires),
        "{expires}"
    );
    assert_eq!((created.threshold, created.signed_weight), (2, 0));
    assert!(!created.complete && created.submitted_txid.is_none());
    assert!(live.lock().unwrap().sent.is_empty());
}

#[tokio::test]
async fn an_order_carries_the_comment_the_spend_names() {
    use crate::registry::PaymentMemoKind;
    use crate::send::payment_memo::PaymentMemo;
    let (service, _server, live, _database) = wallets().await;
    let with = |kind, value: &str| MultisigSpend {
        memo: Some(PaymentMemo {
            kind,
            value: value.into(),
        }),
        ..spend(1)
    };
    let created = service
        .create_multisig("vault".into(), with(PaymentMemoKind::Comment, "rent"))
        .await
        .unwrap();
    let [output] = created.outputs.as_slice() else {
        panic!("{created:?}");
    };
    assert_eq!(output.memo.as_deref(), Some("rent"));
    // The same order @ton/core builds for this transfer and comment.
    let shared: Value = serde_json::from_str(&created.data).unwrap();
    let order =
        cell_from_boc(&STANDARD.decode(shared["order"].as_str().unwrap()).unwrap()).unwrap();
    assert_eq!(
        hex::encode(order.hash_depth().0),
        fixture()["order"]["cell"]["hash"].as_str().unwrap()
    );
    for (kind, value) in [
        (PaymentMemoKind::MemoText, "rent"),
        (PaymentMemoKind::Comment, &"x".repeat(124)),
    ] {
        let refusal = service
            .create_multisig("vault".into(), with(kind, value))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            refusal.contains("no such destination tag or memo")
                || refusal.contains("1 to 123 bytes"),
            "{refusal}"
        );
    }
    assert!(live.lock().unwrap().sent.is_empty());
}

#[tokio::test]
async fn a_signer_proposes_and_approves_only_what_the_contract_would_take() {
    let (service, _server, live, _database) = wallets().await;
    let fixture = fixture();
    let multisig = account(fixture["multisig"]["raw"].as_str().unwrap());
    let created = service
        .create_multisig("vault".into(), spend(1))
        .await
        .unwrap();
    let refusal = sign(&service, &created, "outsider").await.unwrap_err();
    assert!(
        refusal.contains("not one of the multisig's signers"),
        "{refusal}"
    );
    assert!(live.lock().unwrap().sent.is_empty());

    // Signer 0 proposes order 5 to the multisig, attaching what deploying
    // and executing it costs.
    let proposed = sign(&service, &created, "t0").await.unwrap();
    assert_eq!(proposed.sequence.as_deref(), Some("5"));
    let order_address = ton::order_address(&multisig, 5).unwrap();
    assert_eq!(
        proposed.transaction_id,
        friendly_address(order_address.0, &order_address.1, true)
    );
    assert_eq!(proposed.signed_weight, 1);
    assert!(!proposed.complete && proposed.submitted_txid.is_none());
    let [proposal] = live.lock().unwrap().sent.clone().try_into().unwrap();
    let (to, bounce, value, op, _) = carried(&proposal);
    assert_eq!(
        (to, bounce, value, op),
        (multisig, true, 200_000_000, 0xf718_510f)
    );

    // Until the multisig deploys it, there is nothing to approve.
    let refusal = sign(&service, &created, "t2").await.unwrap_err();
    assert!(refusal.contains("not on the network yet"), "{refusal}");
    live.lock().unwrap().order = Some(deployed(&proposed));
    let refusal = sign(&service, &created, "t0").await.unwrap_err();
    assert!(refusal.contains("already approved"), "{refusal}");
    for refusal in [
        service
            .submit_multisig(created.id.clone())
            .await
            .unwrap_err(),
        service
            .finalize_multisig(created.id.clone())
            .await
            .unwrap_err(),
    ] {
        assert!(
            refusal
                .to_string()
                .contains("goes to the network as it signs")
        );
    }
    live.lock().unwrap().order.as_mut().unwrap().sent = true;
    let refusal = sign(&service, &created, "t2").await.unwrap_err();
    assert!(refusal.contains("already executed"), "{refusal}");
    assert_eq!(live.lock().unwrap().sent.len(), 1);

    // Signer 2's approval meets the threshold: @ton/core's message to the
    // order, and the session is done.
    live.lock().unwrap().order.as_mut().unwrap().sent = false;
    let approved = sign(&service, &created, "t2").await.unwrap();
    assert!(approved.complete && approved.submitted_txid.is_some());
    let [_, approval] = live.lock().unwrap().sent.clone().try_into().unwrap();
    let (to, bounce, value, op, hash) = carried(&approval);
    assert_eq!(
        (to, bounce, value, op),
        (order_address, true, 100_000_000, 0xa762_230f)
    );
    assert_eq!(
        hash,
        fixture["wallet_messages"]["approve"]["hash"]
            .as_str()
            .unwrap()
    );
}

/// The multisig forwards an order's transfer at its own expense, at the
/// masterchain's prices where that is the recipient's: the review states
/// that fee, and an order the multisig cannot pay with it, which the
/// contract would execute while sending nothing, is neither built nor given
/// its last approval.
#[tokio::test]
async fn an_order_states_and_must_afford_what_forwarding_it_costs() {
    use crate::registry::PaymentMemoKind;
    use crate::send::payment_memo::PaymentMemo;
    let (service, _server, live, _database) = wallets().await;
    let flat = Chain::Ton.static_fee_units().unwrap();
    let to = |workchain, comment: Option<&str>| MultisigSpend {
        to_address: friendly_address(workchain, &destination().1, false),
        memo: comment.map(|value| PaymentMemo {
            kind: PaymentMemoKind::Comment,
            value: value.into(),
        }),
        ..spend(1)
    };
    // Config param 24: 0.01 TON a message, and for each cell past its root
    // 0.001 TON and 0.00001 TON a bit.
    for (spend, fee) in [
        (to(0, Some("rent")), flat),
        (to(-1, None), flat + 10_000_000),
        (
            to(-1, Some("rent")),
            flat + 10_000_000 + 1_000_000 + 64 * 10_000,
        ),
    ] {
        let create = |balance: u128| {
            live.lock().unwrap().balance = balance as u64;
            service.create_multisig("vault".into(), spend.clone())
        };
        let whole = u128::from(TON) + fee;
        let refusal = create(whole - 1).await.unwrap_err().to_string();
        assert!(refusal.contains("cannot pay this"), "{refusal}");
        assert_eq!(create(whole).await.unwrap().fee, fee.to_string());
    }

    let created = service
        .create_multisig("vault".into(), to(-1, Some("rent")))
        .await
        .unwrap();
    let proposed = sign(&service, &created, "t0").await.unwrap();
    live.lock().unwrap().order = Some(deployed(&proposed));
    live.lock().unwrap().balance -= 1;
    let refusal = sign(&service, &created, "t2").await.unwrap_err();
    assert!(refusal.contains("cannot pay this"), "{refusal}");
    live.lock().unwrap().balance += 1;
    assert!(sign(&service, &created, "t2").await.unwrap().complete);
}

/// The approval that executes an order is in the history before it is sent,
/// and followed through the contracts: the order takes no other from here
/// until the multisig paid the recipient, or the message expired unused or
/// was refused on its way, which leaves the order open to another. What a
/// signer's own message attaches is stated for as long as one is taken.
#[tokio::test]
async fn an_executing_approval_is_followed_through_the_contracts() {
    use crate::service::multisig::record_tests::{poll, record, refused_discard};
    use crate::store::persistence_models::TransactionFailure;
    use crate::store::state::{AppSettingUpdate, StateCommand};
    use crate::store::wallet_domain::TransactionStatus;
    let (service, server, live, _database) = wallets().await;
    service
        .apply_state_command(StateCommand::SetAppSetting {
            update: AppSettingUpdate::AddCustomEndpoint {
                chain_id: Chain::Ton,
                api: crate::api::endpoint::EndpointApi::ToncenterV3,
                endpoint: format!("{}/v3", server.uri()),
                capabilities: vec![EndpointCapability::Verification],
            },
        })
        .await
        .unwrap();
    let created = service
        .create_multisig("vault".into(), spend(1))
        .await
        .unwrap();
    assert_eq!(created.attached.as_deref(), Some("200000000"));
    let proposed = sign(&service, &created, "t0").await.unwrap();
    assert_eq!(proposed.attached.as_deref(), Some("100000000"));
    // A proposal spends nothing from the account.
    let history = service.fetch_all_history_records().await.unwrap();
    assert!(history.is_empty(), "{history:?}");
    live.lock().unwrap().order = Some(deployed(&proposed));

    live.lock().unwrap().refuses = true;
    sign(&service, &created, "t2").await.unwrap_err();
    let sent = record(&service, &created).await;
    assert_eq!(
        (sent.status, sent.failure_reason),
        (
            TransactionStatus::Pending,
            Some(TransactionFailure::SubmissionOutcomeUnknown)
        )
    );
    let shown = service.multisig_session(created.id.clone()).await.unwrap();
    assert_eq!(shown.notice, Some(unresolved()));
    assert!(!shown.takes_signatures && shown.submitted_txid.is_none());
    assert_eq!(shown.attached, None);
    assert!(poll(&service, Chain::Ton).await.is_empty());
    refused_discard(&service, &created).await;

    // As if the signer's wallet had stopped accepting it ten minutes ago,
    // its seqno still the message's.
    let mut stored = service.multisig_load(&created.id).await.unwrap();
    let SessionBody::Ton(session) = &mut stored.body else {
        panic!("not a TON session");
    };
    session.execution.as_mut().unwrap().valid_until = crate::store::now_unix() as u32 - 600;
    service.multisig_save(&stored).await.unwrap();
    assert_eq!(
        poll(&service, Chain::Ton).await,
        [TransactionStatus::Failed]
    );
    assert_eq!(
        record(&service, &created).await.failure_reason,
        Some(TransactionFailure::Expired)
    );
    let reopened = service.multisig_session(created.id.clone()).await.unwrap();
    assert_eq!(reopened.notice, Some(failed()));
    assert!(reopened.takes_signatures && reopened.submitted_txid.is_none());
    assert_eq!(reopened.signed_weight, 1);

    // Another approval the order refuses reaches no further than it; the
    // next has the multisig pay.
    live.lock().unwrap().refuses = false;
    let fixture = fixture();
    let multisig = account(fixture["multisig"]["raw"].as_str().unwrap());
    let way = [
        account(fixture["signers"][2]["raw"].as_str().unwrap()),
        ton::order_address(&multisig, 5).unwrap(),
        multisig,
        destination(),
    ];
    for (reached, status) in [
        (2, TransactionStatus::Failed),
        (4, TransactionStatus::Confirmed),
    ] {
        let approved = sign(&service, &created, "t2").await.unwrap();
        let message = approved.submitted_txid.unwrap();
        live.lock().unwrap().traces = vec![trace_through(&message, &way[..reached], TON)];
        assert_eq!(poll(&service, Chain::Ton).await, [status]);
    }
    let paid = service.multisig_session(created.id.clone()).await.unwrap();
    assert!(paid.submitted_txid.is_some() && !paid.takes_signatures);
    assert_eq!((paid.notice, paid.attached), (None, None));
    assert_eq!(service.fetch_all_history_records().await.unwrap().len(), 1);
}
