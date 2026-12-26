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
    /// The multisig's data; the fixture's unless a test changes it.
    data: Cell,
    jetton: JettonWallet,
    order: Option<Order>,
    sent: Vec<String>,
    refuses: bool,
    traces: Vec<Value>,
}

/// What the loopback's jetton contracts answer: the wallet the master names
/// for any owner, and the owner, master and balance any jetton wallet names.
struct JettonWallet {
    named: String,
    owner: String,
    master: String,
    balance: u128,
}

/// A jetton the wallet's token list has, by its master.
const MASTER: &str = "0:7777777777777777777777777777777777777777777777777777777777777777";

/// The multisig's wallet of [`MASTER`]'s jetton: the fixture's.
fn jetton_wallet() -> String {
    fixture()["jetton_orders"][0]["jetton_wallet"]
        .as_str()
        .unwrap()
        .into()
}

/// An address as TON Center writes a slice a get-method returns.
fn slice(address: &str) -> Value {
    let (workchain, id) = account(address);
    let mut cell = Cell::default();
    cell.address(workchain, &id).unwrap();
    json!(["cell", {"bytes": STANDARD.encode(cell.to_boc().unwrap())}])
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
        data: boc(&fixture()["multisig"]["data_at_next_order_seqno"]),
        jetton: JettonWallet {
            named: jetton_wallet(),
            owner: fixture()["multisig"]["raw"].as_str().unwrap().into(),
            master: MASTER.into(),
            balance: 1_500_000,
        },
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
                        "code": code,
                        "data": STANDARD.encode(live.data.to_boc().unwrap())})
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
                    let jetton = &live.jetton;
                    let stack = match body["method"].as_str().unwrap() {
                        "seqno" => json!([["num", "0x4"]]),
                        "get_wallet_address" => {
                            assert_eq!(body["address"], MASTER);
                            json!([slice(&jetton.named)])
                        }
                        "get_wallet_data" => json!([
                            ["num", format!("0x{:x}", jetton.balance)],
                            slice(&jetton.owner),
                            slice(&jetton.master),
                            ["cell", {"bytes": "te6ccgEBAQEAAgAAAAA="}]
                        ]),
                        other => panic!("unexpected get-method {other}"),
                    };
                    json!({"exit_code": 0, "stack": stack})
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
        asset: None,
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
            asset: None,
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
        asset: None,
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
        asset: None,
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
        asset: None,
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

