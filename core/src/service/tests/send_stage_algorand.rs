//! An Algorand payment built, signed and broadcast against a mock node.
use super::*;
use crate::service::send_stage_support::{Secret, Wallet, refusal};
use serde_json::{Value, json};
use sha2::Digest as _;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

fn vectors() -> Value {
    serde_json::from_str(include_str!(
        "../../../tests/fixtures/algorand-vectors.json"
    ))
    .unwrap()
}

/// A 25-word mnemonic's account and another's, from algosdk.
fn mnemonic(index: usize) -> (String, String) {
    let row = &vectors()["mnemonics"][index];
    (
        row["mnemonic"].as_str().unwrap().into(),
        row["address"].as_str().unwrap().into(),
    )
}

const BIP39: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

/// What the mock node holds, which a test moves between stages.
struct Ledger {
    genesis_id: &'static str,
    round: AtomicU64,
    /// The fee per byte and the minimum fee the node asks.
    fee_per_byte: AtomicU64,
    min_fee: AtomicU64,
    sender: Mutex<String>,
    sender_amount: AtomicU64,
    recipient_amount: AtomicU64,
    rekeyed: AtomicBool,
    /// The signed transaction last submitted.
    submitted: Mutex<Option<Vec<u8>>>,
    /// A transaction the node remembers committed, and one only the
    /// indexer does.
    committed: Mutex<Option<String>>,
    indexed: Mutex<Option<String>>,
    /// How far the node's last round's timestamp is from the device's
    /// clock, in seconds.
    round_time_offset: AtomicI64,
    /// The last round the indexer has read.
    indexer_round: AtomicU64,
}

impl Ledger {
    fn new(sender: &str) -> Arc<Self> {
        Arc::new(Self {
            genesis_id: "mainnet-v1.0",
            round: AtomicU64::new(67_257_603),
            fee_per_byte: AtomicU64::new(0),
            min_fee: AtomicU64::new(1_000),
            sender: Mutex::new(sender.into()),
            sender_amount: AtomicU64::new(5_000_000),
            recipient_amount: AtomicU64::new(1_000_000),
            rekeyed: AtomicBool::new(false),
            submitted: Mutex::new(None),
            committed: Mutex::new(None),
            indexed: Mutex::new(None),
            round_time_offset: AtomicI64::new(0),
            indexer_round: AtomicU64::new(67_257_603),
        })
    }
}

fn reply(value: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(value)
}

fn missing() -> ResponseTemplate {
    ResponseTemplate::new(404).set_body_json(json!({"message": "not found"}))
}

/// The txn a signed transaction's msgpack carries after its signature, and
/// the signature, checked against the sender's key.
fn verified_txid(signed: &[u8], sender: &str) -> String {
    assert_eq!(&signed[..7], &[0x82, 0xa3, b's', b'i', b'g', 0xc4, 0x40]);
    assert_eq!(&signed[71..75], &[0xa3, b't', b'x', b'n']);
    let message = [b"TX".as_slice(), &signed[75..]].concat();
    let key = crate::derivation::algorand::decode_address(sender).unwrap();
    ed25519_dalek::VerifyingKey::from_bytes(&key)
        .unwrap()
        .verify_strict(
            &message,
            &ed25519_dalek::Signature::from_bytes(&signed[7..71].try_into().unwrap()),
        )
        .unwrap();
    data_encoding::BASE32_NOPAD.encode(&sha2::Sha512_256::digest(&message))
}

