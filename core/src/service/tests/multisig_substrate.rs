//! A pallet-multisig account on Asset Hub, against a node whose
//! `System.Account` and `Multisig.Multisigs` storage, fee quote and
//! finalized block the test sets: each transfer and approval the runtime
//! would refuse is refused before anything is submitted, a review states
//! what the next approval costs, and a transfer is sent only once its
//! block's events (polkadot.js's, `substrate-multisig.json`) show it
//! succeeded. What came of an approval in flight is read by a refresh,
//! with no signer named.

use super::*;
use crate::derivation::substrate_multisig::SubstrateMultisig;
use crate::secrets::backends::InMemorySecretStore;
use crate::secrets::wallet::store_seed_phrase;
use crate::service::multisig::record_tests::{poll, record, refused_discard};
use crate::store::persistence_models::TransactionFailure;
use crate::store::wallet_domain::TransactionStatus;
use parity_scale_codec::{Compact, Decode, Encode};
use serde_json::Value;
use std::sync::Mutex;
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

const CHAIN: Chain = Chain::Polkadot;
const DOT: u128 = 10_000_000_000;
const PHRASES: [(&str, &str); 4] = [
    (
        "s0",
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
    ),
    (
        "s1",
        "legal winner thank year wave sausage worth useful legal winner thank yellow",
    ),
    (
        "s2",
        "letter advice cage absurd amount doctor acoustic avoid letter advice cage above",
    ),
    (
        "outsider",
        "zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo wrong",
    ),
];
/// `twox128("System") ++ twox128("Account")`.
const SYSTEM_ACCOUNT: &str = "26aa394eea5630e07c48ae0c9558cef7b99d880ec681799c0cf30e8886371da9";
/// `twox128("System") ++ twox128("Events")`.
const SYSTEM_EVENTS: &str = "26aa394eea5630e07c48ae0c9558cef780d41e5e16056765bc8461851072c9d7";
/// `twox128("Assets")`.
const ASSETS: &str = "682a59d51ab9e48a8c8cc418ff9708d2";
/// The transfer the polkadot.js vectors' events execute: 1.23456789 DOT to
/// `0xdd…dd`, approved last by the second signatory, `s1`.
const VECTOR_AMOUNT: &str = "1.23456789";

/// An operation in flight: its timepoint, depositor and approvals.
struct Pending {
    when: (u32, u32),
    depositor: [u8; 32],
    approvals: Vec<[u8; 32]>,
}

/// What the node holds, and the signer and bytes of every extrinsic
/// submitted.
struct Pallet {
    free: HashMap<[u8; 32], u128>,
    /// Each account's nonce, as `System.Account` holds it at any block.
    nonces: HashMap<[u8; 32], u32>,
    pending: Option<Pending>,
    submitted: Vec<[u8; 32]>,
    raw: Vec<String>,
    /// The fee every `payment_queryInfo` quotes.
    fee: u128,
    /// The finalized head's number; its block holds `block`, whose events
    /// are `events`.
    finalized: u64,
    block: Vec<String>,
    events: Option<String>,
    /// The `Assets` pallet's storage, by key.
    assets: HashMap<String, String>,
}

fn block_hash() -> String {
    format!("0x{}", "11".repeat(32))
}

/// Block `number`'s hash, as `chain_getBlockHash` names it.
fn numbered(number: u64) -> String {
    format!("0x{number:064x}")
}

async fn node() -> (MockServer, Arc<Mutex<Pallet>>) {
    let live = Arc::new(Mutex::new(Pallet {
        free: HashMap::new(),
        nonces: HashMap::new(),
        pending: None,
        submitted: Vec::new(),
        raw: Vec::new(),
        fee: 10_000_000,
        finalized: 200,
        block: Vec::new(),
        events: None,
        assets: HashMap::new(),
    }));
    let state = live.clone();
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(move |request: &Request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let mut live = state.lock().unwrap();
            let params = &body["params"];
            let result = match body["method"].as_str().unwrap() {
                "chain_getBlockHash" if params[0] == 0 => {
                    json!(CHAIN.substrate_genesis_hash().unwrap())
                }
                "chain_getBlockHash" if params[0].is_u64() => {
                    json!(numbered(params[0].as_u64().unwrap()))
                }
                "chain_getBlockHash" | "chain_getFinalizedHead" => json!(block_hash()),
                "chain_getHeader" => json!({"number": format!("{:#x}", live.finalized)}),
                "chain_getBlock" => {
                    // Only the finalized head holds `block`.
                    let hash = params[0].as_str().unwrap().trim_start_matches("0x");
                    let number = u64::from_str_radix(hash, 16).unwrap();
                    let held = if number == live.finalized {
                        live.block.clone()
                    } else {
                        Vec::new()
                    };
                    json!({"block": {
                        "header": {"number": format!("{number:#x}"), "parentHash": block_hash()},
                        "extrinsics": held,
                    }})
                }
                "state_getRuntimeVersion" => {
                    crate::api::substrate_json_rpc::tests::runtime_version_result(CHAIN)
                }
                "state_call" if crate::api::substrate_json_rpc::tests::asks_for_metadata(&body) => {
                    crate::api::substrate_json_rpc::tests::metadata_result(CHAIN)
                }
                "system_accountNextIndex" => json!(0),
                "payment_queryInfo" => json!({"partialFee": live.fee.to_string(),
                    "weight": {"refTime": 1_234_567, "proofSize": 8_910}}),
                "state_getStorage" => {
                    let key =
                        hex::decode(params[0].as_str().unwrap().trim_start_matches("0x")).unwrap();
                    if hex::encode(&key) == SYSTEM_EVENTS {
                        json!(live.events)
                    } else if hex::encode(&key).starts_with(ASSETS) {
                        json!(live.assets.get(params[0].as_str().unwrap()))
                    } else if hex::encode(&key).starts_with(SYSTEM_ACCOUNT) {
                        let account: [u8; 32] = key[key.len() - 32..].try_into().unwrap();
                        let free = live.free.get(&account).copied().unwrap_or(0);
                        let nonce = live.nonces.get(&account).copied().unwrap_or(0);
                        let mut record = nonce.to_le_bytes().to_vec();
                        record.extend([0; 12]);
                        record.extend(free.to_le_bytes());
                        record.extend([0; 48]);
                        json!(format!("0x{}", hex::encode(record)))
                    } else {
                        match &live.pending {
                            None => Value::Null,
                            Some(pending) => {
                                let mut record = pending.when.0.encode();
                                record.extend(pending.when.1.encode());
                                record.extend(2_015_200_000u128.to_le_bytes());
                                record.extend(pending.depositor);
                                record.extend(pending.approvals.encode());
                                json!(format!("0x{}", hex::encode(record)))
                            }
                        }
                    }
                }
                "author_submitExtrinsic" => {
                    let raw =
                        hex::decode(params[0].as_str().unwrap().trim_start_matches("0x")).unwrap();
                    let mut input = raw.as_slice();
                    Compact::<u32>::decode(&mut input).unwrap();
                    assert_eq!(input[..2], [0x84, 0x00]);
                    assert_signs_metadata_hash(input, live.finalized);
                    live.submitted.push(input[2..34].try_into().unwrap());
                    live.raw.push(params[0].as_str().unwrap().to_string());
                    let hash = blake2b_simd::Params::new().hash_length(32).hash(&raw);
                    json!(format!("0x{}", hex::encode(hash.as_bytes())))
                }
                other => panic!("unexpected {other}"),
            };
            ResponseTemplate::new(200)
                .set_body_json(json!({"jsonrpc": "2.0", "id": body["id"], "result": result}))
        })
        .mount(&server)
        .await;
    (server, live)
}

