//! A Tron account whose permissions need two keys (`tron-multisig.json`,
//! TronWeb's), through the service against a loopback node: its owner
//! permission is 2 of 3, its active one 2 of 2 over keys 1 and 2. The
//! account is read again before each signature and broadcast; what the
//! node says is changed between them.

use super::*;
use crate::derivation::import::{WalletImportCommit, WalletImportKind, WalletImportRequest};
use crate::secrets::backends::InMemorySecretStore;
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

fn fixture() -> serde_json::Value {
    serde_json::from_str(include_str!("../../../tests/fixtures/tron-multisig.json")).unwrap()
}

/// What the node says of the account, its resources, a token transfer's
/// call and a token's decimals, which accounts it does not hold, the
/// multi-signature fee and bandwidth price it states, when its newest
/// solidified block was made, 40 above the one sessions are built on and as
/// empty as those between, what was broadcast to it, and the signatures a
/// broadcast is to carry.
struct Node {
    account: serde_json::Value,
    resources: serde_json::Value,
    call: serde_json::Value,
    decimals: u8,
    absent: Vec<String>,
    multi_sign_fee: u64,
    bandwidth_price: u64,
    solid_ms: u64,
    broadcasts: Vec<serde_json::Value>,
    signatures: usize,
}

type Shared = Arc<std::sync::Mutex<Node>>;

/// Mainnet's prices, but 210 sun an energy unit: 1,000 sun a bandwidth
/// point, 0.1 TRX burned for creating an account's bandwidth, 1 TRX to
/// activate it, 1 TRX for a transaction several keys sign, and 100 TRX to
/// change an account's permissions.
const MULTI_SIGN_FEE: u64 = 1_000_000;
const BANDWIDTH_PRICE: u64 = 1_000;
const ENERGY_PRICE: u64 = 210;
const CREATE_ACCOUNT_FEE: u64 = 100_000;
const ACTIVATION_FEE: u64 = 1_000_000;
const UPDATE_FEE: u64 = 100_000_000;

/// The account's free bandwidth: unspent, it pays for any of these
/// transactions; spent, every point is burned.
fn free_bandwidth(used: u64) -> serde_json::Value {
    json!({"freeNetLimit": 600, "freeNetUsed": used})
}

/// A token transfer's constant call that completes using `energy`.
fn call_using(energy: u64) -> serde_json::Value {
    json!({"constant_result": ["00"], "result": {"result": true},
        "energy_used": energy, "transaction": {"ret": [{}]}})
}

async fn node() -> (MockServer, Shared) {
    let fixture = fixture();
    let node = Arc::new(std::sync::Mutex::new(Node {
        account: fixture["getaccount"].clone(),
        resources: free_bandwidth(0),
        call: call_using(64_285),
        decimals: 6,
        absent: Vec::new(),
        multi_sign_fee: MULTI_SIGN_FEE,
        bandwidth_price: BANDWIDTH_PRICE,
        solid_ms: 0,
        broadcasts: Vec::new(),
        signatures: 2,
    }));
    let server = MockServer::start().await;
    let answering = node.clone();
    Mock::given(any())
        .respond_with(move |request: &Request| {
            let body: serde_json::Value =
                serde_json::from_slice(&request.body).unwrap_or(json!({}));
            let mut node = answering.lock().unwrap();
            let solid = |at: u64| {
                let tip = fixture["block"]["number"].as_u64().unwrap() + 40;
                json!({"blockID": format!("{at:016x}{}", "aa".repeat(24)), "transactions": [],
                    "block_header": {"raw_data": {"number": at,
                        "timestamp": node.solid_ms.saturating_sub((tip - at) * 3_000)}}})
            };
            let answer = match request.url.path() {
                "/walletsolidity/getnowblock" => {
                    solid(fixture["block"]["number"].as_u64().unwrap() + 40)
                }
                "/walletsolidity/getblockbynum" => solid(body["num"].as_u64().unwrap()),
                "/walletsolidity/gettransactioninfobyid" | "/walletsolidity/gettransactionbyid" => {
                    json!({})
                }
                "/wallet/getblockbynum" => {
                    json!({"blockID": Chain::Tron.tron_genesis_block_id().unwrap()})
                }
                "/wallet/getnowblock" => json!({
                    "blockID": fixture["block"]["id"],
                    "block_header": {"raw_data": {"number": fixture["block"]["number"]}},
                }),
                "/wallet/getaccount" if body["address"] == fixture["account"] => {
                    node.account.clone()
                }
                "/wallet/getaccount"
                    if node
                        .absent
                        .iter()
                        .any(|absent| body["address"] == absent.as_str()) =>
                {
                    json!({})
                }
                "/wallet/getaccount" => json!({"address": body["address"], "balance": 10_000_000}),
                "/wallet/getaccountresource" => node.resources.clone(),
                "/wallet/triggerconstantcontract" => match body["function_selector"].as_str() {
                    Some("decimals()") => json!({"result": {"result": true},
                        "constant_result": [format!("{:064x}", node.decimals)]}),
                    Some("symbol()") => json!({"result": {"result": true},
                        "constant_result": [format!("{:0<64}", hex::encode("TKN"))]}),
                    _ => node.call.clone(),
                },
                "/wallet/getnextmaintenancetime" => json!({"num": u64::MAX}),
                "/wallet/getassetissuebyid" => json!({"id": body["value"],
                    "name": hex::encode("Token"), "abbr": hex::encode("TKN"),
                    "precision": node.decimals}),
                "/wallet/getchainparameters" => json!({"chainParameter": [
                    {"key": "getMultiSignFee", "value": node.multi_sign_fee},
                    {"key": "getTransactionFee", "value": node.bandwidth_price},
                    {"key": "getEnergyFee", "value": ENERGY_PRICE},
                    {"key": "getCreateAccountFee", "value": CREATE_ACCOUNT_FEE},
                    {"key": "getCreateNewAccountBandwidthRate", "value": 1},
                    {"key": "getCreateNewAccountFeeInSystemContract", "value": ACTIVATION_FEE},
                    {"key": "getUpdateAccountPermissionFee", "value": UPDATE_FEE},
                ]}),
                "/wallet/broadcasthex" => {
                    let signed = hex::decode(body["transaction"].as_str().unwrap()).unwrap();
                    let (raw, signatures) = crate::send::tron::split_signed(&signed);
                    assert_eq!(signatures.len(), node.signatures, "each signer's signature");
                    let txid = hex::encode(crate::send::tron_multisig::transaction_id(&raw));
                    node.broadcasts.push(body);
                    json!({"result": true, "txid": txid})
                }
                _ => return ResponseTemplate::new(404),
            };
            ResponseTemplate::new(200).set_body_json(answer)
        })
        .mount(&server)
        .await;
    (server, node)
}

/// One data directory holding the account's own key and keys 1 and 2.
struct Wallets {
    service: Arc<WalletService>,
    account: String,
    signers: [String; 2],
    _database: crate::test_support::TempPath,
}

async fn wallets(server: &MockServer) -> Wallets {
    let service = WalletService::serving(vec![ChainEndpoints {
        capabilities: EndpointCapability::ALL.to_vec(),
        chain_id: Chain::Tron,
        endpoints: vec![server.uri()],
    }])
    .unwrap();
    service.set_secret_store(Arc::new(InMemorySecretStore::new()));
    let database = crate::test_support::temp_path("multisig-tron.sqlite");
    service
        .opened(database.to_string_lossy().into_owned())
        .await
        .unwrap();
    let fixture = fixture();
    let key = |index: usize| {
        let service = service.clone();
        let key = fixture["keys"][index]["private_key"]
            .as_str()
            .unwrap()
            .to_string();
        async move {
            service
                .import_wallets(WalletImportCommit {
                    password: None,
                    request: WalletImportRequest {
                        wallet_name: format!("Key{index}"),
                        chain: Chain::Tron,
                        kind: WalletImportKind::PrivateKey,
                    },
                    derivation_path: None,
                    derivation_overrides: Default::default(),
                    seed_phrase: None,
                    private_key: Some(key),
                    restore_height: None,
                    named_account: None,
                    ton_wallet_version: None,
                    upgrade_wallet_id: None,
                    created: false,
                })
                .await
                .unwrap()
                .wallets
                .remove(0)
                .id
        }
    };
    Wallets {
        account: key(0).await,
        signers: [key(1).await, key(2).await],
        service,
        _database: database,
    }
}