/// A signer's wallet that cannot pay for its message sends nothing, so an
/// order that writes many signers is held to what its cells cost: with 200, a
/// dictionary of 200 leaves and the 199 forks over them, a leaf holding a
/// 267-bit address, at 40,000 nanotons a cell and 400 a bit (config param 25),
/// carried twice. One signer's costs next to nothing over a payment.
#[test]
fn a_message_that_writes_many_signers_costs_what_its_cells_do() {
    let over_a_payment = |signers: u8| {
        let order = TonOrder::Parameters(TonParameters {
            threshold: 1,
            signers: (0..signers).map(|index| (0, [index; 32])).collect(),
            proposers: Vec::new(),
        });
        message_fee(Chain::Ton, &order.order().unwrap()).unwrap()
            - Chain::Ton.static_fee_units().unwrap()
    };
    let dictionary = 2 * (399 * 40_000 + 200 * 267 * 400);
    let many = over_a_payment(200);
    assert!(
        (dictionary..dictionary + 5_000_000).contains(&many),
        "{many}"
    );
    let one = over_a_payment(1);
    assert!(one < 1_000_000, "{one}");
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

async fn track(service: &WalletService, contract: &str) {
    service
        .apply_state_command(crate::store::state::StateCommand::AddCustomToken {
            standard: None,
            chain_id: Chain::Ton,
            symbol: "TEST".into(),
            name: "Test".into(),
            contract: contract.into(),
            coingecko_id: String::new(),
            coinpaprika_id: String::new(),
            decimals: Some(6),
        })
        .await
        .unwrap();
}

/// 1.5 of the jetton of [`MASTER`], to the fixture's destination.
fn jetton_spend() -> MultisigSpend {
    MultisigSpend {
        asset: Some(MASTER.into()),
        amount: "1.5".into(),
        ..spend(1)
    }
}

/// The order a session's data hands on.
fn order_of(session: &MultisigSession) -> Cell {
    let shared: Value = serde_json::from_str(&session.data).unwrap();
    cell_from_boc(&STANDARD.decode(shared["order"].as_str().unwrap()).unwrap()).unwrap()
}

/// A jetton order pays from the wallet the jetton's own master names for the
/// multisig, once that wallet names the multisig and the master back and
/// holds the amount, and the multisig the TON it attaches.
#[tokio::test]
async fn a_jetton_order_pays_from_the_multisigs_own_jetton_wallet() {
    let (service, _server, live, _database) = wallets().await;
    let create = || service.create_multisig("vault".into(), jetton_spend());
    let refusal = create().await.unwrap_err().to_string();
    assert!(
        refusal.contains("not a token this wallet tracks"),
        "{refusal}"
    );
    track(&service, MASTER).await;
    let flat = Chain::Ton.static_fee_units().unwrap();
    let attached = u128::from(crate::send::ton::JETTON_ATTACHED_NANOTONS);
    let gaps: [(fn(&mut Toncenter), &str); 4] = [
        (
            |live| live.jetton.owner = format!("0:{}", "55".repeat(32)),
            "owner or master mismatch",
        ),
        (
            |live| live.jetton.master = format!("0:{}", "88".repeat(32)),
            "owner or master mismatch",
        ),
        (
            |live| live.jetton.balance = 1_499_999,
            "Insufficient jetton balance",
        ),
        (|live| live.balance -= 1, "cannot pay this"),
    ];
    for (gap, expected) in gaps {
        {
            let mut live = live.lock().unwrap();
            live.balance = (flat + attached) as u64;
            gap(&mut live);
        }
        let refusal = create().await.unwrap_err().to_string();
        assert!(refusal.contains(expected), "{refusal}");
        let mut live = live.lock().unwrap();
        live.balance = (flat + attached) as u64;
        live.jetton.owner = fixture()["multisig"]["raw"].as_str().unwrap().into();
        live.jetton.master = MASTER.into();
        live.jetton.balance = 1_500_000;
    }
    let created = create().await.unwrap();
    assert_eq!(created.fee, (flat + attached).to_string());
    let [output] = created.outputs.as_slice() else {
        panic!("{created:?}");
    };
    assert_eq!(output.address, friendly_address(0, &destination().1, false));
    assert_eq!(output.value, "1500000");
    assert_eq!(account(output.asset.as_deref().unwrap()), account(MASTER));
    // The same transfer @ton/core builds, but for its comment.
    let commented = MultisigSpend {
        memo: Some(crate::send::payment_memo::PaymentMemo {
            kind: crate::registry::PaymentMemoKind::Comment,
            value: "rent".into(),
        }),
        ..jetton_spend()
    };
    let commented = service
        .create_multisig("vault".into(), commented)
        .await
        .unwrap();
    assert_eq!(commented.outputs[0].memo.as_deref(), Some("rent"));
    assert_eq!(
        hex::encode(order_of(&commented).hash_depth().0),
        fixture()["jetton_orders"][0]["cell"]["hash"]
            .as_str()
            .unwrap()
    );
}

/// A jetton order another signer wrote names a jetton wallet and no jetton:
/// it is shown as paying the one the wallet's own word and its master's both
/// name, tracked here, and refused otherwise, and read again before a
/// signature.
#[tokio::test]
async fn an_imported_jetton_order_is_proven_before_it_is_shown() {
    let (service, _server, live, _database) = wallets().await;
    track(&service, MASTER).await;
    let created = service
        .create_multisig("vault".into(), jetton_spend())
        .await
        .unwrap();
    service.discard_multisig(created.id.clone()).await.unwrap();
    let import = || service.import_multisig("vault".into(), created.data.clone());
    let gaps: [(fn(&mut Toncenter), &str); 3] = [
        // Another account's jetton wallet, and one its master does not name.
        (
            |live| live.jetton.owner = format!("0:{}", "55".repeat(32)),
            "owner or master mismatch",
        ),
        (
            |live| live.jetton.named = format!("0:{}", "99".repeat(32)),
            "is not the multisig's",
        ),
        (
            |live| live.jetton.master = format!("0:{}", "88".repeat(32)),
            "not a token this wallet tracks",
        ),
    ];
    let whole = |live: &mut Toncenter| {
        live.jetton = JettonWallet {
            named: jetton_wallet(),
            owner: fixture()["multisig"]["raw"].as_str().unwrap().into(),
            master: MASTER.into(),
            balance: 1_500_000,
        };
    };
    for (gap, expected) in gaps {
        gap(&mut live.lock().unwrap());
        let refusal = import().await.unwrap_err().to_string();
        assert!(refusal.contains(expected), "{refusal}");
        whole(&mut live.lock().unwrap());
    }
    let imported = import().await.unwrap();
    assert_eq!(imported.outputs, created.outputs);
    assert_eq!(imported.review_digest, created.review_digest);
    live.lock().unwrap().jetton.named = format!("0:{}", "99".repeat(32));
    let refusal = sign(&service, &imported, "t0").await.unwrap_err();
    assert!(refusal.contains("is not the multisig's"), "{refusal}");
    whole(&mut live.lock().unwrap());
    let proposed = sign(&service, &imported, "t0").await.unwrap();
    live.lock().unwrap().order = Some(deployed(&proposed));
    // The approval that executes it needs the balance too.
    live.lock().unwrap().jetton.balance = 0;
    let refusal = sign(&service, &imported, "t2").await.unwrap_err();
    assert!(refusal.contains("Insufficient jetton balance"), "{refusal}");
    whole(&mut live.lock().unwrap());
    assert!(sign(&service, &imported, "t2").await.unwrap().complete);

    // One whose excess goes to someone else is not written here.
    let TonOrder::Jetton(transfer) = TonOrder::decode(&order_of(&imported)).unwrap() else {
        panic!("not a jetton order");
    };
    let elsewhere = TonJettonOrder {
        response: destination(),
        ..transfer
    };
    let mut shared: Value = serde_json::from_str(&created.data).unwrap();
    shared["order"] = json!(STANDARD.encode(elsewhere.order().unwrap().to_boc().unwrap()));
    let refusal = service
        .import_multisig("vault".into(), shared.to_string())
        .await
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("to another account"), "{refusal}");
}