/// An approval's signature verifies over its call under the runtime's
/// metadata hash, as @polkadot-api/merkleize-metadata computes it, mortal
/// from the finalized head it was built at: what the runtime checks it
/// against.
fn assert_signs_metadata_hash(body: &[u8], finalized: u64) {
    let mut runtime = crate::api::substrate_json_rpc::tests::runtime_fixture(CHAIN);
    runtime.metadata_hash = crate::api::substrate_json_rpc::tests::independent_metadata_hash(CHAIN);
    let mut prepared = crate::send::substrate::PreparedSubstrateTransaction {
        runtime,
        sender: body[2..34].try_into().unwrap(),
        call_data: Vec::new(),
        nonce: 0,
        amount: 0,
        asset: None,
        fee: 0,
        finalized_number: finalized,
        finalized_hash: [0x11; 32],
        era_period: 512,
    };
    // An extrinsic of no call is the envelope and the extensions alone.
    let mut envelope = prepared.fee_extrinsic().unwrap();
    let length = Compact::<u32>::decode(&mut envelope.as_slice()).unwrap().0 as usize;
    envelope.drain(..envelope.len() - length);
    prepared.call_data = body[envelope.len()..].to_vec();
    let payload = prepared.signing_payload().unwrap();
    let signed = if payload.len() > 256 {
        crate::derivation::primitives::blake2b::<32>(&[&payload]).to_vec()
    } else {
        payload
    };
    schnorrkel::PublicKey::from_bytes(&body[2..34])
        .unwrap()
        .verify_simple(
            b"substrate",
            &signed,
            &schnorrkel::Signature::from_bytes(&body[35..99]).unwrap(),
        )
        .expect("an approval signs its call under the metadata hash");
}

/// The account (2, or `threshold`, of s0, s1 and s2), each signatory's
/// wallet and an outsider's, every one of them holding ten DOT.
struct Account {
    service: Arc<WalletService>,
    policy: SubstrateMultisig,
    keys: HashMap<&'static str, [u8; 32]>,
    live: Arc<Mutex<Pallet>>,
    server: MockServer,
    _database: crate::test_support::TempPath,
}

async fn account() -> Account {
    account_of(2).await
}

async fn account_of(threshold: u16) -> Account {
    let (server, live) = node().await;
    let service = WalletService::serving(vec![ChainEndpoints {
        capabilities: EndpointCapability::ALL.to_vec(),
        chain_id: CHAIN,
        endpoints: vec![server.uri()],
    }])
    .unwrap();
    let db = crate::test_support::temp_path("substrate-multisig.sqlite");
    service.opened(db.to_string_lossy().into()).await.unwrap();
    let secrets = Arc::new(InMemorySecretStore::new());
    service.set_secret_store(secrets.clone());
    let path = crate::derivation::path::default_path_from_catalog(CHAIN).unwrap();
    let mut addresses = HashMap::new();
    for (id, phrase) in PHRASES {
        let address = crate::derivation::dispatch::derive_for_chain(
            CHAIN,
            phrase,
            &path,
            None,
            None,
            None,
            crate::derivation::types::Wants::ADDRESS,
        )
        .unwrap()
        .address
        .unwrap();
        service
            .upsert_wallet(WalletState::single_address(
                id,
                id,
                CHAIN,
                address.clone(),
                Some(path.clone()),
                false,
            ))
            .await
            .unwrap();
        store_seed_phrase(&*secrets, id, phrase, &Default::default(), None).unwrap();
        addresses.insert(id, address);
    }
    let text =
        json!({"threshold": threshold, "signatories": [addresses["s2"], addresses["s0"], addresses["s1"]]})
            .to_string();
    let policy = SubstrateMultisig::parse(CHAIN, &text).unwrap();
    let mut vault =
        WalletState::single_address("vault", "Vault", CHAIN, policy.address(), None, true);
    vault.multisig_policy = Some(text);
    service.upsert_wallet(vault).await.unwrap();
    let keys: HashMap<_, _> = addresses
        .iter()
        .map(|(id, address)| {
            let (_, key) =
                crate::derivation::primitives::decode_ss58(address, CHAIN.ss58_prefix()).unwrap();
            (*id, key)
        })
        .collect();
    {
        let mut live = live.lock().unwrap();
        live.free.insert(policy.account_id(), 10 * DOT);
        for key in keys.values() {
            live.free.insert(*key, 10 * DOT);
        }
    }
    Account {
        service,
        policy,
        keys,
        live,
        server,
        _database: db,
    }
}

impl Account {
    fn spend(&self, amount: &str) -> MultisigSpend {
        MultisigSpend {
            asset: None,
            to_address: self.policy.address_of(&[0xdd; 32]),
            amount: amount.into(),
            fee_rate: None,
            expires_in_secs: None,
            memo: None,
        }
    }

    async fn sign(
        &self,
        session: &MultisigSession,
        signer: &str,
    ) -> Result<MultisigSession, String> {
        self.service
            .sign_multisig(
                session.id.clone(),
                session.review_digest.clone(),
                Some(signer.into()),
                None,
            )
            .await
            .map_err(|error| error.to_string())
    }

    /// The session as stored now.
    async fn session(&self, session: &MultisigSession) -> MultisigSession {
        self.service
            .multisig_session(session.id.clone())
            .await
            .unwrap()
    }

    /// The account's sessions, as listing them refreshes them.
    async fn list(&self) -> Vec<MultisigSession> {
        self.service
            .multisig_sessions("vault".into())
            .await
            .unwrap()
    }

    fn submitted(&self) -> Vec<[u8; 32]> {
        self.live.lock().unwrap().submitted.clone()
    }