impl Wallets {
    async fn create(&self, expires_in_secs: Option<u64>) -> Result<MultisigSession, String> {
        self.service
            .create_multisig(
                self.account.clone(),
                MultisigSpend {
                    asset: None,
                    to_address: fixture()["recipient"].as_str().unwrap().into(),
                    amount: "1".into(),
                    fee_rate: None,
                    expires_in_secs,
                    memo: None,
                },
            )
            .await
            .map_err(|error| error.to_string())
    }

    async fn sign(
        &self,
        session: &MultisigSession,
        signer: usize,
    ) -> Result<MultisigSession, String> {
        self.sign_as(session, &self.signers[signer]).await
    }

    async fn sign_as(
        &self,
        session: &MultisigSession,
        wallet_id: &str,
    ) -> Result<MultisigSession, String> {
        self.service
            .sign_multisig(
                session.id.clone(),
                session.review_digest.clone(),
                Some(wallet_id.to_string()),
                None,
            )
            .await
            .map_err(|error| error.to_string())
    }

    async fn submit(&self, session: &MultisigSession) -> Result<MultisigSession, String> {
        self.service
            .submit_multisig(session.id.clone())
            .await
            .map_err(|error| error.to_string())
    }

    async fn signed_weight(&self, session: &MultisigSession) -> u64 {
        self.service
            .multisig_session(session.id.clone())
            .await
            .unwrap()
            .signed_weight
    }
}

/// The account's own key holds weight 1 of its owner permission's 2, so an
/// ordinary send from it is refused when it is built, saying why, before
/// anything is signed or broadcast; the account warns of it.
#[tokio::test]
async fn an_ordinary_send_the_accounts_key_cannot_make_alone_is_refused_when_built() {
    let (server, node) = node().await;
    let wallets = wallets(&server).await;
    let warnings: Vec<String> = wallets
        .service
        .multisig_account(wallets.account.clone())
        .await
        .unwrap()
        .warnings
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        warnings,
        [
            "This wallet's key alone no longer meets any permission that can send TRX from the account."
        ]
    );
    let refused = wallets
        .service
        .build_send(crate::send::SendExecutionRequest {
            token_standard: None,
            chain_id: Chain::Tron,
            wallet_id: wallets.account.clone(),
            to_address: fixture()["recipient"].as_str().unwrap().into(),
            amount_str: "1".into(),
            contract_address: None,
            token_decimals: None,
            fee_rate_svb: None,
            fee_sat: None,
            gas_budget: None,
            fee_amount: None,
            evm_overrides: None,
            memo: None,
            coins: Vec::new(),
            additional_payments: Vec::new(),
            fee_priority: None,
            expires_at: None,
            references: Vec::new(),
        })
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(
        refused,
        "This wallet's key cannot send from the account alone: its owner permission needs weight 2 and the key holds 1. Spend from it through its signers' Multisig page."
    );
    assert!(node.lock().unwrap().broadcasts.is_empty());
}

/// Whether the account is still its wallet's to spend from: not under
/// permissions its key does not meet, again once it has its own back, and an
/// address the network does not hold yet is.
#[tokio::test]
async fn an_account_handed_to_other_keys_is_told_from_its_own() {
    let (server, node) = node().await;
    let wallets = wallets(&server).await;
    let taken = async |wallet: &String| {
        wallets
            .service
            .wallet_needs_other_keys(wallet.clone())
            .await
            .unwrap()
    };
    assert!(taken(&wallets.account).await);
    assert!(!taken(&wallets.signers[0]).await);
    let address = fixture()["account"].clone();
    node.lock().unwrap().account = json!({"address": address, "balance": 10_000_000});
    assert!(!taken(&wallets.account).await);
    node.lock().unwrap().account = json!({});
    assert!(!taken(&wallets.account).await);
}

/// A session's transaction expires within a day of being built: a longer
/// or empty lifetime is refused before the network is read, and nothing is
/// kept; a day exactly is built.
#[tokio::test]
async fn a_session_expires_within_a_day_of_being_built() {
    let (server, _) = node().await;
    let wallets = wallets(&server).await;
    let read = server.received_requests().await.unwrap().len();
    for lifetime in [24 * 60 * 60 + 1, 0] {
        assert_eq!(
            wallets.create(Some(lifetime)).await.unwrap_err(),
            "A Tron transaction expires within a day of being built."
        );
    }
    assert_eq!(server.received_requests().await.unwrap().len(), read);
    let sessions = wallets.service.multisig_sessions(wallets.account.clone());
    assert!(sessions.await.unwrap().is_empty());
    let day = wallets.create(Some(24 * 60 * 60)).await.unwrap();
    let left = day.expires_at.unwrap() as f64 - crate::store::now_unix();
    assert!(
        (24.0 * 60.0 * 60.0 - 60.0..=24.0 * 60.0 * 60.0).contains(&left),
        "{left}"
    );
}

/// The transaction is broadcast only once its signers' weights meet the
/// permission's threshold: one of the active permission's two keys is
/// refused, and nothing reaches the node; both are broadcast once.
#[tokio::test]
async fn a_broadcast_short_of_the_threshold_is_refused() {
    let (server, node) = node().await;
    let wallets = wallets(&server).await;
    let session = wallets.create(None).await.unwrap();
    wallets.sign(&session, 0).await.unwrap();
    assert_eq!(
        wallets.submit(&session).await.unwrap_err(),
        "The signers' weights do not yet meet the permission's threshold."
    );
    assert!(node.lock().unwrap().broadcasts.is_empty());
    assert!(wallets.sign(&session, 1).await.unwrap().complete);
    let sent = wallets.submit(&session).await.unwrap();
    assert_eq!(sent.submitted_txid, Some(session.transaction_id));
    assert_eq!(node.lock().unwrap().broadcasts.len(), 1);
}

/// A session is built under the permission the account held then: after
/// it changed, no key signs the session and it is not broadcast, and the
/// session keeps only what it had.
#[tokio::test]
async fn a_changed_permission_stops_signing_and_broadcasting() {
    let (server, node) = node().await;
    let wallets = wallets(&server).await;
    let session = wallets.create(None).await.unwrap();
    wallets.sign(&session, 0).await.unwrap();
    node.lock().unwrap().account["active_permission"][0]["threshold"] = json!(1);
    let changed = "The account's permission changed since this session was built; build it again.";
    assert_eq!(wallets.sign(&session, 1).await.unwrap_err(), changed);
    assert_eq!(wallets.submit(&session).await.unwrap_err(), changed);
    assert_eq!(wallets.signed_weight(&session).await, 1);
    assert!(node.lock().unwrap().broadcasts.is_empty());
}

/// A token transfer read from another signer states the most it costs: the
/// node's 1 TRX multi-signature fee, its bandwidth at full price though free
/// bandwidth pays for it now, and its whole `fee_limit`, TronWeb's 100 TRX.
/// The same transfer allowed to burn one sun more than an ordinary token
/// transfer is refused, and nothing of it is kept.
#[tokio::test]
async fn a_token_transfer_states_its_fee_limit_and_is_held_to_an_ordinary_ones() {
    let (server, _) = node().await;
    let wallets = wallets(&server).await;
    let vector = &fixture()["transactions"][2];
    assert_eq!(vector["name"], "trc20_active");
    let import = |raw: String| {
        wallets.service.import_multisig(
            wallets.account.clone(),
            json!({ "raw_data_hex": raw }).to_string(),
        )
    };
    let raw = vector["raw_data_hex"].as_str().unwrap();
    let session = import(raw.into()).await.unwrap();
    assert_eq!(
        session.fee,
        (101_000_000 + bandwidth(&session, 2) * BANDWIDTH_PRICE).to_string()
    );
    let mut over = crate::send::tron_multisig::decode(&hex::decode(raw).unwrap()).unwrap();
    let crate::send::tron_multisig::TronPayment::Trc20 { fee_limit, .. } = &mut over.payment else {
        panic!("a token transfer");
    };
    *fee_limit = crate::send::tron::TRC20_FEE_LIMIT_SUN + 1;
    let over = hex::encode(over.prepared().unwrap().0.raw);
    assert_eq!(
        import(over).await.unwrap_err().to_string(),
        "The transaction lets its contract burn up to 100.000001 TRX for energy, more than the 100 TRX a token transfer may burn."
    );
    let kept = wallets.service.multisig_sessions(wallets.account.clone());
    assert_eq!(kept.await.unwrap(), [session]);
}