/// The multisig's signers and threshold to be.
fn to_have(signers: &[&str], threshold: u64) -> MultisigSignerChange {
    MultisigSignerChange {
        permission: None,
        signers: signers
            .iter()
            .map(|signer| MultisigSignerWeight {
                signer: signer.to_string(),
                weight: 1,
            })
            .collect(),
        threshold,
        high_threshold: None,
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

/// The fixture's signers, raw.
fn signers() -> [String; 3] {
    [0, 1, 2].map(|index| {
        fixture()["signers"][index]["raw"]
            .as_str()
            .unwrap()
            .to_string()
    })
}

/// A change is @ton/core's `update_multisig_params`: the signers that stay
/// in their order, then the new ones, and the proposers as they are, which
/// the review names. It states who signs before and after, and that the
/// orders already proposed are void.
#[tokio::test]
async fn a_change_of_signers_writes_the_multisigs_parameters() {
    let (service, _server, live, _database) = wallets().await;
    let [s0, s1, s2] = signers();
    let new = raw(&destination());
    let created = service
        .create_multisig_signer_change("vault".into(), to_have(&[&new, &s2, &s0], 3))
        .await
        .unwrap();
    assert_eq!(
        hex::encode(order_of(&created).hash_depth().0),
        fixture()["parameter_order"]["cell"]["hash"]
            .as_str()
            .unwrap()
    );
    assert!(created.outputs.is_empty());
    assert_eq!((created.threshold, created.fee.as_str()), (2, "0"));
    let change = created.change.clone().unwrap();
    let [permission] = change.permissions.as_slice() else {
        panic!("{change:?}");
    };
    assert_eq!(
        (
            permission.name.as_str(),
            permission.threshold_before,
            permission.threshold
        ),
        ("multisig", Some(2), Some(3))
    );
    assert_eq!(
        permission
            .signers
            .iter()
            .map(|signer| (
                raw(&account(&signer.signer)),
                signer.weight_before,
                signer.weight
            ))
            .collect::<Vec<_>>(),
        [
            (s0.clone(), 1, 1),
            (s2.clone(), 1, 1),
            (new, 0, 1),
            (s1, 1, 0)
        ]
    );
    let proposer = account(fixture()["proposers"][0]["raw"].as_str().unwrap());
    assert!(warned(
        &created,
        &format!("{} stays a proposer", friendly(&proposer))
    ));
    assert!(warned(&created, "Orders already proposed"));

    // A lower threshold alone voids no order.
    let lowered = service
        .create_multisig_signer_change("vault".into(), to_have(&[&s0, &signers()[1], &s2], 1))
        .await
        .unwrap();
    assert!(!warned(&lowered, "Orders already proposed"));
    assert!(live.lock().unwrap().sent.is_empty());
}

/// Refused before a session is stored: a change of nothing, whatever the
/// order the signers are named in; one of a permission the multisig does not
/// have; the multisig among its own signers; and more signers than it holds.
#[tokio::test]
async fn a_change_that_cannot_be_is_refused() {
    let (service, _server, _, _database) = wallets().await;
    let [s0, s1, s2] = signers();
    let multisig = fixture()["multisig"]["raw"].as_str().unwrap().to_string();
    let many: Vec<String> = (0..256u32)
        .map(|index| format!("0:{:064x}", index + 1))
        .collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    let unknown = MultisigSignerChange {
        permission: Some("owner".into()),
        ..to_have(&[&s0], 1)
    };
    let brief = MultisigSignerChange {
        expires_in_secs: Some(60),
        ..to_have(&[&s0], 1)
    };
    for (asked, expected) in [
        (
            to_have(&[&s2, &s0, &s1], 2),
            "already has these signers and this threshold",
        ),
        (unknown, "no permission named owner"),
        (brief, "ten minutes to a year"),
        (to_have(&[&s0, &multisig], 1), "one of its own signers"),
        (to_have(&many, 1), "at most 255 signers"),
    ] {
        let refusal = service
            .create_multisig_signer_change("vault".into(), asked)
            .await
            .unwrap_err()
            .to_string();
        assert!(refusal.contains(expected), "{refusal}");
    }
    assert!(
        service
            .multisig_sessions("vault".into())
            .await
            .unwrap()
            .is_empty()
    );
}

/// `data` with other signers, threshold and proposers, its next number 5.
fn multisig_data(signers: &[TonAccount], threshold: u8, proposers: &[TonAccount]) -> Cell {
    // The dictionaries an order writes are those the contract stores.
    let written = |accounts: &[TonAccount]| {
        let parameters = TonParameters {
            threshold: 1,
            signers: accounts.to_vec(),
            proposers: Vec::new(),
        };
        let order = parameters.order().unwrap();
        let action = order.reader().reference().unwrap();
        action.reader().reference().unwrap().clone()
    };
    let mut data = Cell::default();
    for word in [0, 0, 0, 5] {
        data.uint(word, 64).unwrap();
    }
    data.uint(u64::from(threshold), 8).unwrap();
    data.reference(written(signers)).unwrap();
    data.uint(signers.len() as u64, 8).unwrap();
    data.uint(u64::from(!proposers.is_empty()), 1).unwrap();
    if !proposers.is_empty() {
        data.reference(written(proposers)).unwrap();
    }
    data.uint(0, 1).unwrap();
    data
}

/// The contract spends an order it can no longer execute: once the multisig
/// has other signers, or a higher threshold, no approval goes from here; nor
/// does one that would write back proposers the multisig no longer has.
#[tokio::test]
async fn an_order_the_multisig_would_turn_away_takes_no_approval() {
    let (service, _server, live, _database) = wallets().await;
    let held = signers().map(|signer| account(&signer));
    let proposer = account(fixture()["proposers"][0]["raw"].as_str().unwrap());
    let whole = multisig_data(&held, 2, &[proposer]);
    assert_eq!(
        whole.hash_depth().0,
        live.lock().unwrap().data.hash_depth().0
    );
    let [s0, s1, _] = signers();
    let payment = service
        .create_multisig("vault".into(), spend(1))
        .await
        .unwrap();
    let change = service
        .create_multisig_signer_change("vault".into(), to_have(&[&s0, &s1], 2))
        .await
        .unwrap();
    for session in [&payment, &change] {
        let proposed = sign(&service, session, "t0").await.unwrap();
        live.lock().unwrap().order = Some(deployed(&proposed));
        let sent = live.lock().unwrap().sent.len();
        for (data, expected) in [
            (
                multisig_data(&held[..2], 2, &[proposer]),
                "signers changed since",
            ),
            (
                multisig_data(&held, 3, &[proposer]),
                "signers changed since",
            ),
        ] {
            live.lock().unwrap().data = data;
            let refusal = sign(&service, session, "t2").await.unwrap_err();
            assert!(refusal.contains(expected), "{refusal}");
        }
        live.lock().unwrap().data = multisig_data(&held, 2, &[]);
        let approval = sign(&service, session, "t2").await;
        if session.id == change.id {
            let refusal = approval.unwrap_err();
            assert!(refusal.contains("proposers changed since"), "{refusal}");
            assert_eq!(live.lock().unwrap().sent.len(), sent);
        } else {
            assert!(approval.unwrap().complete);
        }
        let mut live = live.lock().unwrap();
        live.data = whole.clone();
        live.order = None;
    }
}

/// A change another signer wrote is read against the multisig's signers now:
/// one that keeps them in another order, or drops a proposer, is not taken.
#[tokio::test]
async fn an_imported_change_is_held_to_the_multisig_as_it_is_now() {
    let (service, _server, live, _database) = wallets().await;
    let [s0, _, s2] = signers();
    let created = service
        .create_multisig_signer_change("vault".into(), to_have(&[&s0, &s2], 2))
        .await
        .unwrap();
    service.discard_multisig(created.id.clone()).await.unwrap();
    let imported = service
        .import_multisig("vault".into(), created.data.clone())
        .await
        .unwrap();
    assert_eq!(imported.change, created.change);
    assert_eq!(imported.review_digest, created.review_digest);
    service.discard_multisig(imported.id).await.unwrap();

    let TonOrder::Parameters(parameters) = TonOrder::decode(&order_of(&created)).unwrap() else {
        panic!("not a change of parameters");
    };
    let mut reversed = parameters.clone();
    reversed.signers.reverse();
    let dropped = TonParameters {
        proposers: Vec::new(),
        ..parameters.clone()
    };
    let locked = TonParameters {
        threshold: 3,
        ..parameters.clone()
    };
    let same = TonParameters {
        signers: signers().iter().map(|signer| account(signer)).collect(),
        ..parameters
    };
    for (written, expected) in [
        (reversed, "not as Spectra writes one"),
        (dropped, "proposers changed since"),
        (locked, "no one could sign"),
        (same, "already has these signers"),
    ] {
        let mut shared: Value = serde_json::from_str(&created.data).unwrap();
        shared["order"] = json!(STANDARD.encode(written.order().unwrap().to_boc().unwrap()));
        let refusal = service
            .import_multisig("vault".into(), shared.to_string())
            .await
            .unwrap_err()
            .to_string();
        assert!(refusal.contains(expected), "{refusal}");
    }
    assert!(live.lock().unwrap().sent.is_empty());
}

/// The indexer's trace of `accounts`' way to a jetton's delivery: the last
/// two are the multisig's jetton wallet and the recipient's.
fn jetton_trace(hash: &str, accounts: &[TonAccount], amount: u128) -> Value {
    let mut trace = trace_through(hash, accounts, 100_000_000);
    let transactions = trace["transactions"].as_object_mut().unwrap();
    let last = accounts.len() - 1;
    for (at, opcode) in [(last - 2, "0x0f8a7ea5"), (last - 1, "0x178d4519")] {
        let sender = &mut transactions[&STANDARD.encode([0x80 + at as u8; 32])];
        sender["out_msgs"][0]["opcode"] = json!(opcode);
    }
    let mut hashes = Vec::new();
    for (hash, transaction) in transactions.iter_mut() {
        transaction["hash"] = json!(hash);
        hashes.push(hash.clone());
    }
    trace["actions"] = json!([{"type": "jetton_transfer", "success": true,
        "transactions": hashes,
        "details": {"asset": MASTER, "sender": raw(&accounts[last - 2]),
            "receiver": raw(&destination()), "sender_jetton_wallet": raw(&accounts[last - 1]),
            "receiver_jetton_wallet": raw(&accounts[last]),
            "amount": amount.to_string(), "query_id": "0"}}]);
    trace
}

/// A jetton order settles on the multisig's jetton transfer, and a change on
/// the multisig's own run: neither sends its recipient any TON.
#[tokio::test]
async fn jetton_orders_and_changes_settle_on_what_they_do() {
    use crate::service::multisig::record_tests::{poll, record};
    use crate::store::state::{AppSettingUpdate, StateCommand};
    use crate::store::wallet_domain::{TransactionKind, TransactionStatus};
    let (service, server, live, _database) = wallets().await;
    track(&service, MASTER).await;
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
    let [s0, _, s2] = signers();
    let multisig = account(fixture()["multisig"]["raw"].as_str().unwrap());
    let way = [
        account(&s2),
        ton::order_address(&multisig, 5).unwrap(),
        multisig,
        account(&jetton_wallet()),
        (0, [0x44; 32]),
    ];
    let jetton = service
        .create_multisig("vault".into(), jetton_spend())
        .await
        .unwrap();
    let change = service
        .create_multisig_signer_change("vault".into(), to_have(&[&s0, &s2], 2))
        .await
        .unwrap();
    for session in [&jetton, &change] {
        let proposed = sign(&service, session, "t0").await.unwrap();
        live.lock().unwrap().order = Some(deployed(&proposed));
        for status in [TransactionStatus::Failed, TransactionStatus::Confirmed] {
            let approved = sign(&service, session, "t2").await.unwrap();
            let message = approved.submitted_txid.unwrap();
            let trace = match (status, session.id == jetton.id) {
                // The order turned the approval away.
                (TransactionStatus::Failed, _) => trace_through(&message, &way[..2], TON),
                (_, true) => jetton_trace(&message, &way, 1_500_000),
                (_, false) => trace_through(&message, &way[..3], TON),
            };
            live.lock().unwrap().traces = vec![trace];
            assert_eq!(poll(&service, Chain::Ton).await, [status]);
        }
        live.lock().unwrap().order = None;
    }
    assert_eq!(
        record(&service, &change).await.kind,
        TransactionKind::ChangeSigners
    );
}