async fn node(ledger: Arc<Ledger>) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(move |request: &Request| {
            let path = request.url.path().to_string();
            let sender = ledger.sender.lock().unwrap().clone();
            let account = |address: &str, amount: u64| {
                let mut value = json!({
                    "address": address, "amount": amount, "min-balance": 100_000,
                    "round": ledger.round.load(Ordering::SeqCst), "status": "Offline",
                });
                if address == sender && ledger.rekeyed.load(Ordering::SeqCst) {
                    value["auth-addr"] = json!(mnemonic(3).1);
                }
                value
            };
            match path.as_str() {
                // The indexer's genesis block, which names its network.
                "/v2/blocks/0" => reply(json!({
                    "genesis-id": "mainnet-v1.0",
                    "genesis-hash": "wGHE2Pwdvd7S12BL5FaOP20EGYesN73ktiC1qzkkit8=",
                })),
                // The header of the node's last round, and of no later one.
                _ if path.starts_with("/v2/blocks/") => {
                    assert_eq!(request.url.query(), Some("header-only=true"));
                    let round: u64 = path.trim_start_matches("/v2/blocks/").parse().unwrap();
                    if round > ledger.round.load(Ordering::SeqCst) {
                        return missing();
                    }
                    reply(json!({"block": {
                        "rnd": round,
                        "ts": crate::wallet_db::now_secs()
                            + ledger.round_time_offset.load(Ordering::SeqCst),
                        "gen": "mainnet-v1.0",
                        "gh": "wGHE2Pwdvd7S12BL5FaOP20EGYesN73ktiC1qzkkit8=",
                    }}))
                }
                "/v2/transactions/params" => reply(json!({
                    "fee": ledger.fee_per_byte.load(Ordering::SeqCst),
                    "min-fee": ledger.min_fee.load(Ordering::SeqCst),
                    "genesis-id": ledger.genesis_id,
                    "genesis-hash": "wGHE2Pwdvd7S12BL5FaOP20EGYesN73ktiC1qzkkit8=",
                    "last-round": ledger.round.load(Ordering::SeqCst),
                })),
                // The indexer's search by id, dated by the last round it has
                // read.
                "/v2/transactions" if request.method.as_str() == "GET" => {
                    let query: std::collections::HashMap<_, _> =
                        request.url.query_pairs().into_owned().collect();
                    let txid = query["txid"].as_str();
                    let found = ledger.indexed.lock().unwrap().as_deref() == Some(txid);
                    let transactions: Vec<_> = found
                        .then(|| {
                            json!({
                                "id": txid, "confirmed-round": 67_257_650,
                                "genesis-id": "mainnet-v1.0",
                                "genesis-hash": "wGHE2Pwdvd7S12BL5FaOP20EGYesN73ktiC1qzkkit8=",
                            })
                        })
                        .into_iter()
                        .collect();
                    reply(json!({
                        "current-round": ledger.indexer_round.load(Ordering::SeqCst),
                        "transactions": transactions,
                    }))
                }
                "/v2/transactions" => {
                    assert_eq!(request.method.as_str(), "POST");
                    let txid = verified_txid(&request.body, &sender);
                    *ledger.submitted.lock().unwrap() = Some(request.body.clone());
                    reply(json!({"txId": txid}))
                }
                _ if path == format!("/v2/accounts/{sender}") => {
                    assert_eq!(request.url.query(), Some("exclude=all"));
                    reply(account(
                        &sender,
                        ledger.sender_amount.load(Ordering::SeqCst),
                    ))
                }
                _ if path.starts_with("/v2/accounts/") => {
                    let address = path.trim_start_matches("/v2/accounts/");
                    reply(account(
                        address,
                        ledger.recipient_amount.load(Ordering::SeqCst),
                    ))
                }
                _ if path.starts_with("/v2/transactions/pending/") => {
                    let txid = path.trim_start_matches("/v2/transactions/pending/");
                    if ledger.committed.lock().unwrap().as_deref() == Some(txid) {
                        reply(json!({"confirmed-round": 67_257_700, "pool-error": "", "txn": {}}))
                    } else {
                        missing()
                    }
                }
                other => panic!("unexpected request {other}"),
            }
        })
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn a_payment_is_priced_signed_and_accepted() {
    let (phrase, address) = mnemonic(2);
    let (_, recipient) = mnemonic(3);
    let ledger = Ledger::new(&address);
    let server = node(ledger.clone()).await;
    let wallet = Wallet::import(Chain::Algorand, &server.uri(), Secret::Phrase(&phrase)).await;
    assert_eq!(wallet.address, address);
    // A 25-word mnemonic is one key and stores no path.
    let stored = wallet.service.stored_wallet(&wallet.id).await.unwrap();
    assert_eq!(stored.derivation_path, None);

    let built = wallet
        .build(wallet.request(&recipient, "1.5"))
        .await
        .unwrap();
    let artifact = wallet
        .service
        .load_send_artifact(built.id.clone())
        .await
        .unwrap();
    let PreparedPayload::Algorand(prepared) = &artifact.prepared else {
        panic!("not an Algorand payment");
    };
    assert_eq!(prepared.amount, 1_500_000);
    assert_eq!(prepared.fee, 1_000);
    assert_eq!(prepared.first_valid, 67_257_603);
    assert_eq!(prepared.last_valid, 67_257_603 + 1_000);
    assert_eq!(prepared.receiver, recipient);
    assert_eq!(artifact.request.fee_amount.as_deref(), Some("0.001"));
    assert_eq!(
        built.signing_payload_hex,
        hex::encode(prepared.bytes_to_sign().unwrap())
    );

    let signed = wallet.sign(&built).await.unwrap();
    let txid = signed.transaction_hash.clone().unwrap();
    assert_eq!(txid, prepared.txid().unwrap());
    let broadcast = wallet.broadcast(&signed).await.unwrap();
    assert_eq!(broadcast.transaction_hash.as_deref(), Some(txid.as_str()));
    assert!(
        broadcast
            .attempts
            .iter()
            .any(|attempt| attempt.outcome == SubmissionOutcome::Accepted)
    );
    assert!(ledger.submitted.lock().unwrap().is_some());

    // Committed in the node's memory; then only in the indexer's.
    let status = |txid: String| {
        let service = wallet.service.clone();
        async move {
            service
                .algorand_transaction_status(Chain::Algorand, &txid)
                .await
                .unwrap()
        }
    };
    *ledger.committed.lock().unwrap() = Some(txid.clone());
    assert_eq!(
        status(txid.clone()).await,
        TransactionStatus::Confirmed {
            succeeded: true,
            block: Some(67_257_700)
        }
    );
    *ledger.committed.lock().unwrap() = None;
    wallet.add_endpoint("algod", &server.uri()).await;
    wallet.add_endpoint("algorand-indexer", &server.uri()).await;
    assert_eq!(status(txid.clone()).await, TransactionStatus::Pending);
    *ledger.indexed.lock().unwrap() = Some(txid.clone());
    assert_eq!(
        status(txid).await,
        TransactionStatus::Confirmed {
            succeeded: true,
            block: Some(67_257_650)
        }
    );
}