    /// A session for the vectors' transfer, approved first by `s0` and on
    /// chain, then by `s1`, whose approval executes it.
    async fn executing(&self) -> MultisigSession {
        let created = self
            .service
            .create_multisig("vault".into(), self.spend(VECTOR_AMOUNT))
            .await
            .unwrap();
        self.sign(&created, "s0").await.unwrap();
        self.live.lock().unwrap().pending = Some(Pending {
            when: (123, 2),
            depositor: self.keys["s0"],
            approvals: vec![self.keys["s0"]],
        });
        let read = self
            .service
            .import_multisig("vault".into(), created.data.clone())
            .await
            .unwrap();
        self.sign(&read, "s1").await.unwrap()
    }

    /// Finalize a block whose extrinsic 1 is the last one submitted, with
    /// the vectors' events `name`.
    fn finalize(&self, name: &str) {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/substrate-multisig.json"
        ))
        .unwrap();
        let events = &fixture["runtimes"]["polkadot-asset-hub"]["events"];
        assert_eq!(events["extrinsic_index"], 1);
        let mut live = self.live.lock().unwrap();
        live.finalized += 1;
        live.block = vec!["0x00".into(), live.raw.last().unwrap().clone()];
        live.events = Some(events["blocks"][name]["hex"].as_str().unwrap().into());
    }
}

/// What the session says of its approvals.
fn noticed(session: &MultisigSession) -> String {
    session
        .notice
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default()
}

/// `DepositBase + DepositFactor × 2` as polkadot.js reads Asset Hub's
/// constants.
fn deposit() -> u128 {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/substrate-multisig.json"
    ))
    .unwrap();
    let multisig = &fixture["runtimes"]["polkadot-asset-hub"]["multisig"];
    let number = |value: &Value| value.as_str().unwrap().parse::<u128>().unwrap();
    number(&multisig["deposit_base"]) + 2 * number(&multisig["deposit_factor"])
}

#[tokio::test]
async fn a_transfer_the_runtime_would_refuse_is_not_built() {
    let account = account().await;
    for (amount, expected) in [
        // All ten DOT would take the account's existential deposit.
        ("10", "keep its existential deposit"),
        // A thousandth of one would leave the recipient below its own.
        ("0.001", "less than the existential deposit"),
    ] {
        let refusal = account
            .service
            .create_multisig("vault".into(), account.spend(amount))
            .await
            .unwrap_err()
            .to_string();
        assert!(refusal.contains(expected), "{refusal}");
    }
    assert!(
        account
            .service
            .multisig_sessions("vault".into())
            .await
            .unwrap()
            .is_empty()
    );
}

/// What the runtime takes when the transfer is built it may refuse by the
/// approval that carries it, which would then pay its fee for nothing: the
/// account's own balance and the recipient's are read again before it.
#[tokio::test]
async fn an_approval_that_would_execute_a_refused_transfer_is_not_signed() {
    let account = account().await;
    let (vault, recipient) = (account.policy.account_id(), [0xdd; 32]);
    let hold = |of: [u8; 32], free: u128| {
        account.live.lock().unwrap().free.insert(of, free);
    };
    hold(recipient, DOT);
    // Below the deposit, which the recipient already holds.
    let created = account
        .service
        .create_multisig("vault".into(), account.spend("0.001"))
        .await
        .unwrap();
    account.sign(&created, "s0").await.unwrap();
    account.live.lock().unwrap().pending = Some(Pending {
        when: (123, 2),
        depositor: account.keys["s0"],
        approvals: vec![account.keys["s0"]],
    });
    let read = account
        .service
        .import_multisig("vault".into(), created.data.clone())
        .await
        .unwrap();
    hold(recipient, 0);
    let refusal = account.sign(&read, "s1").await.unwrap_err();
    assert!(
        refusal.contains("less than the existential deposit"),
        "{refusal}"
    );
    hold(recipient, DOT);
    hold(vault, 0);
    let refusal = account.sign(&read, "s1").await.unwrap_err();
    assert!(
        refusal.contains("keep its existential deposit"),
        "{refusal}"
    );
    assert_eq!(account.submitted(), [account.keys["s0"]]);
    hold(vault, 10 * DOT);
    assert!(account.sign(&read, "s1").await.unwrap().complete);
}

#[tokio::test]
async fn the_same_transfer_is_built_once_while_a_session_holds_it() {
    let account = account().await;
    let created = account
        .service
        .create_multisig("vault".into(), account.spend("1"))
        .await
        .unwrap();
    let refusal = account
        .service
        .create_multisig("vault".into(), account.spend("1"))
        .await
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("already makes this transfer"), "{refusal}");
    assert_eq!(
        account
            .service
            .multisig_sessions("vault".into())
            .await
            .unwrap(),
        std::slice::from_ref(&created)
    );
    // Discarded, it is free to build again.
    account
        .service
        .discard_multisig(created.id.clone())
        .await
        .unwrap();
    let again = account
        .service
        .create_multisig("vault".into(), account.spend("1"))
        .await
        .unwrap();
    assert_eq!(again.transaction_id, created.transaction_id);
}

#[tokio::test]
async fn an_approval_the_pallet_would_refuse_is_never_submitted() {
    let account = account().await;
    let service = &account.service;
    let created = service
        .create_multisig("vault".into(), account.spend("1"))
        .await
        .unwrap();
    let refusal = account.sign(&created, "outsider").await.unwrap_err();
    assert!(
        refusal.contains("not one of the account's signatories"),
        "{refusal}"
    );
    assert!(account.submitted().is_empty());

    // The first approval, by hash, goes out; it is not in a block yet.
    account.sign(&created, "s0").await.unwrap();
    assert_eq!(account.submitted(), [account.keys["s0"]]);
    let approved = service.multisig_session(created.id.clone()).await.unwrap();
    assert_eq!(approved.signed_weight, 1);
    assert!(!approved.complete && approved.submitted_txid.is_none());
    let refusal = account.sign(&approved, "s2").await.unwrap_err();
    assert!(refusal.contains("not in a block yet"), "{refusal}");

    // In a block, it is read back; its signatory cannot approve again.
    account.live.lock().unwrap().pending = Some(Pending {
        when: (200, 1),
        depositor: account.keys["s0"],
        approvals: vec![account.keys["s0"]],
    });
    let read = service
        .import_multisig("vault".into(), created.data.clone())
        .await
        .unwrap();
    assert_eq!(read.id, created.id);
    assert_eq!(read.sequence.as_deref(), Some("200-1"));
    let refusal = account.sign(&read, "s0").await.unwrap_err();
    assert!(refusal.contains("already approved"), "{refusal}");

    // Approvals are the submissions: nothing is left to finalize or submit.
    let refusal = service
        .submit_multisig(created.id.clone())
        .await
        .unwrap_err()
        .to_string();
    assert!(
        refusal.contains("goes to the network as it signs"),
        "{refusal}"
    );
    let refusal = service
        .finalize_multisig(created.id.clone())
        .await
        .unwrap_err()
        .to_string();
    assert!(
        refusal.contains("goes to the network as it signs"),
        "{refusal}"
    );

    // Executed elsewhere, the operation is gone; a late approval is refused.
    account.live.lock().unwrap().pending = None;
    let refusal = account.sign(&read, "s2").await.unwrap_err();
    assert!(refusal.contains("executed or cancelled"), "{refusal}");
    assert_eq!(account.submitted(), [account.keys["s0"]]);
}