/// A session held with a `fee_limit` above an ordinary token transfer's,
/// unexpired and under the permission as the node states it, is neither
/// signed nor broadcast.
#[tokio::test]
async fn a_held_session_above_the_fee_limit_is_neither_signed_nor_broadcast() {
    let (server, node) = node().await;
    let wallets = wallets(&server).await;
    let fixture = fixture();
    let raw = hex::decode(fixture["transactions"][2]["raw_data_hex"].as_str().unwrap()).unwrap();
    let mut over = crate::send::tron_multisig::decode(&raw).unwrap();
    let crate::send::tron_multisig::TronPayment::Trc20 { fee_limit, .. } = &mut over.payment else {
        panic!("a token transfer");
    };
    *fee_limit = 5_000_000_000;
    let now = (crate::store::now_unix() * 1000.0) as u64;
    (over.reference.timestamp, over.reference.expiration) = (now, now + 60 * 60 * 1000);
    let raw = over.prepared().unwrap().0.raw;
    let permissions = crate::api::tron_http::account_permissions(
        &fixture["getaccount"],
        fixture["account"].as_str().unwrap(),
    )
    .unwrap();
    let account = wallets
        .service
        .stored_wallet(&wallets.account)
        .await
        .unwrap();
    let stored = StoredSession::new(
        &account,
        SessionBody::Tron(TronSession {
            permission: permissions.by_id(2).unwrap().clone(),
            held: None,
            fee_sun: 5_001_000_000,
            raw: hex::encode(&raw),
            signatures: Vec::new(),
        }),
    );
    wallets.service.multisig_save(&stored).await.unwrap();
    let refused = "The transaction lets its contract burn up to 5000 TRX for energy, more than the 100 TRX a token transfer may burn.";
    let signed = wallets.service.sign_multisig(
        stored.id.clone(),
        hex::encode(crate::send::tron_multisig::transaction_id(&raw)),
        Some(wallets.signers[0].clone()),
        None,
    );
    assert_eq!(signed.await.unwrap_err().to_string(), refused);
    let submitted = wallets.service.submit_multisig(stored.id.clone());
    assert_eq!(submitted.await.unwrap_err().to_string(), refused);
    assert!(node.lock().unwrap().broadcasts.is_empty());
}

fn trx(sun: u64) -> String {
    crate::amount::decimal::from_units(u128::from(sun), 6)
}

fn set_balance(node: &Shared, sun: u64) {
    node.lock().unwrap().account["balance"] = json!(sun);
}

/// The bandwidth `session`'s transaction takes carrying `signatures`
/// signatures, counted as java-tron counts it: the signed transaction (its
/// raw data, then each 65-byte signature, each a protobuf field of its own)
/// and 64 points for its result.
fn bandwidth(session: &MultisigSession, signatures: u64) -> u64 {
    let data: serde_json::Value = serde_json::from_str(&session.data).unwrap();
    let raw = data["raw_data_hex"].as_str().unwrap().len() as u64 / 2;
    let length = if raw < 128 { 1 } else { 2 };
    1 + length + raw + signatures * (1 + 1 + 65) + 64
}