#[tokio::test]
async fn a_bip39_wallet_signs_with_its_arc52_key() {
    let account = &vectors()["bip39_accounts"][0];
    let address = account["address"].as_str().unwrap();
    let ledger = Ledger::new(address);
    let server = node(ledger.clone()).await;
    let wallet = Wallet::import(Chain::Algorand, &server.uri(), Secret::Phrase(BIP39)).await;
    assert_eq!(wallet.address, address);
    let stored = wallet.service.stored_wallet(&wallet.id).await.unwrap();
    assert_eq!(stored.derivation_path.as_deref(), Some("m/44'/283'/0'/0/0"));
    let built = wallet
        .build(wallet.request(&mnemonic(3).1, "0.25"))
        .await
        .unwrap();
    let signed = wallet.sign(&built).await.unwrap();
    wallet.broadcast(&signed).await.unwrap();
    // The node checked the signature against the account's public key.
    assert!(ledger.submitted.lock().unwrap().is_some());
}

/// `request` with `note` in it.
fn noted(
    request: crate::send::SendExecutionRequest,
    note: &str,
) -> crate::send::SendExecutionRequest {
    crate::send::SendExecutionRequest {
        memo: Some(crate::send::payment_memo::PaymentMemo {
            kind: crate::registry::PaymentMemoKind::MemoText,
            value: note.into(),
        }),
        ..request
    }
}