/// The review states what the next approval costs its signatory: the first
/// pays its fee and reserves the pallet's deposit, the one that executes
/// pays its fee alone, and nothing is left to pay once it is out.
#[tokio::test]
async fn a_review_states_what_the_next_approval_costs() {
    let account = account().await;
    let created = account
        .service
        .create_multisig("vault".into(), account.spend("1"))
        .await
        .unwrap();
    assert_eq!(created.fee, "10000000");
    assert_eq!(created.deposit, Some(deposit().to_string()));

    // The next approval executes, with no deposit.
    let approved = account.sign(&created, "s0").await.unwrap();
    assert_eq!(
        (approved.fee.as_str(), approved.deposit.as_deref()),
        ("10000000", None)
    );
    account.live.lock().unwrap().pending = Some(Pending {
        when: (200, 1),
        depositor: account.keys["s0"],
        approvals: vec![account.keys["s0"]],
    });
    let read = account
        .service
        .import_multisig("vault".into(), created.data.clone())
        .await
        .unwrap();
    assert_eq!(
        (read.fee.as_str(), read.deposit.as_deref()),
        ("10000000", None)
    );
    let executing = account.sign(&read, "s1").await.unwrap();
    assert!(executing.complete);
    assert_eq!(
        (executing.fee.as_str(), executing.deposit.as_deref()),
        ("0", None)
    );
}

/// An approval whose fee rose since the review is not submitted; the session
/// then states the fee it costs now, under another digest.
#[tokio::test]
async fn an_approval_dearer_than_its_review_is_refused() {
    let account = account().await;
    let created = account
        .service
        .create_multisig("vault".into(), account.spend("1"))
        .await
        .unwrap();
    account.live.lock().unwrap().fee = 10_000_001;
    let refusal = account.sign(&created, "s0").await.unwrap_err();
    assert!(refusal.contains("not the one reviewed"), "{refusal}");
    assert!(account.submitted().is_empty());
    let current = account.session(&created).await;
    assert_eq!(current.fee, "10000001");
    assert_eq!(current.deposit, Some(deposit().to_string()));
    assert_ne!(current.review_digest, created.review_digest);
    account.sign(&current, "s0").await.unwrap();
    assert_eq!(account.submitted(), [account.keys["s0"]]);
}

/// The approval that meets the threshold does not mark the transfer sent:
/// its block's events do, once they show the transfer succeeded, read by
/// listing the sessions, with no signer or password. Until its block is
/// final, the session stays out and signing submits nothing.
#[tokio::test]
async fn a_transfer_is_sent_once_its_block_shows_it_succeeded() {
    let account = account().await;
    let executing = account.executing().await;
    assert!(executing.complete && executing.submitted_txid.is_none());
    assert_eq!(account.submitted().len(), 2);
    // The approval that executes it is in the history, the first is not.
    let history = account.service.fetch_all_history_records().await.unwrap();
    let [sent] = history.as_slice() else {
        panic!("{history:?}");
    };
    let raw = account.live.lock().unwrap().raw[1].clone();
    let hash = blake2b_simd::Params::new()
        .hash_length(32)
        .hash(&hex::decode(raw.trim_start_matches("0x")).unwrap());
    let hash = format!("0x{}", hex::encode(hash.as_bytes()));
    assert_eq!(
        (&sent.id, &sent.amount),
        (&executing.id, &VECTOR_AMOUNT.to_string())
    );
    assert_eq!(sent.transaction_hash.as_ref(), Some(&hash));
    assert!(poll(&account.service, CHAIN).await.is_empty());
    refused_discard(&account.service, &executing).await;

    let refusal = account.sign(&executing, "s2").await.unwrap_err();
    assert!(
        refusal.contains("not in a finalized block yet"),
        "{refusal}"
    );
    assert_eq!(account.submitted().len(), 2);
    // An import while it is out leaves it as it is.
    let still = account
        .service
        .import_multisig("vault".into(), executing.data.clone())
        .await
        .unwrap();
    assert_eq!(still.review_digest, executing.review_digest);
    assert!(still.complete && still.submitted_txid.is_none());

    account.finalize("executed");
    account.live.lock().unwrap().pending = None;
    let [sent] = <[_; 1]>::try_from(account.list().await).unwrap();
    assert_eq!(sent.submitted_txid, Some(hash));
    assert!(sent.complete);
    assert_eq!(
        poll(&account.service, CHAIN).await,
        [TransactionStatus::Confirmed]
    );
    let refusal = account.sign(&still, "s2").await.unwrap_err();
    assert!(refusal.contains("already submitted"), "{refusal}");
    assert_eq!(account.submitted().len(), 2);
}

/// When the pallet executed the transfer and the transfer failed, the
/// session is not sent: the operation ended, and the transfer starts again
/// from a first approval, deposit and all.
#[tokio::test]
async fn a_transfer_that_failed_on_execution_is_not_sent() {
    let account = account().await;
    let executing = account.executing().await;
    account.finalize("refused");
    account.live.lock().unwrap().pending = None;
    let refusal = account.sign(&executing, "s2").await.unwrap_err();
    assert!(refusal.contains("refused the transfer"), "{refusal}");
    let reset = account.session(&executing).await;
    assert!(reset.submitted_txid.is_none() && !reset.complete);
    assert_eq!(reset.signed_weight, 0);
    assert_eq!(reset.deposit, Some(deposit().to_string()));
    assert!(noticed(&reset).contains("refused the transfer"));
    assert_eq!(
        poll(&account.service, CHAIN).await,
        [TransactionStatus::Failed]
    );
    // It can be approved again, from the start.
    let again = account.sign(&reset, "s0").await.unwrap();
    assert_eq!(again.notice, None);
    assert_eq!(account.submitted().len(), 3);
}