/// The fixture's reference, an hour's lifetime from now, under permission
/// `permission_id`.
fn fresh_reference(permission_id: u8) -> crate::send::tron::RawReference {
    let fixture = fixture();
    let now = (crate::store::now_unix() * 1000.0) as u64;
    crate::send::tron::RawReference {
        ref_bytes: hex::decode(fixture["reference"]["ref_block_bytes"].as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap(),
        ref_hash: hex::decode(fixture["reference"]["ref_block_hash"].as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap(),
        expiration: now + 60 * 60 * 1000,
        timestamp: now,
        permission_id,
    }
}

impl Wallets {
    async fn import(&self, raw: &str) -> Result<MultisigSession, String> {
        self.service
            .import_multisig(
                self.account.clone(),
                json!({ "raw_data_hex": raw }).to_string(),
            )
            .await
            .map_err(|error| error.to_string())
    }
}

/// A session is built only when the account's TRX pays its amount and all
/// it burns once each key of its permission signs: the multi-signature fee
/// and, its free bandwidth spent, every bandwidth point of the transaction
/// with both signatures; to a recipient not on the network, the fees for
/// creating that account in place of the bandwidth. Its review states the
/// fee, and one sun short is refused with nothing kept.
#[tokio::test]
async fn a_session_is_built_only_when_the_account_pays_all_it_burns() {
    let (server, node) = node().await;
    let wallets = wallets(&server).await;
    node.lock().unwrap().resources = free_bandwidth(600);
    let probe = wallets.create(None).await.unwrap();
    let fee = MULTI_SIGN_FEE + bandwidth(&probe, 2) * BANDWIDTH_PRICE;
    assert_eq!(probe.fee, fee.to_string());
    wallets.service.discard_multisig(probe.id).await.unwrap();
    let new_recipient = MULTI_SIGN_FEE + CREATE_ACCOUNT_FEE + ACTIVATION_FEE;
    for (absent, fee) in [(false, fee), (true, new_recipient)] {
        if absent {
            let recipient = fixture()["recipient"].as_str().unwrap().to_string();
            node.lock().unwrap().absent.push(recipient);
        }
        set_balance(&node, 1_000_000 + fee - 1);
        assert_eq!(
            wallets.create(None).await.unwrap_err(),
            format!(
                "Insufficient TRX for the amount plus the network fee (requires {} TRX).",
                trx(1_000_000 + fee)
            )
        );
        let sessions = wallets.service.multisig_sessions(wallets.account.clone());
        assert!(sessions.await.unwrap().is_empty());
        set_balance(&node, 1_000_000 + fee);
        let session = wallets.create(None).await.unwrap();
        assert_eq!(session.fee, fee.to_string());
        wallets.service.discard_multisig(session.id).await.unwrap();
    }
}

/// What the account holds is read again before each signature and the
/// broadcast: a balance spent below the amount and the session's fee since
/// it was built stops both, and nothing is signed or broadcast.
#[tokio::test]
async fn a_balance_spent_since_the_session_was_built_stops_signing_and_broadcasting() {
    let (server, node) = node().await;
    let wallets = wallets(&server).await;
    let session = wallets.create(None).await.unwrap();
    // Its review counts its bandwidth at full price; free bandwidth pays for
    // it now, so the multi-signature fee is all it burns.
    assert_eq!(
        session.fee,
        (MULTI_SIGN_FEE + bandwidth(&session, 2) * BANDWIDTH_PRICE).to_string()
    );
    let short = format!(
        "Insufficient TRX for the amount plus the network fee (requires {} TRX).",
        trx(1_000_000 + MULTI_SIGN_FEE)
    );
    set_balance(&node, 1_000_000 + MULTI_SIGN_FEE - 1);
    assert_eq!(wallets.sign(&session, 0).await.unwrap_err(), short);
    assert_eq!(wallets.signed_weight(&session).await, 0);
    set_balance(&node, 50_000_000);
    wallets.sign(&session, 0).await.unwrap();
    assert!(wallets.sign(&session, 1).await.unwrap().complete);
    set_balance(&node, 1_000_000 + MULTI_SIGN_FEE - 1);
    assert_eq!(wallets.submit(&session).await.unwrap_err(), short);
    assert!(node.lock().unwrap().broadcasts.is_empty());
    set_balance(&node, 1_000_000 + MULTI_SIGN_FEE);
    wallets.submit(&session).await.unwrap();
    assert_eq!(node.lock().unwrap().broadcasts.len(), 1);
}

/// A session is not signed or broadcast while it can cost more than its
/// review states, which a network raising its prices makes it: a higher
/// multi-signature fee stops a signature, a higher bandwidth price the
/// broadcast, and nothing is signed or broadcast past them.
#[tokio::test]
async fn a_session_costing_more_than_its_review_is_neither_signed_nor_broadcast() {
    let (server, node) = node().await;
    let wallets = wallets(&server).await;
    let session = wallets.create(None).await.unwrap();
    wallets.sign(&session, 0).await.unwrap();
    let changed = "Network fee changed; build and review again";
    node.lock().unwrap().multi_sign_fee = MULTI_SIGN_FEE + 1;
    assert_eq!(wallets.sign(&session, 1).await.unwrap_err(), changed);
    assert_eq!(wallets.signed_weight(&session).await, 1);
    node.lock().unwrap().multi_sign_fee = MULTI_SIGN_FEE;
    wallets.sign(&session, 1).await.unwrap();
    node.lock().unwrap().bandwidth_price = BANDWIDTH_PRICE + 1;
    assert_eq!(wallets.submit(&session).await.unwrap_err(), changed);
    assert!(node.lock().unwrap().broadcasts.is_empty());
}

/// A session reviewed while free bandwidth paid for it is still signed and
/// broadcast once that bandwidth is spent, the account's TRX paying for
/// every point: its review counted them at full price.
#[tokio::test]
async fn a_session_is_signed_and_broadcast_after_its_free_bandwidth_is_spent() {
    let (server, node) = node().await;
    let wallets = wallets(&server).await;
    let session = wallets.create(None).await.unwrap();
    wallets.sign(&session, 0).await.unwrap();
    node.lock().unwrap().resources = free_bandwidth(600);
    assert!(wallets.sign(&session, 1).await.unwrap().complete);
    wallets.submit(&session).await.unwrap();
    assert_eq!(node.lock().unwrap().broadcasts.len(), 1);
}

/// A session is reviewed with a signature from every key of its permission
/// and broadcast with those it carries: under the owner's two of three,
/// the review counts three signatures' bandwidth, and two signers' broadcast
/// needs only two's, refused one sun short of it.
#[tokio::test]
async fn a_broadcast_is_priced_on_the_signatures_it_carries() {
    let (server, node) = node().await;
    let wallets = wallets(&server).await;
    node.lock().unwrap().resources = free_bandwidth(600);
    let fixture = fixture();
    let (raw, _) = crate::send::tron::encode_with_json(
        fixture["account"].as_str().unwrap(),
        crate::send::tron::Transfer::Native {
            to: fixture["recipient"].as_str().unwrap(),
            amount: 1_000_000,
        },
        &fresh_reference(0),
    )
    .unwrap();
    let session = wallets.import(&hex::encode(&raw.raw)).await.unwrap();
    assert_eq!(
        session.fee,
        (MULTI_SIGN_FEE + bandwidth(&session, 3) * BANDWIDTH_PRICE).to_string()
    );
    wallets.sign(&session, 0).await.unwrap();
    assert!(wallets.sign(&session, 1).await.unwrap().complete);
    let two = 1_000_000 + MULTI_SIGN_FEE + bandwidth(&session, 2) * BANDWIDTH_PRICE;
    set_balance(&node, two - 1);
    assert_eq!(
        wallets.submit(&session).await.unwrap_err(),
        format!(
            "Insufficient TRX for the amount plus the network fee (requires {} TRX).",
            trx(two)
        )
    );
    set_balance(&node, two);
    wallets.submit(&session).await.unwrap();
    assert_eq!(node.lock().unwrap().broadcasts.len(), 1);
}

/// A token transfer read from another signer is priced by a constant call
/// of it: one that fails, or needs energy worth more than its fee limit, is
/// refused, and so is one whose TRX does not pay the multi-signature fee
/// and the bandwidth and energy it burns; nothing of them is kept. Its
/// review states the most it costs: those fees and its whole fee limit in
/// place of the energy.
#[tokio::test]
async fn a_token_transfer_read_in_is_priced_by_a_call_of_it() {
    let (server, node) = node().await;
    let wallets = wallets(&server).await;
    node.lock().unwrap().resources = free_bandwidth(600);
    let raw = fixture()["transactions"][2]["raw_data_hex"]
        .as_str()
        .unwrap()
        .to_string();
    let probe = wallets.import(&raw).await.unwrap();
    let bandwidth = bandwidth(&probe, 2) * BANDWIDTH_PRICE;
    assert_eq!(
        probe.fee,
        (MULTI_SIGN_FEE + bandwidth + crate::send::tron::TRC20_FEE_LIMIT_SUN).to_string()
    );
    wallets.service.discard_multisig(probe.id).await.unwrap();
    let burn = MULTI_SIGN_FEE + bandwidth + 64_285 * ENERGY_PRICE;
    for (call, balance, refused) in [
        (
            json!({"constant_result": [""], "energy_used": 8_624,
                "result": {"result": true, "message": "REVERT opcode executed"},
                "transaction": {"ret": [{"ret": "FAILED"}]}}),
            50_000_000,
            "The token contract refuses this transfer: sent, it would fail and still burn its fee."
                .to_string(),
        ),
        (
            call_using(crate::send::tron::TRC20_FEE_LIMIT_SUN / ENERGY_PRICE + 1),
            50_000_000,
            "This transfer would use energy worth 100.00011 TRX, more than the 100 TRX a token transfer may burn."
                .to_string(),
        ),
        (
            call_using(64_285),
            burn - 1,
            format!(
                "Insufficient TRX for the {} network fee ({} TRX).",
                Chain::Tron.chain_display_name(),
                trx(burn)
            ),
        ),
    ] {
        node.lock().unwrap().call = call;
        set_balance(&node, balance);
        assert_eq!(wallets.import(&raw).await.unwrap_err(), refused);
    }
    let kept = wallets.service.multisig_sessions(wallets.account.clone());
    assert!(kept.await.unwrap().is_empty());
    set_balance(&node, burn);
    wallets.import(&raw).await.unwrap();
}

/// A token transfer read in whose bandwidth free bandwidth alone pays for
/// must hold that bandwidth at full price beside the multi-signature fee
/// and the energy it burns: once the network's shared pool of free
/// bandwidth is spent, both fees are burned before the call runs. With
/// staked bandwidth paying, it need not.
#[tokio::test]
async fn a_token_transfer_read_in_on_free_bandwidth_alone_holds_its_bandwidth() {
    let (server, node) = node().await;
    let wallets = wallets(&server).await;
    let raw = fixture()["transactions"][2]["raw_data_hex"]
        .as_str()
        .unwrap()
        .to_string();
    set_balance(&node, 50_000_000);
    let probe = wallets.import(&raw).await.unwrap();
    let bandwidth = bandwidth(&probe, 2) * BANDWIDTH_PRICE;
    wallets.service.discard_multisig(probe.id).await.unwrap();
    let burn = MULTI_SIGN_FEE + 64_285 * ENERGY_PRICE;
    set_balance(&node, burn + bandwidth - 1);
    assert_eq!(
        wallets.import(&raw).await.unwrap_err(),
        format!(
            "Insufficient TRX: this transfer burns {} TRX and must hold {} TRX more, which its bandwidth burns if the network's shared pool of free bandwidth is spent.",
            trx(burn),
            trx(bandwidth)
        )
    );
    node.lock().unwrap().resources = json!({"freeNetLimit": 600, "NetLimit": 1_000});
    wallets.import(&raw).await.unwrap();
}

/// A TRC-10 transfer read from another signer is held to what the account
/// holds: less of the token than it sends, or TRX short of the
/// multi-signature fee and its bandwidth at full price, is refused. Its
/// review states those two.
#[tokio::test]
async fn a_trc10_transfer_read_in_is_held_to_the_token_and_trx_it_needs() {
    let (server, node) = node().await;
    let wallets = wallets(&server).await;
    let fixture = fixture();
    let (raw, _) = crate::send::tron::encode_with_json(
        fixture["account"].as_str().unwrap(),
        crate::send::tron::Transfer::Trc10 {
            asset_id: "1002000",
            to: fixture["recipient"].as_str().unwrap(),
            amount: 5,
        },
        &fresh_reference(2),
    )
    .unwrap();
    let raw = hex::encode(&raw.raw);
    node.lock().unwrap().account["assetV2"] = json!([{"key": "1002000", "value": 4}]);
    assert_eq!(
        wallets.import(&raw).await.unwrap_err(),
        "Insufficient TRC-10 token balance"
    );
    node.lock().unwrap().account["assetV2"] = json!([{"key": "1002000", "value": 5}]);
    let session = wallets.import(&raw).await.unwrap();
    // Shown in the token's own unit, under the catalog's symbol for it.
    let output = &session.outputs[0];
    assert_eq!((output.value.as_str(), output.decimals), ("5", Some(6)));
    assert_eq!(output.amount.as_deref(), Some("0.000005"));
    assert_eq!(output.symbol.as_deref(), Some("BTTOLD"));
    // Every bandwidth point at full price, though the account's free
    // bandwidth is unspent: the most it burns.
    let fee = MULTI_SIGN_FEE + bandwidth(&session, 2) * BANDWIDTH_PRICE;
    assert_eq!(session.fee, fee.to_string());
    wallets.service.discard_multisig(session.id).await.unwrap();
    set_balance(&node, fee - 1);
    assert_eq!(
        wallets.import(&raw).await.unwrap_err(),
        format!(
            "Insufficient TRX for the {} network fee ({} TRX).",
            Chain::Tron.chain_display_name(),
            trx(fee)
        )
    );
}

impl Wallets {
    /// Track the fixture's contract no token list names as a TRC-20 token,
    /// or forget it.
    async fn track_untracked_contract(&self, tracked: bool) {
        use crate::store::state::StateCommand;
        let contract = fixture()["untracked_contract"]
            .as_str()
            .unwrap()
            .to_string();
        let command = if tracked {
            StateCommand::AddCustomToken {
                standard: Some(crate::registry::TokenStandard::Trc20),
                chain_id: Chain::Tron,
                symbol: "TEST".into(),
                name: "Test".into(),
                contract,
                coingecko_id: String::new(),
                coinpaprika_id: String::new(),
                decimals: Some(6),
            }
        } else {
            StateCommand::RemoveCustomToken {
                chain_id: Chain::Tron,
                contract,
            }
        };
        self.service.apply_state_command(command).await.unwrap();
    }
}

/// What TronWeb writes beyond one ordinary transfer is refused when read in,
/// before the network is asked anything, and nothing of it is kept: TronWeb's
/// own default `fee_limit`, 150 TRX, is above an ordinary token transfer's,
/// and a transfer on a contract or TRC-10 asset no token list names is
/// refused, saying so, until the wallet tracks it.
#[tokio::test]
async fn a_transaction_read_in_is_one_ordinary_transfer_of_a_tracked_token() {
    let (server, _) = node().await;
    let wallets = wallets(&server).await;
    let fixture = fixture();
    let read = server.received_requests().await.unwrap().len();
    let unread = "The transaction is not a TRX, TRC-10 or TRC-20 transfer or a permission change as Spectra writes one.";
    let lifetime = "A Tron transaction expires within a day of being built.";
    let vector = |name: &str| {
        fixture["malformed"]
            .as_array()
            .unwrap()
            .iter()
            .find(|vector| vector["name"] == name)
            .unwrap()["raw_data_hex"]
            .as_str()
            .unwrap()
            .to_string()
    };
    for malformed in fixture["malformed"].as_array().unwrap() {
        if malformed["refused_by"] != "decode" {
            continue;
        }
        let name = malformed["name"].as_str().unwrap();
        let expected = if name.contains("lifetime") || name.contains("expires") {
            lifetime
        } else {
            unread
        };
        let refused = wallets.import(malformed["raw_data_hex"].as_str().unwrap());
        assert_eq!(refused.await.unwrap_err(), expected, "{name}");
    }
    assert_eq!(server.received_requests().await.unwrap().len(), read);
    assert_eq!(
        wallets
            .import(&vector("tronweb_default_fee_limit"))
            .await
            .unwrap_err(),
        "The transaction lets its contract burn up to 150 TRX for energy, more than the 100 TRX a token transfer may burn."
    );
    let untracked = vector("untracked_contract");
    assert_eq!(
        wallets.import(&untracked).await.unwrap_err(),
        format!(
            "{} on {} is not a token this wallet tracks",
            fixture["untracked_contract"].as_str().unwrap(),
            Chain::Tron.chain_display_name()
        )
    );
    // So is a TRC-10 token whose asset ID the list lacks.
    let (trc10, _) = crate::send::tron::encode_with_json(
        fixture["account"].as_str().unwrap(),
        crate::send::tron::Transfer::Trc10 {
            asset_id: "1000001",
            to: fixture["recipient"].as_str().unwrap(),
            amount: 5,
        },
        &fresh_reference(2),
    )
    .unwrap();
    assert_eq!(
        wallets.import(&hex::encode(&trc10.raw)).await.unwrap_err(),
        format!(
            "1000001 on {} is not a token this wallet tracks",
            Chain::Tron.chain_display_name()
        )
    );
    let sessions = wallets.service.multisig_sessions(wallets.account.clone());
    assert!(sessions.await.unwrap().is_empty());
    wallets.track_untracked_contract(true).await;
    let session = wallets.import(&untracked).await.unwrap();
    let output = &session.outputs[0];
    assert_eq!(
        output.asset.as_deref(),
        fixture["untracked_contract"].as_str()
    );
    // Its symbol and decimals are the list's.
    assert_eq!(
        (output.symbol.as_deref(), output.decimals),
        (Some("TEST"), Some(6))
    );
    assert_eq!(
        output.amount,
        crate::amount::decimal::from_unit_digits(&output.value, 6)
    );
}

/// A token the wallet stops tracking after a session was read in stops the
/// session: no key signs it and it is not broadcast until the token is
/// tracked again.
#[tokio::test]
async fn a_token_no_longer_tracked_stops_signing_and_broadcasting() {
    let (server, node) = node().await;
    let wallets = wallets(&server).await;
    let fixture = fixture();
    let contract = fixture["untracked_contract"].as_str().unwrap();
    let (prepared, _) = crate::send::tron::encode_with_json(
        fixture["account"].as_str().unwrap(),
        crate::send::tron::Transfer::Token {
            contract,
            to: fixture["recipient"].as_str().unwrap(),
            amount: 1_234_567,
            fee_limit: crate::send::tron::TRC20_FEE_LIMIT_SUN,
        },
        &fresh_reference(2),
    )
    .unwrap();
    wallets.track_untracked_contract(true).await;
    let session = wallets.import(&hex::encode(&prepared.raw)).await.unwrap();
    wallets.sign(&session, 0).await.unwrap();
    wallets.track_untracked_contract(false).await;
    let untracked = format!(
        "{contract} on {} is not a token this wallet tracks",
        Chain::Tron.chain_display_name()
    );
    // What was reviewed named the token; reviewed again, it is refused.
    assert_eq!(
        wallets.sign(&session, 1).await.unwrap_err(),
        "The session is not the one reviewed; review it again."
    );
    let unnamed = wallets.service.multisig_session(session.id.clone());
    let unnamed = unnamed.await.unwrap();
    assert_eq!(unnamed.outputs[0].symbol, None);
    assert_eq!(wallets.sign(&unnamed, 1).await.unwrap_err(), untracked);
    assert_eq!(wallets.signed_weight(&session).await, 1);
    wallets.track_untracked_contract(true).await;
    assert!(wallets.sign(&session, 1).await.unwrap().complete);
    wallets.track_untracked_contract(false).await;
    assert_eq!(wallets.submit(&session).await.unwrap_err(), untracked);
    assert!(node.lock().unwrap().broadcasts.is_empty());
    wallets.track_untracked_contract(true).await;
    wallets.submit(&session).await.unwrap();
    assert_eq!(node.lock().unwrap().broadcasts.len(), 1);
}

/// Past its deadline a transaction is neither signed nor broadcast: TronWeb's
/// transaction expired in 2025, and read in now it is refused both.
#[tokio::test]
async fn a_session_past_its_deadline_is_neither_signed_nor_broadcast() {
    let (server, node) = node().await;
    let wallets = wallets(&server).await;
    let vector = &fixture()["transactions"][0];
    let session = wallets
        .service
        .import_multisig(
            wallets.account.clone(),
            json!({"raw_data_hex": vector["raw_data_hex"], "txID": vector["txID"]}).to_string(),
        )
        .await
        .unwrap();
    assert!(session.expires_at.unwrap() < crate::store::now_unix() as u64);
    let passed = "The transaction's deadline has passed; build it again.";
    assert_eq!(wallets.sign(&session, 0).await.unwrap_err(), passed);
    assert_eq!(wallets.submit(&session).await.unwrap_err(), passed);
    assert_eq!(wallets.signed_weight(&session).await, 0);
    assert!(node.lock().unwrap().broadcasts.is_empty());
}

/// A submission is recorded, and closes as expired on a single-key send's
/// proof: the session's expiration is over by this device's clock and the
/// newest solidified block, and the node holds the transaction in no block
/// that could take it.
#[tokio::test]
async fn a_submission_closes_as_expired_only_on_its_sessions_proof() {
    use crate::service::multisig::record_tests::{
        closes_as_expired, poll, record, refile, refused_discard,
    };
    let (server, node) = node().await;
    let wallets = wallets(&server).await;
    let service = &wallets.service;
    let created = wallets.create(None).await.unwrap();
    wallets.sign(&created, 0).await.unwrap();
    let session = wallets.sign(&created, 1).await.unwrap();
    wallets.submit(&session).await.unwrap();
    let sent = record(service, &session).await;
    assert_eq!(
        sent.transaction_hash.as_ref(),
        Some(&session.transaction_id)
    );
    assert_eq!((sent.amount.as_str(), sent.failure_reason), ("1", None));
    refused_discard(service, &session).await;
    node.lock().unwrap().solid_ms = u64::MAX;
    assert!(poll(service, Chain::Tron).await.is_empty());

    // The same transfer, its minute ten minutes over.
    let mut stored = service.multisig_load(&session.id).await.unwrap();
    let SessionBody::Tron(held) = &mut stored.body else {
        panic!("not a Tron session");
    };
    let mut decoded = tron::decode(&hex::decode(&held.raw).unwrap()).unwrap();
    let expiration = (crate::store::now_unix() * 1000.0) as u64 - 600_000;
    decoded.reference.expiration = expiration;
    decoded.reference.timestamp = expiration - 60_000;
    let raw = decoded.prepared().unwrap().0.raw;
    held.raw = hex::encode(&raw);
    held.signatures.clear();
    refile(service, &stored, hex::encode(tron::transaction_id(&raw))).await;
    node.lock().unwrap().solid_ms = expiration + 59_999;
    assert!(poll(service, Chain::Tron).await.is_empty());
    node.lock().unwrap().solid_ms = expiration + 60_000;
    closes_as_expired(service, &session).await;
}

const USDT: &str = "TR7NHqjeKQxGTCi8q8ZY4pL8otSzgjLj6t";
const TRC10: &str = "1002000";

impl Wallets {
    async fn create_token(&self, asset: &str, amount: &str) -> Result<MultisigSession, String> {
        self.service
            .create_multisig(
                self.account.clone(),
                MultisigSpend {
                    asset: Some(asset.into()),
                    to_address: fixture()["recipient"].as_str().unwrap().into(),
                    amount: amount.into(),
                    fee_rate: None,
                    expires_in_secs: None,
                    memo: None,
                },
            )
            .await
            .map_err(|error| error.to_string())
    }

    async fn change(
        &self,
        permission: Option<&str>,
        signers: &[(&str, u64)],
        threshold: u64,
    ) -> Result<MultisigSession, String> {
        self.service
            .create_multisig_signer_change(
                self.account.clone(),
                MultisigSignerChange {
                    permission: permission.map(str::to_string),
                    signers: signers
                        .iter()
                        .map(|(signer, weight)| MultisigSignerWeight {
                            signer: signer.to_string(),
                            weight: *weight,
                        })
                        .collect(),
                    threshold,
                    high_threshold: None,
                    expires_in_secs: None,
                },
            )
            .await
            .map_err(|error| error.to_string())
    }
}

fn payment(session: &MultisigSession) -> crate::send::tron_multisig::DecodedTronTransaction {
    let data: serde_json::Value = serde_json::from_str(&session.data).unwrap();
    let raw = hex::decode(data["raw_data_hex"].as_str().unwrap()).unwrap();
    crate::send::tron_multisig::decode(&raw).unwrap()
}

/// A token payment is an ordinary send's transfer under the permission that
/// covers its contract: a TRC-20's call may burn what a single key's may,
/// the amount is in the token's unit, and both signatures broadcast it. An
/// active permission that does not cover contract calls leaves a TRC-20
/// payment to the owner's.
#[tokio::test]
async fn a_token_is_paid_under_the_permission_that_covers_its_contract() {
    let (server, node) = node().await;
    let wallets = wallets(&server).await;
    node.lock().unwrap().account["assetV2"] = json!([{"key": TRC10, "value": 2_500_000}]);
    for (asset, symbol, limit) in [
        (USDT, "USDT", crate::send::tron::TRC20_FEE_LIMIT_SUN),
        (TRC10, "BTTOLD", 0),
    ] {
        let session = wallets.create_token(asset, "2.5").await.unwrap();
        let [output] = session.outputs.as_slice() else {
            panic!("{session:?}");
        };
        assert_eq!(output.asset.as_deref(), Some(asset));
        assert_eq!(output.value, "2500000");
        assert_eq!(output.amount.as_deref(), Some("2.5"));
        assert_eq!(output.symbol.as_deref(), Some(symbol));
        assert_eq!(output.address, fixture()["recipient"].as_str().unwrap());
        assert_eq!(
            session.fee,
            (MULTI_SIGN_FEE + bandwidth(&session, 2) * BANDWIDTH_PRICE + limit).to_string()
        );
        assert_eq!(payment(&session).reference.permission_id, 2);
        wallets.sign(&session, 0).await.unwrap();
        assert!(wallets.sign(&session, 1).await.unwrap().complete);
        let sent = wallets.submit(&session).await.unwrap();
        assert_eq!(sent.submitted_txid, Some(session.transaction_id));
    }
    assert_eq!(node.lock().unwrap().broadcasts.len(), 2);

    // TransferContract and TransferAssetContract alone.
    node.lock().unwrap().account["active_permission"][0]["operations"] =
        json!(format!("06{}", "00".repeat(31)));
    let session = wallets.create_token(USDT, "2.5").await.unwrap();
    assert_eq!(payment(&session).reference.permission_id, 0);
    assert_eq!(session.signers.len(), 3);
}

/// A token payment the network would fail, or whose amount is scaled by
/// decimals the token does not state, is refused when built, and nothing of
/// it is kept.
#[tokio::test]
async fn a_token_payment_the_network_would_fail_is_refused_when_built() {
    let (server, node) = node().await;
    let wallets = wallets(&server).await;
    let refused = |asset: &'static str, amount: &'static str| {
        let wallets = &wallets;
        async move { wallets.create_token(asset, amount).await.unwrap_err() }
    };
    node.lock().unwrap().account["assetV2"] = json!([{"key": TRC10, "value": 2_499_999}]);
    assert_eq!(
        refused(TRC10, "2.5").await,
        "Insufficient TRC-10 token balance"
    );
    node.lock().unwrap().call = json!({"constant_result": [""], "energy_used": 8_624,
        "result": {"result": true, "message": "REVERT opcode executed"},
        "transaction": {"ret": [{"ret": "FAILED"}]}});
    assert_eq!(
        refused(USDT, "2.5").await,
        "The token contract refuses this transfer: sent, it would fail and still burn its fee."
    );
    node.lock().unwrap().call = call_using(64_285);
    set_balance(&node, MULTI_SIGN_FEE);
    for asset in [USDT, TRC10] {
        node.lock().unwrap().account["assetV2"] = json!([{"key": TRC10, "value": 2_500_000}]);
        let refusal = refused(asset, "2.5").await;
        assert!(refusal.starts_with("Insufficient TRX"), "{refusal}");
    }
    set_balance(&node, 50_000_000);
    for amount in ["0", "0.0000001", "all"] {
        assert_eq!(refused(USDT, amount).await, "Invalid amount");
    }
    node.lock().unwrap().decimals = 5;
    for asset in [USDT, TRC10] {
        assert_eq!(
            refused(asset, "2.5").await,
            "Token decimals do not match the selected network"
        );
    }
    let untracked = fixture()["untracked_contract"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        wallets.create_token(&untracked, "1").await.unwrap_err(),
        format!(
            "{untracked} on {} is not a token this wallet tracks",
            Chain::Tron.chain_display_name()
        )
    );
    let sessions = wallets.service.multisig_sessions(wallets.account.clone());
    assert!(sessions.await.unwrap().is_empty());
}

fn address(index: usize) -> String {
    fixture()["keys"][index]["address"]
        .as_str()
        .unwrap()
        .to_string()
}

fn warnings(session: &MultisigSession) -> Vec<String> {
    let change = session.change.as_ref().expect("a change of signers");
    change.warnings.iter().map(ToString::to_string).collect()
}

/// `name`'s threshold and each signer's weight before and after, in the
/// order the review lists them.
type Reviewed = (Option<u64>, Option<u64>, Vec<(String, u64, u64)>);

fn reviewed(session: &MultisigSession, name: &str) -> Reviewed {
    let permission = session
        .change
        .as_ref()
        .unwrap()
        .permissions
        .iter()
        .find(|permission| permission.name == name)
        .unwrap_or_else(|| panic!("{name}"));
    (
        permission.threshold_before,
        permission.threshold,
        permission
            .signers
            .iter()
            .map(|signer| (signer.signer.clone(), signer.weight_before, signer.weight))
            .collect(),
    )
}

fn written(session: &MultisigSession) -> TronPermissions {
    let data: serde_json::Value = serde_json::from_str(&session.data).unwrap();
    let raw = hex::decode(data["raw_data_hex"].as_str().unwrap()).unwrap();
    let TronTransaction::Permissions(update) =
        crate::send::tron_multisig::decode_transaction(&raw).unwrap()
    else {
        panic!("a change of permissions");
    };
    update.permissions()
}

fn held(node: &Shared) -> TronPermissions {
    crate::api::tron_http::account_permissions(&node.lock().unwrap().account, &address(0)).unwrap()
}

/// A change of one permission writes every other back as the account holds
/// it, is signed under the owner's and costs the network's own fee beside
/// the multi-signature fee and bandwidth. Its review shows every permission
/// before and after, and it is recorded as a change of signers.
#[tokio::test]
async fn one_permission_is_changed_and_the_others_are_written_back() {
    let (server, node) = node().await;
    let wallets = wallets(&server).await;
    set_balance(&node, 200_000_000);
    let third = fixture()["third_party"].as_str().unwrap().to_string();
    let (k0, k1, k2) = (address(0), address(1), address(2));
    let session = wallets
        .change(Some("active (2)"), &[(&k1, 2), (&k2, 1), (&third, 1)], 3)
        .await
        .unwrap();
    assert!(session.outputs.is_empty());
    assert_eq!((session.threshold, session.signers.len()), (2, 3));
    assert_eq!(
        session.fee,
        (UPDATE_FEE + MULTI_SIGN_FEE + bandwidth(&session, 3) * BANDWIDTH_PRICE).to_string()
    );
    assert_eq!(
        reviewed(&session, "owner (0)"),
        (
            Some(2),
            Some(2),
            [&k0, &k1, &k2]
                .map(|signer| (signer.clone(), 1, 1))
                .to_vec()
        )
    );
    assert_eq!(
        reviewed(&session, "active (2)"),
        (
            Some(2),
            Some(3),
            vec![
                (k1.clone(), 1, 2),
                (k2.clone(), 1, 1),
                (third.clone(), 0, 1)
            ]
        )
    );
    let mut expected = held(&node);
    expected.actives[0].threshold = 3;
    expected.actives[0].keys = [(&k1, 2), (&k2, 1), (&third, 1)]
        .map(|(signer, weight)| TronKey {
            address: signer.clone(),
            weight,
        })
        .to_vec();
    assert_eq!(written(&session), expected);

    wallets.sign(&session, 0).await.unwrap();
    assert!(wallets.sign(&session, 1).await.unwrap().complete);
    let sent = wallets.submit(&session).await.unwrap();
    assert_eq!(sent.submitted_txid, Some(session.transaction_id));
    let record = wallets.service.history_record(&session.id).await;
    assert_eq!(
        record.unwrap().unwrap().kind,
        crate::store::wallet_domain::TransactionKind::ChangeSigners
    );
}

/// The account's permissions where it has only its own key: java-tron's
/// defaults as a node reports them, and as an account made before
/// permissions came reports none.
fn own_key_alone(reported: bool) -> serde_json::Value {
    let mut account = json!({"address": address(0), "balance": 200_000_000});
    if reported {
        let keys = json!([{"address": address(0), "weight": 1}]);
        account["owner_permission"] =
            json!({"permission_name": "owner", "threshold": 1, "keys": keys});
        account["active_permission"] = json!([{"type": "Active", "id": 2,
            "permission_name": "active", "threshold": 1,
            "operations": fixture()["default_operations"], "keys": keys}]);
    }
    account
}

/// An account with only its own key takes several signers in a session that
/// key signs alone, for no multi-signature fee. Giving the owner permission
/// alone new signers leaves the account's key spending under the active one,
/// which the review warns of; an account that reports no active permission
/// is written java-tron's default one, shown as new.
#[tokio::test]
async fn an_accounts_own_key_alone_gives_it_several_signers() {
    let (k0, k1, k2) = (address(0), address(1), address(2));
    for reported in [true, false] {
        let (server, node) = node().await;
        let wallets = wallets(&server).await;
        {
            let mut node = node.lock().unwrap();
            node.account = own_key_alone(reported);
            node.signatures = 1;
        }
        let session = wallets
            .change(None, &[(&k0, 1), (&k1, 1), (&k2, 1)], 2)
            .await
            .unwrap();
        assert_eq!((session.threshold, session.signers.len()), (1, 1));
        assert_eq!(
            session.signers[0].wallet_id.as_ref(),
            Some(&wallets.account)
        );
        assert_eq!(
            session.fee,
            (UPDATE_FEE + bandwidth(&session, 1) * BANDWIDTH_PRICE).to_string()
        );
        assert_eq!(
            reviewed(&session, "owner (0)"),
            (
                Some(1),
                Some(2),
                vec![(k0.clone(), 1, 1), (k1.clone(), 0, 1), (k2.clone(), 0, 1)]
            )
        );
        let before = reported.then_some(1);
        assert_eq!(
            reviewed(&session, "active (2)"),
            (before, Some(1), vec![(k0.clone(), before.unwrap_or(0), 1)])
        );
        assert_eq!(
            warnings(&session)[..2],
            [
                "owner (0): the account's own key no longer meets this permission alone.",
                "active (2): 1 of its signers can still move the account's funds, fewer than the 2 that owner (0) needs.",
            ]
        );
        assert_eq!(
            wallets.sign(&session, 0).await.unwrap_err(),
            "Key1 holds no weight in the permission this transaction names."
        );
        let signed = wallets.sign_as(&session, &wallets.account).await.unwrap();
        assert!(signed.complete);
        wallets.submit(&session).await.unwrap();
        assert_eq!(node.lock().unwrap().broadcasts.len(), 1);
    }
}

/// A change is refused where it changes nothing, names a permission the
/// account lacks, or the account's TRX, or the account itself, is not there
/// to pay for it.
#[tokio::test]
async fn a_change_of_permissions_that_cannot_be_made_is_refused() {
    let (server, node) = node().await;
    let wallets = wallets(&server).await;
    set_balance(&node, 200_000_000);
    let (k1, k2) = (address(1), address(2));
    let active = Some("active (2)");
    assert_eq!(
        // The keys it has, in another order.
        wallets
            .change(active, &[(&k2, 1), (&k1, 1)], 2)
            .await
            .unwrap_err(),
        "The account already has these signers and this threshold."
    );
    assert_eq!(
        wallets
            .change(Some("active (3)"), &[(&k1, 1)], 1)
            .await
            .unwrap_err(),
        "The account has no permission named active (3) to change."
    );
    assert_eq!(
        wallets.change(active, &[], 0).await.unwrap_err(),
        "The account needs at least one signer."
    );
    node.lock().unwrap().resources = free_bandwidth(600);
    let probe = wallets.change(active, &[(&k1, 1)], 1).await.unwrap();
    let fee = UPDATE_FEE + MULTI_SIGN_FEE + bandwidth(&probe, 3) * BANDWIDTH_PRICE;
    assert_eq!(probe.fee, fee.to_string());
    set_balance(&node, fee - 1);
    let short = format!(
        "Insufficient TRX for the {} network fee ({} TRX).",
        Chain::Tron.chain_display_name(),
        trx(fee)
    );
    assert_eq!(
        wallets.change(active, &[(&k1, 1)], 1).await.unwrap_err(),
        short
    );
    assert_eq!(wallets.sign(&probe, 0).await.unwrap_err(), short);
    set_balance(&node, fee);
    wallets.sign(&probe, 0).await.unwrap();
    node.lock().unwrap().account = json!({});
    assert_eq!(
        wallets.change(None, &[(&k1, 1)], 1).await.unwrap_err(),
        "This wallet's account does not exist on the network yet"
    );
}

/// A change was reviewed against every permission of the account: another
/// than the one that signs it changing under it stops its signatures and its
/// broadcast.
#[tokio::test]
async fn a_change_built_under_other_permissions_is_neither_signed_nor_broadcast() {
    let (server, node) = node().await;
    let wallets = wallets(&server).await;
    set_balance(&node, 200_000_000);
    let owner = [(address(1), 1), (address(2), 1)];
    let owner = owner
        .each_ref()
        .map(|(key, weight)| (key.as_str(), *weight));
    let session = wallets.change(None, &owner, 2).await.unwrap();
    wallets.sign(&session, 0).await.unwrap();
    node.lock().unwrap().account["active_permission"][0]["threshold"] = json!(1);
    let changed = "The account's permission changed since this session was built; build it again.";
    assert_eq!(wallets.sign(&session, 1).await.unwrap_err(), changed);
    assert_eq!(wallets.submit(&session).await.unwrap_err(), changed);
    assert!(node.lock().unwrap().broadcasts.is_empty());
}

/// A super representative's witness permission goes back as it is with a
/// change of another, which the network would fail without it.
#[tokio::test]
async fn a_super_representatives_witness_permission_is_written_back() {
    let (server, node) = node().await;
    let wallets = wallets(&server).await;
    set_balance(&node, 200_000_000);
    {
        let mut node = node.lock().unwrap();
        node.account["is_witness"] = json!(true);
        node.account["witness_permission"] = json!({"type": "Witness", "id": 1,
            "permission_name": "witness", "threshold": 1,
            "keys": [{"address": address(1), "weight": 1}]});
    }
    let session = wallets
        .change(Some("active (2)"), &[(&address(1), 1)], 1)
        .await
        .unwrap();
    assert_eq!(
        reviewed(&session, "witness (1)"),
        (Some(1), Some(1), vec![(address(1), 1, 1)])
    );
    assert_eq!(written(&session).witness, held(&node).witness);
    // It signs no transaction, so the account view leaves it out.
    let account = wallets.service.multisig_account(wallets.account.clone());
    let names: Vec<String> = account
        .await
        .unwrap()
        .permissions
        .into_iter()
        .map(|permission| permission.name)
        .collect();
    assert_eq!(names, ["owner (0)", "active (2)"]);
}

/// An update another signer wrote is read from its bytes and set beside the
/// account's permissions: refused where it gives a witness permission to an
/// account that is no super representative, or adds a permission, takes one
/// away or changes what one covers, none of which a review shows. One that
/// changes signers alone joins the session it was exported from, and one
/// under an active permission that may change permissions says so.
#[tokio::test]
async fn an_update_read_in_changes_signers_alone() {
    let (server, node) = node().await;
    let wallets = wallets(&server).await;
    set_balance(&node, 200_000_000);
    let block = BlockReference {
        number: fixture()["block"]["number"].as_u64().unwrap(),
        id: hex::decode(fixture()["block"]["id"].as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap(),
        timestamp_ms: now_ms(),
    };
    let update = |permission_id: u8, edit: &dyn Fn(&mut TronPermissions)| {
        let mut permissions = held(&node);
        permissions.owner.threshold = 3;
        edit(&mut permissions);
        let update =
            PermissionUpdate::new(&address(0), permissions, &block, permission_id, 3_600_000);
        hex::encode(update.unwrap().prepared().unwrap().0)
    };
    let witness = "The update gives a witness permission to an account that is no super representative, or takes one's away.";
    let shape = "The update adds or removes a permission, or changes one's name or what it covers, which no review here shows.";
    let with_update = format!("060000800040{}", "00".repeat(26));
    let cases: [(&dyn Fn(&mut TronPermissions), &str); 4] = [
        (
            &|permissions| {
                permissions.witness = Some(TronPermission {
                    id: 1,
                    name: "witness".into(),
                    threshold: 1,
                    operations: None,
                    keys: permissions.owner.keys[..1].to_vec(),
                })
            },
            witness,
        ),
        (
            &|permissions| {
                let mut second = permissions.actives[0].clone();
                second.id = 3;
                permissions.actives.push(second);
            },
            shape,
        ),
        (
            &|permissions| permissions.actives[0].operations = Some(with_update.clone()),
            shape,
        ),
        (
            &|permissions| permissions.actives[0].name = "spending".into(),
            shape,
        ),
    ];
    for (edit, expected) in cases {
        assert_eq!(
            wallets.import(&update(0, edit)).await.unwrap_err(),
            expected
        );
    }
    assert_eq!(
        wallets.import(&update(2, &|_| {})).await.unwrap_err(),
        "The transaction names a permission that does not cover it."
    );
    let sessions = wallets.service.multisig_sessions(wallets.account.clone());
    assert!(sessions.await.unwrap().is_empty());

    let raw = update(0, &|_| {});
    let session = wallets.import(&raw).await.unwrap();
    wallets.sign(&session, 0).await.unwrap();
    let joined = wallets.import(&raw).await.unwrap();
    assert_eq!((&joined.id, joined.signed_weight), (&session.id, 1));

    node.lock().unwrap().account["active_permission"][0]["operations"] = json!(with_update);
    let session = wallets.import(&update(2, &|_| {})).await.unwrap();
    assert_eq!(session.signers.len(), 2);
    assert!(
        warnings(&session)
            .contains(&"active (2): its signers can also change the account's permissions.".into())
    );
}