/// The note a payment is given is reviewed, signed and paid for by the byte
/// where the network prices bytes, as its quote says.
#[tokio::test]
async fn a_payment_carries_its_note() {
    let (phrase, address) = mnemonic(2);
    let (_, recipient) = mnemonic(3);
    let ledger = Ledger::new(&address);
    ledger.fee_per_byte.store(25, Ordering::SeqCst);
    let server = node(ledger.clone()).await;
    let wallet = Wallet::import(Chain::Algorand, &server.uri(), Secret::Phrase(&phrase)).await;
    let note = "deposit 104729";
    let request = noted(wallet.request(&recipient, "1"), note);
    let built = wallet.build(request).await.unwrap();
    assert_eq!(
        built.memo.as_ref().map(|memo| memo.value.as_str()),
        Some(note)
    );
    let signed = wallet.sign(&built).await.unwrap();
    wallet.broadcast(&signed).await.unwrap();
    let submitted = ledger.submitted.lock().unwrap().clone().unwrap();
    let field = [b"\xa4note\xc4\x0e".as_slice(), note.as_bytes()].concat();
    assert!(submitted.windows(field.len()).any(|bytes| bytes == field));

    // A payment of 1 ALGO takes 4 bytes fewer than the most one can pay,
    // which is what a quote prices.
    let fee = |bytes: &str| crate::send::payload::fee_units(bytes, 6).unwrap();
    let quote = |note: &'static str| {
        let service = wallet.service.clone();
        let address = address.clone();
        async move {
            let quote = service
                .preview_algorand_send(Chain::Algorand, &address, Some(note))
                .await
                .unwrap();
            fee(&quote.estimated_network_fee)
        }
    };
    let priced = quote(note).await;
    // The note's key and value: `a4 note c4 0e` and its bytes.
    assert_eq!(priced - quote("").await, 25 * (5 + 2 + 14));
    let paid = built.review.network_fee.unwrap();
    assert_eq!(fee(&paid.amount), priced - 25 * 4);
}

#[tokio::test]
async fn what_the_network_would_refuse_is_refused_before_signing() {
    let (phrase, address) = mnemonic(2);
    let (_, recipient) = mnemonic(3);
    let ledger = Ledger::new(&address);
    let server = node(ledger.clone()).await;
    let wallet = Wallet::import(Chain::Algorand, &server.uri(), Secret::Phrase(&phrase)).await;

    // An asset, a note past its limit, more than the account holds above its
    // minimum.
    let token = wallet.token_request(&recipient, "1", "31566704", 6);
    assert!(wallet.build(token).await.is_err());
    let long = noted(wallet.request(&recipient, "1"), &"n".repeat(1_025));
    assert!(refusal(wallet.build(long).await).contains("1 to 1024 bytes"));
    // 5 ALGO held, 0.1 kept: 4.9 less the fee is the most it sends.
    assert!(
        refusal(wallet.build(wallet.request(&recipient, "4.9")).await).contains("Insufficient")
    );
    // A Stellar account is no Algorand address.
    let stellar = "GAAZI4TCR3TY5OJHCTJC2A4QSY6CJWJH5IAJTGKIN2ER7LBNVKOCCWN7";
    assert!(wallet.build(wallet.request(stellar, "1")).await.is_err());
    // A new account must receive at least its minimum balance.
    ledger.recipient_amount.store(0, Ordering::SeqCst);
    assert!(refusal(wallet.build(wallet.request(&recipient, "0.05")).await).contains("recipient"));
    assert!(wallet.built_nothing().await);
    assert!(
        wallet
            .build(wallet.request(&recipient, "0.1"))
            .await
            .is_ok()
    );
    ledger.recipient_amount.store(1_000_000, Ordering::SeqCst);

    // The most it can send goes through.
    let built = wallet
        .build(wallet.request(&recipient, "4.899"))
        .await
        .unwrap();
    // Rekeyed between review and signing: its key no longer signs for it.
    ledger.rekeyed.store(true, Ordering::SeqCst);
    assert!(refusal(wallet.sign(&built).await).contains("rekeyed"));
    ledger.rekeyed.store(false, Ordering::SeqCst);
    // The network reaches its last valid round before signing.
    ledger.round.store(67_257_603 + 1_000, Ordering::SeqCst);
    assert!(refusal(wallet.sign(&built).await).contains("expired"));
}