/// An executing approval no block took is told so once the last block its
/// era allows is final, not before: nothing was sent, and the session takes
/// the network's state again, ready for that approval anew.
#[tokio::test]
async fn an_executing_approval_that_expired_sends_nothing() {
    let account = account().await;
    let executing = account.executing().await;
    // Built at finalized block 200, it can land up to block 711.
    account.live.lock().unwrap().finalized = 710;
    let refusal = account.sign(&executing, "s2").await.unwrap_err();
    assert!(
        refusal.contains("not in a finalized block yet"),
        "{refusal}"
    );
    // The blocks between are read the same way, a batch a refresh; the
    // stored cursor is moved over them rather than every one being served.
    let mut stored = account.service.multisig_load(&executing.id).await.unwrap();
    let SessionBody::Substrate(session) = &mut stored.body else {
        panic!("a Substrate session");
    };
    let execution = session.execution.as_mut().unwrap();
    assert!((200..710).contains(&execution.through));
    execution.through = 710;
    account.service.multisig_save(&stored).await.unwrap();
    account.live.lock().unwrap().finalized = 711;
    let refusal = account.sign(&executing, "s2").await.unwrap_err();
    assert!(
        refusal.contains("expired before a block took it; nothing was sent"),
        "{refusal}"
    );
    let current = account.session(&executing).await;
    assert!(current.submitted_txid.is_none() && !current.complete);
    assert_eq!(current.signed_weight, 1);
    assert_eq!(account.submitted().len(), 2);
    assert_eq!(
        poll(&account.service, CHAIN).await,
        [TransactionStatus::Failed]
    );
    let closed = record(&account.service, &executing).await;
    assert_eq!(closed.failure_reason, Some(TransactionFailure::Expired));
    // The approval given again is followed under the same record.
    account.sign(&current, "s1").await.unwrap();
    assert_eq!(account.submitted().len(), 3);
    let again = record(&account.service, &executing).await;
    assert_eq!(again.status, TransactionStatus::Pending);
}

/// When the executing approval itself failed, the operation stands as the
/// network holds it, and the session shows that.
#[tokio::test]
async fn an_executing_approval_that_failed_sends_nothing() {
    let account = account().await;
    let executing = account.executing().await;
    account.finalize("failed");
    let refusal = account.sign(&executing, "s2").await.unwrap_err();
    assert!(refusal.contains("did not execute it"), "{refusal}");
    let current = account.session(&executing).await;
    assert!(current.submitted_txid.is_none() && !current.complete);
    assert_eq!(current.signed_weight, 1);
    assert_eq!(
        (current.fee.as_str(), current.deposit.as_deref()),
        ("10000000", None)
    );
}

/// Polling its record finds what came of the executing approval, as listing
/// the sessions does, and the session says so on every later read, until the
/// next approval goes out; while the approval is out, it takes no other.
#[tokio::test]
async fn why_an_approval_sent_nothing_outlives_the_read_that_found_it() {
    let account = account().await;
    let executing = account.executing().await;
    assert!(!executing.takes_signatures);
    assert!(noticed(&executing).contains("not in a finalized block yet"));
    account.finalize("failed");
    assert_eq!(
        poll(&account.service, CHAIN).await,
        [TransactionStatus::Failed]
    );
    for _ in 0..2 {
        let [current] = <[_; 1]>::try_from(account.list().await).unwrap();
        assert!(noticed(&current).contains("did not execute it"));
        assert!(current.takes_signatures && !current.complete);
    }
    let current = account.session(&executing).await;
    assert!(noticed(&current).contains("did not execute it"));
    let again = account.sign(&current, "s1").await.unwrap();
    assert!(!noticed(&again).contains("did not execute it"));
}

/// When the operation ended while the executing approval was out, executed
/// or cancelled by another approval, the session keeps what it knew of it
/// rather than starting the transfer anew: no further approval goes out.
#[tokio::test]
async fn an_operation_that_ended_elsewhere_takes_no_new_approval() {
    let account = account().await;
    let executing = account.executing().await;
    account.finalize("failed");
    account.live.lock().unwrap().pending = None;
    let [ended] = <[_; 1]>::try_from(account.list().await).unwrap();
    assert!(ended.submitted_txid.is_none() && !ended.complete);
    assert_eq!(ended.sequence.as_deref(), Some("123-2"));
    assert_eq!(ended.signed_weight, 1);
    assert!(!ended.takes_signatures);
    assert!(noticed(&ended).contains("executed or cancelled"));
    let refusal = account.sign(&ended, "s2").await.unwrap_err();
    assert!(refusal.contains("executed or cancelled"), "{refusal}");
    assert_eq!(account.submitted().len(), 2);
    assert_eq!(ended.id, executing.id);
}

/// A first approval no block took holds the session only until its last
/// valid block is final with its signatory's nonce unspent: a refresh, with
/// no signer, then drops it, and the transfer takes a first approval anew.
#[tokio::test]
async fn a_first_approval_that_never_landed_gives_way_past_its_last_valid_block() {
    let account = account().await;
    let created = account
        .service
        .create_multisig("vault".into(), account.spend("1"))
        .await
        .unwrap();
    // Built at finalized block 200, it can land up to block 711.
    account.sign(&created, "s0").await.unwrap();
    account.live.lock().unwrap().finalized = 710;
    let [waiting] = <[_; 1]>::try_from(account.list().await).unwrap();
    assert_eq!(waiting.signed_weight, 1);
    let refusal = account.sign(&waiting, "s1").await.unwrap_err();
    assert!(refusal.contains("not in a block yet"), "{refusal}");

    account.live.lock().unwrap().finalized = 711;
    let [current] = <[_; 1]>::try_from(account.list().await).unwrap();
    assert_eq!(current.signed_weight, 0);
    assert_eq!(current.deposit, Some(deposit().to_string()));
    assert!(noticed(&current).contains("never reached a block"));
    account.sign(&current, "s1").await.unwrap();
    assert_eq!(
        account.submitted(),
        [account.keys["s0"], account.keys["s1"]]
    );
}

/// A session whose first approval, by `s0`, is out, its nonce then used and
/// the operation not listed.
async fn first_approval_spent(account: &Account) -> MultisigSession {
    let created = account
        .service
        .create_multisig("vault".into(), account.spend(VECTOR_AMOUNT))
        .await
        .unwrap();
    let approved = account.sign(&created, "s0").await.unwrap();
    let mut live = account.live.lock().unwrap();
    live.nonces.insert(account.keys["s0"], 1);
    approved
}

/// A first approval whose nonce is used while no operation lists it holds
/// the session until the blocks that can hold it are read; once they are,
/// without it, another transaction took its nonce and it gives way.
#[tokio::test]
async fn a_first_approval_whose_nonce_another_took_gives_way_once_its_blocks_are_read() {
    let account = account().await;
    let created = first_approval_spent(&account).await;
    account.live.lock().unwrap().finalized = 711;
    let [current] = <[_; 1]>::try_from(account.list().await).unwrap();
    assert_eq!(current.signed_weight, 1);
    let mut stored = account.service.multisig_load(&created.id).await.unwrap();
    let SessionBody::Substrate(session) = &mut stored.body else {
        panic!("a Substrate session");
    };
    // The blocks up to its last are read a batch a refresh; the stored
    // cursor is moved over them rather than every one being served.
    assert_eq!(session.sent[0].through, 200 + OUTCOME_BLOCKS);
    session.sent[0].through = 710;
    account.service.multisig_save(&stored).await.unwrap();
    let [current] = <[_; 1]>::try_from(account.list().await).unwrap();
    assert_eq!(current.signed_weight, 0);
    assert!(noticed(&current).contains("never reached a block"));
    account.sign(&current, "s1").await.unwrap();
}

/// A first approval the network refused is told from one whose operation
/// ended, by its block's events: the transfer takes a first approval anew,
/// with why.
#[tokio::test]
async fn a_first_approval_that_failed_gives_way_with_its_reason() {
    let account = account().await;
    first_approval_spent(&account).await;
    account.finalize("failed");
    let [current] = <[_; 1]>::try_from(account.list().await).unwrap();
    assert_eq!(current.signed_weight, 0);
    assert_eq!(current.deposit, Some(deposit().to_string()));
    assert!(current.takes_signatures);
    assert!(noticed(&current).contains("refused the approval"));
    account.sign(&current, "s0").await.unwrap();
    assert_eq!(account.submitted().len(), 2);
}

/// A first approval a block recorded, in an operation the network no longer
/// holds, ended with it: the session takes no approval that could make the
/// transfer twice, read again from its data included.
#[tokio::test]
async fn a_first_approval_whose_operation_ended_takes_no_other() {
    let account = account().await;
    first_approval_spent(&account).await;
    account.finalize("approved");
    let [ended] = <[_; 1]>::try_from(account.list().await).unwrap();
    assert_eq!(ended.signed_weight, 1);
    assert!(!ended.takes_signatures);
    assert!(noticed(&ended).contains("executed or cancelled"));
    let read = account
        .service
        .import_multisig("vault".into(), ended.data.clone())
        .await
        .unwrap();
    assert_eq!((read.id.as_str(), read.signed_weight), (&*ended.id, 1));
    assert!(!read.takes_signatures);
    let refusal = account.sign(&read, "s1").await.unwrap_err();
    assert!(refusal.contains("executed or cancelled"), "{refusal}");
    assert_eq!(account.submitted(), [account.keys["s0"]]);
}

/// Building a transfer reads the runtime's metadata once, and so does a
/// refresh that also reads the events of an approval in flight, whose block
/// ran the same runtime.
#[tokio::test]
async fn a_session_reads_its_runtime_once_an_operation() {
    use crate::api::substrate_json_rpc::tests::metadata_reads;
    let account = account().await;
    let before = metadata_reads(&account.server).await;
    account
        .service
        .create_multisig("vault".into(), account.spend("1"))
        .await
        .unwrap();
    assert_eq!(metadata_reads(&account.server).await, before + 1);

    first_approval_spent(&account).await;
    account.finalize("failed");
    let before = metadata_reads(&account.server).await;
    let sessions = account.list().await;
    assert!(
        sessions
            .iter()
            .any(|session| noticed(session).contains("refused the approval"))
    );
    assert_eq!(metadata_reads(&account.server).await, before + 1);
}

/// A refresh records an approval sent from here once the operation lists
/// it, with the operation's timepoint.
#[tokio::test]
async fn a_refresh_records_an_approval_found_on_chain() {
    let account = account().await;
    let created = account
        .service
        .create_multisig("vault".into(), account.spend("1"))
        .await
        .unwrap();
    account.sign(&created, "s0").await.unwrap();
    account.live.lock().unwrap().pending = Some(Pending {
        when: (200, 1),
        depositor: account.keys["s0"],
        approvals: vec![account.keys["s0"]],
    });
    let [recorded] = <[_; 1]>::try_from(account.list().await).unwrap();
    assert_eq!(recorded.sequence.as_deref(), Some("200-1"));
    assert_eq!(recorded.signed_weight, 1);
    // Once recorded, it is not looked for again: an operation gone since
    // is one that ended, not an approval that never landed.
    account.live.lock().unwrap().pending = None;
    let [ended] = <[_; 1]>::try_from(account.list().await).unwrap();
    assert_eq!(ended.sequence.as_deref(), Some("200-1"));
}

/// A session that cannot be reviewed, or whose stored form can no longer be
/// read, is listed with why and nothing it would spend, beside every other;
/// it blocks no new one, is neither signed, submitted nor finalized, and is
/// discarded by its id.
#[tokio::test]
async fn a_session_that_cannot_be_reviewed_is_listed_and_only_discarded() {
    let account = account().await;
    let good = account
        .service
        .create_multisig("vault".into(), account.spend("1"))
        .await
        .unwrap();
    let wallet = account.service.stored_wallet("vault").await.unwrap();
    let mut unreviewable = StoredSession::new(
        &wallet,
        SessionBody::Substrate(SubstrateSession {
            call: "0xzz".into(),
            calls: TransferCalls {
                coin: (10, 3),
                asset: None,
            },
            timepoint: None,
            approvals: Vec::new(),
            cost: ApprovalCost::default(),
            reserved: None,
            sent: Vec::new(),
            execution: None,
            settled: None,
            ended: false,
            notice: None,
        }),
    );
    unreviewable.created_at = 1.0;
    account.service.multisig_save(&unreviewable).await.unwrap();
    let db = account.service.bound_database().await.unwrap();
    crate::wallet_db::multisig_session_save(
        &db,
        "unreadable",
        "vault",
        r#"{"id":"unreadable","wallet_id":"vault","created_at":2.0,"body":{"scheme":"retired"}}"#,
    )
    .unwrap();

    let [broken, unread, listed] = <[_; 3]>::try_from(account.list().await).unwrap();
    assert_eq!(listed, good);
    assert!(good.takes_signatures && good.problem.is_none());
    for (session, id, created_at, problem) in [
        (
            &broken,
            unreviewable.id.as_str(),
            1,
            "Not a Substrate call.",
        ),
        (
            &unread,
            "unreadable",
            2,
            "stored in a form this version cannot read",
        ),
    ] {
        assert_eq!(
            (session.id.as_str(), session.wallet_id.as_str()),
            (id, "vault")
        );
        assert_eq!((session.chain, session.scheme), (CHAIN, good.scheme));
        assert_eq!(session.created_at, Some(created_at));
        assert!(
            session
                .problem
                .as_ref()
                .unwrap()
                .to_string()
                .contains(problem)
        );
        assert!(!session.complete && !session.takes_signatures);
        assert!(session.review_digest.is_empty() && session.data.is_empty());
        assert!(session.outputs.is_empty() && session.signers.is_empty());
        assert_eq!(account.session(session).await, *session);
        let service = &account.service;
        for refusal in [
            account.sign(session, "s0").await.unwrap_err(),
            service
                .submit_multisig(session.id.clone())
                .await
                .unwrap_err()
                .to_string(),
            service
                .finalize_multisig(session.id.clone())
                .await
                .unwrap_err()
                .to_string(),
        ] {
            assert!(refusal.contains(problem), "{refusal}");
        }
    }
    assert!(account.submitted().is_empty());
    let another = account
        .service
        .create_multisig("vault".into(), account.spend("2"))
        .await
        .unwrap();
    for id in [unreviewable.id, "unreadable".into()] {
        account.service.discard_multisig(id.clone()).await.unwrap();
        assert!(account.service.multisig_session(id).await.is_err());
    }
    // Built in the same second, the two list in either order.
    let mut listed = account.list().await;
    listed.sort_by(|a, b| a.id.cmp(&b.id));
    let mut built = vec![good, another];
    built.sort_by(|a, b| a.id.cmp(&b.id));
    assert_eq!(listed, built);
}