/// A node's fee is paid as signed: one above 1 ALGO is refused, from the
/// fee per byte a congested node asks or from its minimum, both when the
/// payment is built and when it is quoted.
#[tokio::test]
async fn a_fee_above_the_ceiling_is_refused() {
    let (phrase, address) = mnemonic(2);
    let (_, recipient) = mnemonic(3);
    let ledger = Ledger::new(&address);
    let server = node(ledger.clone()).await;
    let wallet = Wallet::import(Chain::Algorand, &server.uri(), Secret::Phrase(&phrase)).await;
    let quote = || {
        wallet
            .service
            .fetch_shared_send_preview(Chain::Algorand, address.clone())
    };

    // At the ceiling, the payment is priced at it.
    ledger.min_fee.store(1_000_000, Ordering::SeqCst);
    assert_eq!(quote().await.unwrap().estimated_network_fee, "1");
    let built = wallet.build(wallet.request(&recipient, "1")).await.unwrap();
    let PreparedPayload::Algorand(prepared) = &wallet
        .service
        .load_send_artifact(built.id.clone())
        .await
        .unwrap()
        .prepared
    else {
        panic!("not an Algorand payment");
    };
    assert_eq!(prepared.fee, 1_000_000);

    // A microAlgo past it, and a fee per byte that prices a payment past
    // it.
    ledger.min_fee.store(1_000_001, Ordering::SeqCst);
    assert!(refusal(quote().await).contains("above the 1000000 Spectra pays at most"));
    ledger.min_fee.store(1_000, Ordering::SeqCst);
    ledger.fee_per_byte.store(10_000, Ordering::SeqCst);
    assert!(refusal(quote().await).contains("above the 1000000 Spectra pays at most"));
    assert!(
        refusal(wallet.build(wallet.request(&recipient, "1")).await)
            .contains("above the 1000000 Spectra pays at most")
    );
}

/// A reviewed fee above the network's is paid, and held to the ceiling the
/// network's is: one above 1 ALGO is refused rather than signed, whoever
/// stated it.
#[tokio::test]
async fn a_reviewed_fee_above_the_ceiling_is_refused() {
    let (phrase, address) = mnemonic(2);
    let (_, recipient) = mnemonic(3);
    let server = node(Ledger::new(&address)).await;
    let wallet = Wallet::import(Chain::Algorand, &server.uri(), Secret::Phrase(&phrase)).await;
    let reviewed = |fee: &str| {
        let mut request = wallet.request(&recipient, "1");
        request.fee_amount = Some(fee.into());
        request
    };

    // A microAlgo past it, over a network that asks 0.001.
    assert!(
        refusal(wallet.build(reviewed("1.000001")).await)
            .contains("above the 1000000 Spectra pays at most")
    );
    assert!(wallet.built_nothing().await);

    // At the ceiling, the payment pays it.
    let built = wallet.build(reviewed("1")).await.unwrap();
    let PreparedPayload::Algorand(prepared) = &wallet
        .service
        .load_send_artifact(built.id.clone())
        .await
        .unwrap()
        .prepared
    else {
        panic!("not an Algorand payment");
    };
    assert_eq!(prepared.fee, 1_000_000);
}