/// An approval after the first, short of the threshold, is followed the
/// same way: while in flight it is its signatory's, who cannot approve
/// again, until a refresh finds it cannot land.
#[tokio::test]
async fn a_later_approval_in_flight_is_its_signatorys_until_it_cannot_land() {
    let account = account_of(3).await;
    let created = account
        .service
        .create_multisig("vault".into(), account.spend("1"))
        .await
        .unwrap();
    account.sign(&created, "s0").await.unwrap();
    account.live.lock().unwrap().pending = Some(Pending {
        when: (200, 1),
        depositor: account.keys["s0"],
        approvals: vec![account.keys["s0"]],
    });
    let [recorded] = <[_; 1]>::try_from(account.list().await).unwrap();
    // Built at finalized block 200, it can land up to block 711.
    account.sign(&recorded, "s1").await.unwrap();
    let [waiting] = <[_; 1]>::try_from(account.list().await).unwrap();
    assert_eq!(waiting.signed_weight, 2);
    let refusal = account.sign(&waiting, "s1").await.unwrap_err();
    assert!(refusal.contains("already approved"), "{refusal}");
    assert_eq!(account.submitted().len(), 2);

    account.live.lock().unwrap().finalized = 711;
    let [current] = <[_; 1]>::try_from(account.list().await).unwrap();
    assert_eq!(current.signed_weight, 1);
    account.sign(&current, "s1").await.unwrap();
    assert_eq!(account.submitted().len(), 3);
}

impl Account {
    /// A session for 1 DOT whose first approval, by `s0`, is on chain, and
    /// which reads as the network shows it.
    async fn pending(&self) -> MultisigSession {
        let created = self
            .service
            .create_multisig("vault".into(), self.spend("1"))
            .await
            .unwrap();
        assert_eq!(created.canceller_wallet_id, None);
        self.sign(&created, "s0").await.unwrap();
        self.hold((201, 1), "s0");
        self.service
            .import_multisig("vault".into(), created.data)
            .await
            .unwrap()
    }

    /// The network holds an operation at `when`, first approved by `signer`.
    fn hold(&self, when: (u32, u32), signer: &str) {
        self.live.lock().unwrap().pending = Some(Pending {
            when,
            depositor: self.keys[signer],
            approvals: vec![self.keys[signer]],
        });
    }

    async fn cancel(&self, session: &MultisigSession) -> Result<SendArtifact, String> {
        self.service
            .build_multisig_cancellation(session.id.clone())
            .await
            .map_err(|error| error.to_string())
    }

    async fn sign_send(&self, built: &SendArtifact) -> Result<SendArtifact, String> {
        self.service
            .sign_send(built.id.clone(), built.review_digest.clone(), None, None)
            .await
            .map_err(|error| error.to_string())
    }
}

/// The signatory whose approval came first ends the operation from the
/// session, in a send of its own whose review names it and the deposit that
/// returns. While that is out the session takes no approval and builds no
/// second one; once the network no longer holds the operation it has ended.
#[tokio::test]
async fn the_first_signatory_cancels_a_pending_transfer() {
    let account = account().await;
    let pending = account.pending().await;
    assert_eq!(pending.canceller_wallet_id.as_deref(), Some("s0"));
    let built = account.cancel(&pending).await.unwrap();
    assert_eq!(built.wallet_id, "s0");
    assert_eq!(
        (built.amount.as_str(), &built.recipient),
        ("0.20152", &built.sender)
    );
    assert_eq!(
        built.operation,
        Some(WalletOperation::CancelMultisig {
            session_id: pending.id.clone(),
            account: account.policy.address(),
            transaction: pending.transaction_id.clone(),
            timepoint: "201-1".into(),
            deposit: "0.20152".into(),
        })
    );
    assert_eq!(built.review.network_fee.as_ref().unwrap().amount, "0.001");
    // Built and signed, it is not out: the session still takes approvals.
    let signed = account.sign_send(&built).await.unwrap();
    assert!(account.session(&pending).await.takes_signatures);

    let endpoints = account
        .service
        .send_endpoints(signed.id.clone())
        .await
        .unwrap();
    account
        .service
        .broadcast_send(signed.id.clone(), endpoints)
        .await
        .unwrap();
    assert_eq!(account.submitted(), [account.keys["s0"]; 2]);
    let record = account
        .service
        .history_record(&signed.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        record.kind,
        crate::store::wallet_domain::TransactionKind::CancelSend
    );
    let waiting = account.session(&pending).await;
    assert!(noticed(&waiting).contains("not in a block yet"));
    assert_eq!(
        (
            waiting.takes_signatures,
            waiting.canceller_wallet_id.clone()
        ),
        (false, None)
    );
    for refusal in [
        account.sign(&waiting, "s1").await.unwrap_err(),
        account.cancel(&waiting).await.unwrap_err(),
    ] {
        assert!(refusal.contains("not in a block yet"), "{refusal}");
    }

    account.live.lock().unwrap().pending = None;
    let ended = account.session(&pending).await;
    assert!(noticed(&ended).contains("executed or cancelled"));
    assert!(!ended.takes_signatures && ended.submitted_txid.is_none());
    let refusal = account.cancel(&ended).await.unwrap_err();
    assert!(refusal.contains("executed or cancelled"), "{refusal}");

    // Another signatory starts the same transfer again: the cancellation
    // was of the first operation, and this one takes approvals.
    account.hold((205, 1), "s1");
    let again = account
        .service
        .import_multisig("vault".into(), pending.data.clone())
        .await
        .unwrap();
    assert!(again.takes_signatures);
    assert_eq!(again.canceller_wallet_id.as_deref(), Some("s1"));
}