#[tokio::test]
async fn another_network_is_refused_and_a_mnemonic_takes_no_path() {
    let (phrase, address) = mnemonic(2);
    let ledger = Arc::new(Ledger {
        genesis_id: "testnet-v1.0",
        ..Arc::try_unwrap(Ledger::new(&address)).ok().unwrap()
    });
    let server = node(ledger).await;
    let wallet = Wallet::import(Chain::Algorand, &server.uri(), Secret::Phrase(&phrase)).await;
    assert!(
        wallet
            .build(wallet.request(&mnemonic(3).1, "1"))
            .await
            .is_err()
    );
    assert!(wallet.built_nothing().await);
    assert!(
        wallet
            .service
            .fetch_shared_send_preview(Chain::Algorand, address.clone())
            .await
            .is_err()
    );

    // A path given with a 25-word mnemonic is refused, not ignored.
    let commit = crate::derivation::import::WalletImportCommit {
        password: None,
        request: crate::derivation::import::WalletImportRequest {
            wallet_name: "Pathed".into(),
            chain: Chain::Algorand,
            kind: crate::derivation::import::WalletImportKind::Phrase,
        },
        derivation_path: Some("m/44'/283'/0'/0/0".into()),
        derivation_overrides: Default::default(),
        seed_phrase: Some(phrase),
        private_key: None,
        restore_height: None,
        named_account: None,
        ton_wallet_version: None,
        upgrade_wallet_id: None,
        created: false,
    };
    assert!(refusal(wallet.service.import_wallets(commit).await).contains("derivation path"));
}

#[tokio::test]
async fn a_preview_keeps_the_minimum_balance() {
    let (phrase, address) = mnemonic(2);
    let ledger = Ledger::new(&address);
    let server = node(ledger).await;
    let wallet = Wallet::import(Chain::Algorand, &server.uri(), Secret::Phrase(&phrase)).await;
    let preview = wallet
        .service
        .fetch_shared_send_preview(Chain::Algorand, address)
        .await
        .unwrap();
    assert_eq!(preview.estimated_network_fee, "0.001");
    assert_eq!(preview.spendable_balance, "4.9");
    assert_eq!(preview.max_sendable, "4.899");
    let reserve = wallet
        .service
        .account_reserve(Chain::Algorand)
        .await
        .unwrap();
    assert_eq!(reserve.amount, "0.1");
    assert_eq!(reserve.symbol, "ALGO");
}

/// The review a signature approves states the fee the payment was priced
/// at, not the quote's. The quote is an earlier answer: where the two
/// differ, a review left at the quote's figure had the person approve one
/// fee and sign another.
#[tokio::test]
async fn the_review_states_the_fee_the_payment_was_priced_at() {
    use crate::send::stages::{FeeBound, NetworkFee, SendArtifactReview};
    let (phrase, address) = mnemonic(2);
    let (_, recipient) = mnemonic(3);
    let server = node(Ledger::new(&address)).await;
    let wallet = Wallet::import(Chain::Algorand, &server.uri(), Secret::Phrase(&phrase)).await;
    let quoted = SendArtifactReview {
        network_fee: Some(NetworkFee {
            amount: "0.0004".into(),
            bound: FeeBound::Estimate,
            value: Some(1.0),
            ceiling: None,
        }),
        total: Some("1.5004".into()),
        ..Default::default()
    };
    let mut request = wallet.request(&recipient, "1.5");
    // Under what the network asks: refused, not raised.
    request.fee_amount = Some("0.000999".into());
    assert!(
        refusal(
            wallet
                .service
                .build_send_with_review(request.clone(), Some(quoted.clone()))
                .await
        )
        .contains("Network fee changed")
    );
    assert!(wallet.built_nothing().await);
    request.fee_amount = None;
    let built = wallet
        .service
        .build_send_with_review(request, Some(quoted))
        .await
        .unwrap();
    let PreparedPayload::Algorand(prepared) = &wallet
        .service
        .load_send_artifact(built.id.clone())
        .await
        .unwrap()
        .prepared
    else {
        panic!("not an Algorand payment");
    };
    assert_eq!(prepared.fee, 1_000);
    assert_eq!(
        built.review.network_fee,
        Some(NetworkFee {
            amount: "0.001".into(),
            bound: FeeBound::Estimate,
            value: None,
            ceiling: None,
        })
    );
    assert_eq!(built.review.total.as_deref(), Some("1.501"));
}