/// A cancellation the pallet would refuse is not built, and one reviewed is
/// not signed once the operation is another.
#[tokio::test]
async fn a_cancellation_the_pallet_would_refuse_is_not_signed() {
    let account = account().await;
    let created = account
        .service
        .create_multisig("vault".into(), account.spend("1"))
        .await
        .unwrap();
    let refusal = account.cancel(&created).await.unwrap_err();
    assert!(
        refusal.contains("No approval of this transfer"),
        "{refusal}"
    );
    account
        .service
        .discard_multisig(created.id.clone())
        .await
        .unwrap();

    let pending = account.pending().await;
    let built = account.cancel(&pending).await.unwrap();
    // Cancelled elsewhere and begun again, by the same signatory.
    account.hold((204, 3), "s0");
    let refusal = account.sign_send(&built).await.unwrap_err();
    assert!(refusal.contains("approvals changed"), "{refusal}");
    account.hold((204, 3), "s1");
    let refusal = account.sign_send(&built).await.unwrap_err();
    assert!(refusal.contains("whose approval came first"), "{refusal}");
    account.live.lock().unwrap().pending = None;
    let refusal = account.sign_send(&built).await.unwrap_err();
    assert!(refusal.contains("executed or cancelled"), "{refusal}");
    account.hold((201, 1), "s0");
    account.sign_send(&built).await.unwrap();

    // The first signatory's wallet is not on this device.
    let away = account_of(2).await;
    let pending = away.pending().await;
    away.service
        .apply_state_command(crate::store::state::StateCommand::RemoveWallet {
            wallet_id: "s0".into(),
        })
        .await
        .unwrap();
    assert_eq!(away.session(&pending).await.canceller_wallet_id, None);
    let refusal = away.cancel(&pending).await.unwrap_err();
    let first = away.policy.address_of(&away.keys["s0"]);
    assert!(refusal.contains(&format!("Only {first}")), "{refusal}");
}

/// Nothing is cancelled while the approval that executes the transfer is
/// out: which of the two lands first is not known.
#[tokio::test]
async fn an_executing_transfer_is_not_cancelled() {
    let account = account().await;
    let executing = account.executing().await;
    assert_eq!(executing.canceller_wallet_id, None);
    let refusal = account.cancel(&executing).await.unwrap_err();
    assert!(
        refusal.contains("not in a finalized block yet"),
        "{refusal}"
    );
}

/// Asset Hub's USDT, as the polkadot.js vectors of the `Assets` pallet's
/// storage have it: `status` an entry of the asset's own, `decimals` one of
/// its metadata's, `held` what the account has of it.
fn hold_usdt(account: &Account, status: &str, decimals: &str, held: u128) {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/asset-hub-assets.json"
    ))
    .unwrap();
    let state = &fixture["polkadot"]["state"];
    let text = |value: &Value| value.as_str().unwrap().to_string();
    let owner = account.policy.account_id();
    // The vector's key up to the account, whose own hash goes before it.
    let mut key = text(&state["account"]["key"]);
    key.truncate(key.len() - 2 * (16 + 32));
    let hash = blake2b_simd::Params::new().hash_length(16).hash(&owner);
    key.push_str(&hex::encode([hash.as_bytes(), &owner].concat()));
    let holding = text(&state["account"]["hex"]);
    let holding = format!("0x{}{}", hex::encode(held.to_le_bytes()), &holding[34..]);
    account.live.lock().unwrap().assets = [
        (text(&state[status]["key"]), text(&state[status]["hex"])),
        (text(&state[decimals]["key"]), text(&state[decimals]["hex"])),
        (key, holding),
    ]
    .into();
}

/// An asset is paid by `Assets.transfer`, the call polkadot.js writes, and
/// approved as a transfer of DOT is; what the runtime would refuse of it is
/// refused before it is built, and again before the approval that carries
/// it. The review and the history name the token.
#[tokio::test]
async fn a_session_pays_an_asset() {
    let account = account().await;
    let service = &account.service;
    let pay = async |amount: &str| {
        service
            .create_multisig(
                "vault".into(),
                MultisigSpend {
                    asset: Some("1984".into()),
                    ..account.spend(amount)
                },
            )
            .await
            .map_err(|error| error.to_string())
    };
    assert!(
        service
            .multisig_account("vault".into())
            .await
            .unwrap()
            .pays_tokens
    );
    hold_usdt(&account, "asset", "metadata_eight", 5_000_000);
    let decimals = pay("2.5").await.unwrap_err();
    assert!(decimals.contains("decimals do not match"), "{decimals}");
    for (status, held, amount, expected) in [
        ("asset_frozen", 5_000_000, "2.5", "This asset is frozen"),
        ("asset", 2_499_999, "2.5", "Insufficient asset balance"),
        // Its minimum balance is 0.7: what is left below it is lost.
        ("asset", 3_000_000, "2.5", "minimum balance"),
        ("asset", 5_000_000, "0.6", "send at least its minimum"),
        (
            "asset_insufficient",
            5_000_000,
            "2.5",
            "cannot open an account",
        ),
    ] {
        hold_usdt(&account, status, "metadata", held);
        let refusal = pay(amount).await.unwrap_err();
        assert!(refusal.contains(expected), "{status} {amount}: {refusal}");
    }

    hold_usdt(&account, "asset", "metadata", 5_000_000);
    let created = pay("2.5").await.unwrap();
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/substrate-multisig.json"
    ))
    .unwrap();
    let vector = &fixture["runtimes"]["polkadot-asset-hub"]["asset_transfer"];
    assert!(
        created.data.contains(vector["hex"].as_str().unwrap()),
        "{}",
        created.data
    );
    let [output] = created.outputs.as_slice() else {
        panic!("{created:?}");
    };
    assert_eq!(output.asset.as_deref(), Some("1984"));
    assert_eq!(output.symbol.as_deref(), Some("USDT"));
    assert_eq!(output.value, "2500000");
    account.sign(&created, "s0").await.unwrap();
    account.live.lock().unwrap().pending = Some(Pending {
        when: (123, 2),
        depositor: account.keys["s0"],
        approvals: vec![account.keys["s0"]],
    });
    let read = service
        .import_multisig("vault".into(), created.data.clone())
        .await
        .unwrap();
    assert_eq!(read.outputs, created.outputs);
    hold_usdt(&account, "asset_frozen", "metadata", 5_000_000);
    let refusal = account.sign(&read, "s1").await.unwrap_err();
    assert!(refusal.contains("This asset is frozen"), "{refusal}");
    assert_eq!(account.submitted(), [account.keys["s0"]]);
    hold_usdt(&account, "asset", "metadata", 5_000_000);
    let executing = account.sign(&read, "s1").await.unwrap();
    assert!(executing.complete);
    assert_eq!(
        account.submitted(),
        [account.keys["s0"], account.keys["s1"]]
    );
    let sent = record(service, &executing).await;
    assert_eq!(
        (sent.symbol.as_str(), sent.amount.as_str()),
        ("USDT", "2.5")
    );
}

/// Bittensor has no tokens, so a multisig account there pays TAO alone.
#[test]
fn an_account_pays_tokens_where_its_network_has_them() {
    let scheme = MultisigScheme::SubstrateMultisig;
    assert!(scheme.pays_tokens(Chain::Polkadot));
    assert!(!scheme.pays_tokens(Chain::Bittensor));
    assert!(!MultisigScheme::SortedMulti.pays_tokens(Chain::Bitcoin));
}