/// A payment's first valid round is the last round a node states, held to
/// the device's clock by the timestamp of that round's block from the same
/// node: a round ahead of the clock has not happened, and a node a minute
/// behind it has stopped following the chain. Of two nodes' rounds the lower
/// is taken, since one can date now a round the network has not reached. At
/// signing, a node short of the first valid round by more than the round it
/// builds next refuses it.
#[tokio::test]
async fn a_round_away_from_the_clock_does_not_date_a_payment() {
    let (phrase, address) = mnemonic(2);
    let (_, recipient) = mnemonic(3);
    let ledger = Ledger::new(&address);
    let server = node(ledger.clone()).await;
    let wallet = Wallet::import(Chain::Algorand, &server.uri(), Secret::Phrase(&phrase)).await;
    let build = || wallet.build(wallet.request(&recipient, "1"));
    for offset in [61, -61] {
        ledger.round_time_offset.store(offset, Ordering::SeqCst);
        assert!(refusal(build().await).contains("61 seconds from Algorand's network time"));
    }
    assert!(wallet.built_nothing().await);
    ledger.round_time_offset.store(60, Ordering::SeqCst);
    build().await.unwrap();
    ledger.round_time_offset.store(-60, Ordering::SeqCst);
    let built = build().await.unwrap();

    // Signed against a node two rounds short of the first valid round, then
    // against one a round short.
    ledger.round_time_offset.store(0, Ordering::SeqCst);
    ledger.round.store(67_257_601, Ordering::SeqCst);
    assert!(refusal(wallet.sign(&built).await).contains("has not reached"));
    ledger.round.store(67_257_602, Ordering::SeqCst);
    wallet.sign(&built).await.unwrap();

    let other = Ledger::new(&address);
    let other_server = node(other.clone()).await;
    wallet.add_endpoint("algod", &other_server.uri()).await;
    for (one, two) in [(67_257_603, 67_258_103), (67_258_103, 67_257_603)] {
        ledger.round.store(one, Ordering::SeqCst);
        other.round.store(two, Ordering::SeqCst);
        let built = build().await.unwrap();
        let prepared = wallet.service.prepared_json(&built).await;
        assert_eq!(
            prepared["Algorand"]["first_valid"], 67_257_603,
            "{prepared}"
        );
    }
}

/// Store `id`'s artifact as if it had been built `seconds` earlier than it
/// says.
async fn backdate(service: &crate::service::WalletService, id: &str, seconds: f64) {
    let mut stored = service.load_send_artifact(id.into()).await.unwrap();
    stored.view.created_at -= seconds;
    stored.view.review_digest = stored.digest().unwrap();
    stored.view.revision += 1;
    service.save_send_artifact(&stored, &[]).await.unwrap();
}

/// How long after building, in seconds, a payment's 1,000-round window can
/// first have passed: 1,000 rounds of 2.5 seconds after a first valid round
/// dated at most a minute before the device's clock.
const WINDOW_SECS: f64 = 2_500.0 - 60.0;

/// The least time a window takes is counted from the rounds actually
/// signed, a round of 2.5 seconds each, in whole seconds no later than it.
#[test]
fn a_window_lasts_at_least_its_rounds() {
    let (_, sender) = mnemonic(2);
    let payment = |first_valid: u64, last_valid: u64| {
        crate::send::algorand::prepare_payment(
            Chain::Algorand,
            AlgorandPaymentTerms {
                sender: &sender,
                receiver: &sender,
                amount: 1,
                fee: 1_000,
                first_valid,
                last_valid,
                note: "",
            },
        )
        .unwrap()
    };
    let built = 1_000_000.0;
    assert_eq!(earliest_expiry(built, &payment(10, 1_010)), 1_002_440);
    assert_eq!(earliest_expiry(built, &payment(10, 13)), 999_947);
    assert_eq!(earliest_expiry(built, &payment(10, 10)), 999_940);
}

/// An indexer that states a payment's window has passed, and holds no such
/// transaction, does not close it while the device's clock says the window
/// cannot yet have passed; once it can, it does.
#[tokio::test]
async fn servers_cannot_close_a_payment_before_its_window_can_have_passed() {
    use crate::store::persistence_models::TransactionFailure;
    use crate::store::wallet_domain::TransactionStatus as Status;
    let (phrase, address) = mnemonic(2);
    let (_, recipient) = mnemonic(3);
    let ledger = Ledger::new(&address);
    let server = node(ledger.clone()).await;
    let wallet = Wallet::import(Chain::Algorand, &server.uri(), Secret::Phrase(&phrase)).await;
    wallet.add_endpoint("algod", &server.uri()).await;
    wallet.add_endpoint("algorand-indexer", &server.uri()).await;
    let service = &wallet.service;
    let built = wallet.build(wallet.request(&recipient, "1")).await.unwrap();
    let signed = wallet.sign(&built).await.unwrap();
    wallet.broadcast(&signed).await.unwrap();
    let poll = || async {
        for tracker in service.status_trackers.write().await.values_mut() {
            tracker.next_check_at_unix = 0.0;
        }
        service
            .poll_pending_transactions(Chain::Algorand)
            .await
            .unwrap()
    };
    ledger
        .indexer_round
        .store(67_257_603 + 2_000, Ordering::SeqCst);

    // Just built, and built half a minute short of the window: open.
    assert!(poll().await.is_empty());
    backdate(service, &built.id, WINDOW_SECS - 30.0).await;
    assert!(poll().await.is_empty());
    let record = service
        .transaction(built.id.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.status, Status::Pending);

    // Built the whole window ago: closed, as expired.
    backdate(service, &built.id, 30.0).await;
    assert_eq!(poll().await.len(), 1);
    let closed = service.transaction(built.id).await.unwrap().unwrap();
    assert_eq!(closed.status, Status::Failed);
    assert_eq!(closed.failure_reason, Some(TransactionFailure::Expired));
}

/// An accepted payment that was never committed closes as failed for its
/// expiry, once the device's clock allows it and an indexer that has read
/// its last valid round has no such transaction, in one answer. Not before
/// either, and not when that indexer has it.
#[tokio::test]
async fn an_expired_payment_that_never_landed_closes_as_failed() {
    use crate::store::wallet_domain::TransactionStatus as Status;
    let (phrase, address) = mnemonic(2);
    let (_, recipient) = mnemonic(3);
    let ledger = Ledger::new(&address);
    let server = node(ledger.clone()).await;
    let wallet = Wallet::import(Chain::Algorand, &server.uri(), Secret::Phrase(&phrase)).await;
    wallet.add_endpoint("algod", &server.uri()).await;
    wallet.add_endpoint("algorand-indexer", &server.uri()).await;
    let service = &wallet.service;
    let mut ids = Vec::new();
    for amount in ["1", "2"] {
        let built = wallet
            .build(wallet.request(&recipient, amount))
            .await
            .unwrap();
        let signed = wallet.sign(&built).await.unwrap();
        wallet.broadcast(&signed).await.unwrap();
        backdate(service, &built.id, WINDOW_SECS).await;
        ids.push(built.id);
    }
    let record = |id: &str| {
        let id = id.to_string();
        async move { service.transaction(id).await.unwrap().unwrap() }
    };
    let poll = || async {
        for tracker in service.status_trackers.write().await.values_mut() {
            tracker.next_check_at_unix = 0.0;
        }
        service
            .poll_pending_transactions(Chain::Algorand)
            .await
            .unwrap()
    };
    let last_valid = 67_257_603 + 1_000;

    // An indexer a round short of the last valid round: open.
    ledger.indexer_round.store(last_valid - 1, Ordering::SeqCst);
    assert!(poll().await.is_empty());
    assert_eq!(record(&ids[0]).await.status, Status::Pending);

    // At it, with the second payment indexed: the first closes.
    ledger.indexer_round.store(last_valid, Ordering::SeqCst);
    *ledger.indexed.lock().unwrap() = record(&ids[1]).await.transaction_hash;
    assert_eq!(poll().await.len(), 2);
    let closed = record(&ids[0]).await;
    assert_eq!(closed.status, Status::Failed);
    assert_eq!(
        closed.failure_reason,
        Some(crate::store::persistence_models::TransactionFailure::Expired)
    );
    assert_eq!(record(&ids[1]).await.status, Status::Confirmed);
}
