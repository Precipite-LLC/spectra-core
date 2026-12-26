//! A Safe's sessions through the service, against a loopback Sepolia node
//! that answers for an official 1.4.1 proxy whose owners are
//! `safe-multisig.json`'s. The node is read again before each signature and
//! execution; what it says is changed between them.

use super::*;
use crate::derivation::import::{WalletImportCommit, WalletImportKind, WalletImportRequest};
use crate::secrets::backends::InMemorySecretStore;
use crate::send::stages::FeeBound;
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

const CHAIN: Chain = Chain::EthereumSepolia;
/// The 1.4.1 factory's proxy, its singleton in slot 0.
const PROXY: &str = "0x608060405273ffffffffffffffffffffffffffffffffffffffff600054167fa619486e0000000000000000000000000000000000000000000000000000000060003514156050578060005260206000f35b3660008037600080366000845af43d6000803e60008114156070573d6000fd5b3d6000f3fea264697066735822122003d1488ee65e08fa41e58e888a9865554c535f2c77126a82cb4c0f917f31441364736f6c63430007060033";
const SINGLETON: &str = "41675c099f32341bf84bfc5382af534df5c7461a";
/// Safe's 1.4.1 factory.
const FACTORY: &str = "0x4e1dcf7ad4e460cfd30791ccc4f9c8a4f820ec67";
const GUARD_SLOT: &str = "0x4a204f620c8c5ccdca3fd54d003badd85ba500436a431f0cbda4f558c93c34c8";

fn fixture() -> serde_json::Value {
    serde_json::from_str(include_str!("../../../tests/fixtures/safe-multisig.json")).unwrap()
}

fn contracts() -> serde_json::Value {
    serde_json::from_str(include_str!("../../../tests/fixtures/safe-contracts.json")).unwrap()
}

/// What the node says of the Safe, of the contracts beside it and of what
/// they answer, the transactions sent to it, and which were mined and
/// whether they succeeded, by hash.
#[derive(Clone)]
struct Safe {
    chain: Chain,
    mined: HashMap<String, bool>,
    owners: Vec<String>,
    threshold: u64,
    nonce: u64,
    module: Option<String>,
    guard: Option<String>,
    /// Other contracts' code, by lowercase address.
    codes: HashMap<String, String>,
    /// The Safe's balance of [`TOKEN`], and that token's decimals.
    tokens: u64,
    places: u64,
    /// What the token answers the Safe's transfer, `None` to revert.
    takes: Option<String>,
    /// The address Safe's factory answers, `None` to revert.
    deploys: Option<String>,
    sent: Vec<String>,
}

type Node = Arc<std::sync::Mutex<Safe>>;

fn word(value: u64) -> String {
    format!("{value:064x}")
}

fn address_word(address: &str) -> String {
    format!(
        "{:0>64}",
        address.trim_start_matches("0x").to_ascii_lowercase()
    )
}

/// What a contract other than the Safe answers `call`, `None` where it
/// reverts: the token, and Safe's factory.
fn answered(safe: &Safe, address: &str, call: &serde_json::Value) -> Option<String> {
    let data = call["data"].as_str()?;
    let to = call["to"].as_str()?.to_ascii_lowercase();
    if to == FACTORY && data.starts_with("0x1688f0b9") {
        return Some(format!("0x{}", address_word(safe.deploys.as_ref()?)));
    }
    if to != TOKEN {
        return None;
    }
    let from_safe = call["from"]
        .as_str()
        .is_some_and(|from| from.eq_ignore_ascii_case(address));
    match &data[2..10] {
        "313ce567" => Some(format!("0x{}", word(safe.places))),
        "95d89b41" => Some(format!(
            "0x{}{}{:0<64}",
            word(32),
            word(4),
            hex::encode("USDC")
        )),
        "70a08231" if data.ends_with(&address_word(address)) => {
            Some(format!("0x{}", word(safe.tokens)))
        }
        "a9059cbb" if from_safe => safe.takes.clone(),
        _ => None,
    }
}

/// One JSON-RPC call answered from `safe`.
fn answer(safe: &mut Safe, address: &str, call: &serde_json::Value) -> serde_json::Value {
    let params = &call["params"];
    let to_safe = |value: &serde_json::Value| {
        value
            .as_str()
            .is_some_and(|value| value.eq_ignore_ascii_case(address))
    };
    let result = match call["method"].as_str().unwrap_or_default() {
        "eth_chainId" => json!(format!("0x{:x}", safe.chain.evm_chain_id().unwrap())),
        // Each owner has sent as many as were mined, after its first four.
        "eth_getTransactionCount" => json!(format!("0x{:x}", 4 + safe.mined.len())),
        "eth_estimateGas" => json!("0x186a0"),
        "eth_feeHistory" => json!({"baseFeePerGas": ["0x3b9aca00"], "reward": [["0x77359400"]]}),
        "eth_blockNumber" => json!("0x100"),
        "eth_getTransactionReceipt" => match safe.mined.get(params[0].as_str().unwrap()) {
            Some(succeeded) => json!({"blockNumber": "0x50", "gasUsed": "0x186a0",
                "status": if *succeeded { "0x1" } else { "0x0" }, "effectiveGasPrice": "0x3b9aca00"}),
            None => serde_json::Value::Null,
        },
        "eth_getBalance" => json!(format!("0x{:x}", 10u128 * 10u128.pow(18))),
        "eth_getCode" if to_safe(&params[0]) => json!(PROXY),
        "eth_getCode" => {
            let address = params[0].as_str().unwrap().to_ascii_lowercase();
            json!(safe.codes.get(&address).map_or("0x", String::as_str))
        }
        "eth_getStorageAt" if to_safe(&params[0]) => {
            let slot = params[1].as_str().unwrap_or_default();
            json!(match (slot, &safe.guard) {
                ("0x0", _) => format!("0x{}", address_word(SINGLETON)),
                (GUARD_SLOT, Some(guard)) => format!("0x{}", address_word(guard)),
                _ => format!("0x{}", word(0)),
            })
        }
        "eth_call" if to_safe(&params[0]["to"]) => {
            let data = params[0]["data"].as_str().unwrap_or_default();
            json!(match &data[2..10] {
                "a0e67e2b" => format!(
                    "0x{}{}{}",
                    word(32),
                    word(safe.owners.len() as u64),
                    safe.owners
                        .iter()
                        .map(|o| address_word(o))
                        .collect::<String>()
                ),
                "e75235b8" => format!("0x{}", word(safe.threshold)),
                "affed0e0" => format!("0x{}", word(safe.nonce)),
                "ffa1ad74" => format!("0x{}{}{:0<64}", word(32), word(5), hex::encode("1.4.1")),
                "cc2f8452" => format!(
                    "0x{}{}{}{}",
                    word(64),
                    word(1),
                    word(safe.module.iter().count() as u64),
                    safe.module
                        .iter()
                        .map(|m| address_word(m))
                        .collect::<String>()
                ),
                other => panic!("unexpected Safe call {other}"),
            })
        }
        "eth_call" => match answered(safe, address, &params[0]) {
            Some(answer) => json!(answer),
            None => {
                return json!({"jsonrpc": "2.0", "id": call["id"],
                    "error": {"code": 3, "message": "execution reverted"}});
            }
        },
        "eth_sendRawTransaction" => {
            let raw = params[0].as_str().unwrap();
            safe.sent.push(raw.to_string());
            let raw = hex::decode(&raw[2..]).unwrap();
            json!(format!(
                "0x{}",
                hex::encode(crate::derivation::evm::keccak256(&raw))
            ))
        }
        _ => {
            return json!({"jsonrpc": "2.0", "id": call["id"],
                "error": {"code": -32601, "message": "not answered here"}});
        }
    };
    json!({"jsonrpc": "2.0", "id": call["id"], "result": result})
}

async fn node(safe: Safe) -> (MockServer, Node) {
    let node = Arc::new(std::sync::Mutex::new(safe));
    let address = fixture()["safe"].as_str().unwrap().to_string();
    let server = MockServer::start().await;
    let answering = node.clone();
    Mock::given(any())
        .respond_with(move |request: &Request| {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let mut safe = answering.lock().unwrap();
            ResponseTemplate::new(200).set_body_json(match body.as_array() {
                Some(calls) => json!(
                    calls
                        .iter()
                        .map(|call| answer(&mut safe, &address, call))
                        .collect::<Vec<_>>()
                ),
                None => answer(&mut safe, &address, &body),
            })
        })
        .mount(&server)
        .await;
    (server, node)
}

/// The canonical Safe 1.4.1 contracts a network has, by address.
fn official_codes() -> HashMap<String, String> {
    contracts()
        .as_object()
        .unwrap()
        .values()
        .filter_map(|contract| {
            Some((
                contract["address"].as_str()?.to_ascii_lowercase(),
                contract["code"].as_str()?.to_string(),
            ))
        })
        .collect()
}

/// The fixture's Safe as the network holds it: three owners, two of whom
/// sign, at nonce 7.
fn safe() -> Safe {
    Safe {
        chain: CHAIN,
        mined: HashMap::new(),
        owners: fixture()["owners"]
            .as_array()
            .unwrap()
            .iter()
            .map(|owner| owner["address"].as_str().unwrap().to_ascii_lowercase())
            .collect(),
        threshold: 2,
        nonce: 7,
        module: None,
        guard: None,
        codes: official_codes(),
        tokens: 0,
        places: 6,
        takes: Some(format!("0x{}", word(1))),
        deploys: fixture()["deployments"][0]["address"]
            .as_str()
            .map(str::to_string),
        sent: Vec::new(),
    }
}

fn commit(chain: Chain, name: &str, kind: WalletImportKind) -> WalletImportCommit {
    WalletImportCommit {
        password: None,
        request: WalletImportRequest {
            wallet_name: name.into(),
            chain,
            kind,
        },
        derivation_path: None,
        derivation_overrides: Default::default(),
        seed_phrase: None,
        private_key: None,
        restore_height: None,
        named_account: None,
        ton_wallet_version: None,
        upgrade_wallet_id: None,
        created: false,
    }
}

/// The wallets of one data directory: the Safe watched, owners 0 and 1,
/// and a key that is no owner.
struct Wallets {
    service: Arc<WalletService>,
    safe: String,
    owners: [String; 2],
    outsider: String,
    _database: crate::test_support::TempPath,
}

async fn wallets(server: &MockServer) -> Wallets {
    wallets_on(server, CHAIN).await
}

async fn wallets_on(server: &MockServer, chain: Chain) -> Wallets {
    let service = WalletService::serving(vec![ChainEndpoints {
        capabilities: EndpointCapability::ALL.to_vec(),
        chain_id: chain,
        endpoints: vec![server.uri()],
    }])
    .unwrap();
    service.set_secret_store(Arc::new(InMemorySecretStore::new()));
    let database = crate::test_support::temp_path("multisig-safe.sqlite");
    service
        .opened(database.to_string_lossy().into_owned())
        .await
        .unwrap();
    let fixture = fixture();
    let import = |commit: WalletImportCommit| {
        let service = service.clone();
        async move {
            service
                .import_wallets(commit)
                .await
                .unwrap()
                .wallets
                .remove(0)
                .id
        }
    };
    let key = |name: &str, key: &str| {
        let mut commit = commit(chain, name, WalletImportKind::PrivateKey);
        commit.private_key = Some(key.trim_start_matches("0x").into());
        commit
    };
    let owner = |index: usize| fixture["owners"][index]["private_key"].as_str().unwrap();
    Wallets {
        safe: import(commit(
            chain,
            "Safe",
            WalletImportKind::WatchAddresses {
                addresses: vec![fixture["safe"].as_str().unwrap().into()],
            },
        ))
        .await,
        owners: [
            import(key("Owner0", owner(0))).await,
            import(key("Owner1", owner(1))).await,
        ],
        outsider: import(key("Outsider", &"42".repeat(32))).await,
        service,
        _database: database,
    }
}

impl Wallets {
    async fn create(&self) -> MultisigSession {
        self.create_paying("0.01").await
    }

    /// A session paying `amount`, signed by the threshold's owners.
    async fn complete(&self, amount: &str) -> MultisigSession {
        let session = self.create_paying(amount).await;
        self.sign(&session, &self.owners[0]).await.unwrap();
        self.sign(&session, &self.owners[1]).await.unwrap()
    }

    async fn create_paying(&self, amount: &str) -> MultisigSession {
        self.pay(None, amount).await.unwrap()
    }

    /// A session paying the fixture's recipient `amount` of `asset`.
    async fn pay(&self, asset: Option<&str>, amount: &str) -> Result<MultisigSession, String> {
        self.service
            .create_multisig(
                self.safe.clone(),
                MultisigSpend {
                    asset: asset.map(str::to_string),
                    to_address: fixture()["transactions"][0]["to"].as_str().unwrap().into(),
                    amount: amount.into(),
                    fee_rate: None,
                    expires_in_secs: None,
                    memo: None,
                },
            )
            .await
            .map_err(|error| error.to_string())
    }

    /// A session making `owners` and `threshold` the Safe's.
    async fn change(&self, owners: &[String], threshold: u64) -> Result<MultisigSession, String> {
        self.change_named(None, owners, threshold).await
    }

    async fn change_named(
        &self,
        permission: Option<&str>,
        owners: &[String],
        threshold: u64,
    ) -> Result<MultisigSession, String> {
        self.service
            .create_multisig_signer_change(
                self.safe.clone(),
                MultisigSignerChange {
                    permission: permission.map(str::to_string),
                    signers: owners
                        .iter()
                        .map(|owner| MultisigSignerWeight {
                            signer: owner.clone(),
                            weight: 1,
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

    async fn deploy(
        &self,
        deployer: &str,
        owners: &[String],
        threshold: u64,
    ) -> Result<SendArtifact, String> {
        self.service
            .build_safe_deployment(deployer.into(), owners.to_vec(), threshold)
            .await
            .map_err(|error| error.to_string())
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

    async fn build(
        &self,
        session: &MultisigSession,
        executor: &str,
    ) -> Result<SendArtifact, String> {
        self.service
            .build_safe_execution(session.id.clone(), executor.into())
            .await
            .map_err(|error| error.to_string())
    }

    async fn sign_execution(&self, built: &SendArtifact) -> Result<SendArtifact, String> {
        self.service
            .sign_send(built.id.clone(), built.review_digest.clone(), None, None)
            .await
            .map_err(|error| error.to_string())
    }

    async fn broadcast(&self, signed: &SendArtifact) -> Result<SendArtifact, String> {
        let endpoints = self
            .service
            .send_endpoints(signed.id.clone())
            .await
            .unwrap();
        self.service
            .broadcast_send(signed.id.clone(), endpoints)
            .await
            .map_err(|error| error.to_string())
    }

    /// `session` built, signed and broadcast as `executor`'s transaction.
    async fn execute(&self, session: &MultisigSession, executor: &str) -> SendArtifact {
        let built = self.build(session, executor).await.unwrap();
        let signed = self.sign_execution(&built).await.unwrap();
        self.broadcast(&signed).await.unwrap()
    }

    async fn session(&self, session: &MultisigSession) -> MultisigSession {
        self.service
            .multisig_session(session.id.clone())
            .await
            .unwrap()
    }

    async fn signed_by(&self, session: &MultisigSession) -> usize {
        self.service
            .multisig_session(session.id.clone())
            .await
            .unwrap()
            .signers
            .iter()
            .filter(|signer| signer.signed)
            .count()
    }
}

/// An enabled module can move the Safe's funds and a guard can block its
/// transactions, neither needing its owners: the account names each, read
/// from the network, and names nothing when there is neither.
#[tokio::test]
async fn a_safes_modules_and_guard_are_warned_of() {
    let module = format!("0x{}", "77".repeat(20));
    let guard = format!("0x{}", "88".repeat(20));
    let (server, node) = node(Safe {
        module: Some(module.clone()),
        guard: Some(guard.clone()),
        ..safe()
    })
    .await;
    let wallets = wallets(&server).await;
    let warnings: Vec<String> = wallets
        .service
        .multisig_account(wallets.safe.clone())
        .await
        .unwrap()
        .warnings
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        warnings,
        [
            format!("Module {module} can move this Safe's funds without its owners' signatures."),
            format!("Guard {guard} checks every transaction and can block it."),
        ]
    );
    {
        let mut safe = node.lock().unwrap();
        safe.module = None;
        safe.guard = None;
    }
    let account = wallets
        .service
        .multisig_account(wallets.safe.clone())
        .await
        .unwrap();
    assert!(account.warnings.is_empty(), "{:?}", account.warnings);
}

/// The account names, of the owners the network lists, those whose keys a
/// wallet on this device holds: those wallets may sign.
#[tokio::test]
async fn the_account_names_the_owner_wallets_this_device_holds() {
    let (server, _) = node(safe()).await;
    let wallets = wallets(&server).await;
    let account = wallets
        .service
        .multisig_account(wallets.safe.clone())
        .await
        .unwrap();
    let named: Vec<(String, Option<String>)> = account.permissions[0]
        .signers
        .iter()
        .map(|signer| (signer.signer.clone(), signer.wallet_id.clone()))
        .collect();
    let owners = safe().owners;
    assert_eq!(
        named,
        [
            (owners[0].clone(), Some(wallets.owners[0].clone())),
            (owners[1].clone(), Some(wallets.owners[1].clone())),
            (owners[2].clone(), None),
        ]
    );
    let mut signers = wallets.owners.to_vec();
    signers.sort();
    assert_eq!(account.signer_wallet_ids, signers);
}

/// A Safe transaction is executed only once it carries the threshold's
/// signatures, and only by a wallet that is one of the Safe's owners, who
/// pays the gas; refused, nothing is sent.
#[tokio::test]
async fn execution_is_refused_short_of_the_threshold_and_to_a_wallet_that_is_no_owner() {
    let (server, node) = node(safe()).await;
    let wallets = wallets(&server).await;
    let session = wallets.create().await;
    wallets.sign(&session, &wallets.owners[0]).await.unwrap();
    let short = wallets.build(&session, &wallets.owners[0]).await;
    assert_eq!(
        short.unwrap_err(),
        "The session does not yet carry enough owners' signatures."
    );
    assert!(
        wallets
            .sign(&session, &wallets.owners[1])
            .await
            .unwrap()
            .complete
    );
    let outsider = wallets.build(&session, &wallets.outsider).await;
    assert_eq!(
        outsider.unwrap_err(),
        "Outsider is not one of the Safe's owners."
    );
    let as_it_is = wallets.service.submit_multisig(session.id.clone()).await;
    assert_eq!(
        as_it_is.unwrap_err().to_string(),
        "One of the Safe's owners executes this in a transaction of its own; build the execution and review its fee."
    );
    assert!(node.lock().unwrap().sent.is_empty());
    assert!(wallets.service.list_sends().await.unwrap().is_empty());
    assert_eq!(wallets.session(&session).await.submitted_txid, None);
}

/// A session is built under the owners and threshold the Safe had then: an
/// owner signing after either changed is refused, and so is an execution,
/// and neither leaves a mark.
#[tokio::test]
async fn a_session_is_refused_once_the_safes_owners_or_threshold_change() {
    let (server, node) = node(safe()).await;
    let wallets = wallets(&server).await;
    let session = wallets.create().await;
    wallets.sign(&session, &wallets.owners[0]).await.unwrap();
    node.lock().unwrap().threshold = 3;
    assert_eq!(
        wallets.sign(&session, &wallets.owners[1]).await,
        Err("The Safe's threshold changed since this session was built; build it again.".into())
    );
    assert_eq!(wallets.signed_by(&session).await, 1);

    node.lock().unwrap().threshold = 2;
    assert!(
        wallets
            .sign(&session, &wallets.owners[1])
            .await
            .unwrap()
            .complete
    );
    node.lock().unwrap().owners[2] = format!("0x{}", "99".repeat(20));
    assert_eq!(
        wallets
            .build(&session, &wallets.owners[0])
            .await
            .unwrap_err(),
        "The Safe's owners changed since this session was built; build it again."
    );
    assert!(node.lock().unwrap().sent.is_empty());
}

/// Two nodes must describe the Safe alike before an owner signs for it: not
/// while one of them is a transaction behind. (The first to answer decided.)
#[tokio::test]
async fn a_safe_two_nodes_describe_differently_is_not_signed_for() {
    let (server, _state) = node(safe()).await;
    let (other, behind) = node(Safe { nonce: 6, ..safe() }).await;
    let wallets = wallets(&server).await;
    let session = wallets.create().await;
    wallets
        .service
        .serve(vec![ChainEndpoints {
            capabilities: EndpointCapability::ALL.to_vec(),
            chain_id: CHAIN,
            endpoints: vec![server.uri(), other.uri()],
        }])
        .await
        .unwrap();
    let refused = wallets
        .sign(&session, &wallets.owners[0])
        .await
        .unwrap_err();
    assert!(refused.contains("servers disagree"), "{refused}");
    assert_eq!(wallets.signed_by(&session).await, 0);
    behind.lock().unwrap().nonce = 7;
    wallets.sign(&session, &wallets.owners[0]).await.unwrap();
}

/// An execution is its owner's own send: its review states the most its gas
/// costs, it is what protocol-kit would send, its nonce is held from the
/// next send, and it is followed to its end. The session it executes is
/// submitted while it is on its way, its nonce and coins held, and can be
/// executed again once it failed, but not once it succeeded.
#[tokio::test]
async fn an_execution_is_reviewed_and_followed_as_its_owners_send() {
    use crate::store::wallet_domain::TransactionStatus as Status;
    let (server, node) = node(safe()).await;
    let wallets = wallets(&server).await;
    let owner = &wallets.owners[0];
    let session = wallets.complete("0.01").await;
    let built = wallets.build(&session, owner).await.unwrap();
    let address = fixture()["safe"].as_str().unwrap().to_ascii_lowercase();
    assert_eq!(
        (
            &built.wallet_id,
            built.recipient.as_str(),
            built.amount.as_str()
        ),
        (owner, address.as_str(), "0")
    );
    assert_eq!(built.sender, safe().owners[0]);
    let stored = wallets
        .service
        .load_send_artifact(built.id.clone())
        .await
        .unwrap();
    let PreparedPayload::Evm(prepared) = &stored.prepared else {
        panic!("{built:?}");
    };
    // The most it can cost, in the owner's coin.
    let fee = built.review.network_fee.as_ref().unwrap();
    assert_eq!(fee.bound, FeeBound::AtMost);
    assert_eq!(
        fee.amount,
        crate::amount::decimal::from_units(prepared.maximum_fee_wei().unwrap(), 18)
    );
    assert_ne!(fee.amount, "0");
    let transaction = &fixture()["transactions"][0];
    let chain = &transaction["chains"][0];
    assert_eq!(
        format!("0x{}", hex::encode(&prepared.data)),
        chain["exec_transaction_p0_p1"].as_str().unwrap()
    );
    assert_eq!(
        built.operation,
        Some(WalletOperation::ExecuteSafe {
            session_id: session.id.clone(),
            safe: address,
            transaction: chain["safe_tx_hash"].as_str().unwrap().into(),
            nonce: 7,
            changes_signers: false,
        })
    );

    // Signed, it holds its nonce; not yet sent, it executes nothing.
    let signed = wallets.sign_execution(&built).await.unwrap();
    let next = || wallets.service.next_send_nonce(CHAIN, &built.sender);
    assert_eq!((prepared.nonce, next().await.unwrap()), (4, 5));
    assert_eq!(wallets.session(&session).await.submitted_txid, None);
    let sent = wallets.broadcast(&signed).await.unwrap();
    assert_eq!(node.lock().unwrap().sent.len(), 1);
    let shown = wallets.session(&session).await;
    assert_eq!(shown.submitted_txid, sent.transaction_hash);
    assert!(!shown.takes_signatures);
    let already = "This session was already submitted.";
    assert_eq!(wallets.build(&session, owner).await.unwrap_err(), already);
    // The next session is not built at its nonce, or on its coins.
    assert_eq!(wallets.create().await.sequence.as_deref(), Some("8"));
    let short = wallets.pay(None, "9.99").await.unwrap_err();
    assert!(short.contains("Insufficient funds"), "{short}");

    // The Safe reverts where the call it makes fails: a failed transaction,
    // after which the Safe can be asked again.
    let poll = |sent: &SendArtifact, succeeded: bool| {
        let (service, node) = (wallets.service.clone(), node.clone());
        let (id, hash) = (sent.id.clone(), sent.transaction_hash.clone().unwrap());
        async move {
            node.lock().unwrap().mined.insert(hash, succeeded);
            service.status_trackers.write().await.clear();
            service.poll_pending_transactions(CHAIN).await.unwrap();
            service.history_record(&id).await.unwrap().unwrap().status
        }
    };
    assert_eq!(poll(&sent, false).await, Status::Failed);
    let shown = wallets.session(&session).await;
    assert!(shown.submitted_txid.is_none() && shown.complete);
    let again = wallets.execute(&session, &wallets.owners[1]).await;
    assert_eq!(poll(&again, true).await, Status::Confirmed);
    assert_eq!(
        wallets.session(&session).await.submitted_txid,
        again.transaction_hash
    );
    assert_eq!(wallets.build(&session, owner).await.unwrap_err(), already);
}

/// The Safe is read again before an execution is signed and before it is
/// broadcast: other owners, another threshold, a nonce used or not yet
/// next, or another owner's execution on its way refuses it, naming which.
#[tokio::test]
async fn an_execution_the_safe_would_no_longer_run_is_neither_signed_nor_sent() {
    let (server, node) = node(safe()).await;
    let wallets = wallets(&server).await;
    let session = wallets.complete("0.01").await;
    let built = wallets.build(&session, &wallets.owners[0]).await.unwrap();
    let changes: [(fn(&mut Safe), &str); 4] = [
        (
            |safe| safe.owners[2] = format!("0x{}", "99".repeat(20)),
            "The Safe's owners changed since this session was built; build it again.",
        ),
        (
            |safe| safe.threshold = 1,
            "The Safe's threshold changed since this session was built; build it again.",
        ),
        (
            |safe| safe.nonce = 8,
            "This Safe transaction's nonce was already used.",
        ),
        (
            |safe| safe.nonce = 6,
            "The Safe runs nonce 6 next; execute its earlier transactions first.",
        ),
    ];
    let now = |change: fn(&mut Safe)| {
        let mut held = node.lock().unwrap();
        let sent = held.sent.clone();
        *held = Safe { sent, ..safe() };
        change(&mut held);
    };
    for (change, refusal) in changes {
        now(change);
        assert_eq!(wallets.sign_execution(&built).await.unwrap_err(), refusal);
    }
    now(|_| {});
    let signed = wallets.sign_execution(&built).await.unwrap();
    for (change, refusal) in changes {
        now(change);
        assert_eq!(wallets.broadcast(&signed).await.unwrap_err(), refusal);
    }
    now(|_| {});
    let other = wallets.build(&session, &wallets.owners[1]).await.unwrap();
    let other = wallets.sign_execution(&other).await.unwrap();
    wallets.broadcast(&other).await.unwrap();
    assert_eq!(
        wallets.broadcast(&signed).await.unwrap_err(),
        "This session was already submitted."
    );
    assert_eq!(node.lock().unwrap().sent.len(), 1);
}

/// An execution is held to the one transaction it names: a call with
/// another recipient or amount, one that pays a gas refund, or one with
/// value of its own is not it, however the artifact is digested.
#[tokio::test]
async fn an_execution_altered_from_the_transaction_it_names_is_refused() {
    let (server, _) = node(safe()).await;
    let wallets = wallets(&server).await;
    let session = wallets.complete("0.01").await;
    let built = wallets.build(&session, &wallets.owners[0]).await.unwrap();
    let stored = wallets
        .service
        .load_send_artifact(built.id.clone())
        .await
        .unwrap();
    stored.validate().unwrap();
    // `to`, `value`, `gasPrice` and `refundReceiver`, each its word's last
    // byte, after the selector.
    let alter = |word: usize| {
        move |prepared: &mut crate::send::evm::PreparedEvmTransaction| {
            prepared.data[4 + word * 32 + 31] ^= 1;
        }
    };
    type Alter = Box<dyn Fn(&mut crate::send::evm::PreparedEvmTransaction)>;
    let alterations: [Alter; 6] = [
        Box::new(alter(0)),
        Box::new(alter(1)),
        Box::new(alter(6)),
        Box::new(alter(8)),
        Box::new(|prepared| prepared.value_wei = 1),
        Box::new(|prepared| prepared.to = SPENDER.into()),
    ];
    for (index, alteration) in alterations.iter().enumerate() {
        let mut altered = stored.clone();
        let PreparedPayload::Evm(prepared) = &mut altered.prepared else {
            panic!("{built:?}");
        };
        alteration(prepared);
        altered.view.review_digest = altered.digest().unwrap();
        assert!(altered.validate().is_err(), "{index}");
    }
}

/// An execution is replaced as any EVM send is: not sped up, since it does
/// more than pay, and cancelled at its nonce, after which the session can
/// be executed again.
#[tokio::test]
async fn an_execution_is_cancelled_and_not_sped_up() {
    let (server, _) = node(safe()).await;
    let wallets = wallets(&server).await;
    let owner = &wallets.owners[0];
    let mut wallet = wallets.service.stored_wallet(owner).await.unwrap();
    let mut coin = CHAIN.native_holding_template();
    coin.amount = "10".into();
    wallet.holdings = vec![coin];
    wallets.service.upsert_wallet(wallet).await.unwrap();
    let session = wallets.complete("0.01").await;
    let sent = wallets.execute(&session, owner).await;
    let service = &wallets.service;
    let refusal = service
        .replacement_draft(sent.id.clone(), false)
        .await
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("cancel it instead"), "{refusal}");
    let draft = service
        .replacement_draft(sent.id.clone(), true)
        .await
        .unwrap();
    assert_eq!((draft.nonce, draft.amount.as_str()), (4, "0"));
    let mut request = coin_request(owner, CHAIN, draft.destination);
    request.amount_str = draft.amount;
    request.evm_overrides = Some(crate::send::ethereum::EvmSendOverridesInput {
        nonce: Some(draft.nonce),
        custom_fees: Some(crate::send::ethereum::EvmCustomFeeConfiguration {
            max_fee_per_gas_gwei: draft.max_fee_gwei,
            max_priority_fee_per_gas_gwei: draft.priority_fee_gwei,
        }),
        ..Default::default()
    });
    let cancel = service.build_send(request).await.unwrap();
    let cancel = wallets.sign_execution(&cancel).await.unwrap();
    wallets.broadcast(&cancel).await.unwrap();
    let record = service.history_record(&sent.id).await.unwrap().unwrap();
    assert_eq!(
        record.status,
        crate::store::wallet_domain::TransactionStatus::Failed
    );
    assert_eq!(wallets.session(&session).await.submitted_txid, None);
    // One never sent is discarded, and its nonce is free again.
    let built = wallets.build(&session, owner).await.unwrap();
    let signed = wallets.sign_execution(&built).await.unwrap();
    let next = || service.next_send_nonce(CHAIN, &built.sender);
    assert_eq!(next().await.unwrap(), 6);
    service.discard_send(signed.id).await.unwrap();
    assert_eq!(next().await.unwrap(), 5);
}

/// The fee the executing owner pays is weighed against what the Safe pays,
/// by the rule of a single-key send: its own transaction sends nothing.
#[tokio::test]
async fn an_execution_warns_of_a_fee_out_of_proportion_to_what_the_safe_pays() {
    let chain = Chain::Ethereum;
    let (server, _) = node(Safe { chain, ..safe() }).await;
    let wallets = wallets_on(&server, chain).await;
    let session = wallets.complete("0.0001").await;
    let built = wallets.build(&session, &wallets.owners[0]).await.unwrap();
    let fee = &built.review.network_fee.as_ref().unwrap().amount;
    let [
        ReviewWarning::HighFee {
            fee: stated,
            amount,
            symbol,
            ..
        },
    ] = built.review.warnings.as_slice()
    else {
        panic!("{:?}", built.review.warnings);
    };
    assert_eq!(
        (stated, amount.as_str(), symbol.as_str()),
        (fee, "0.0001", "ETH")
    );
    wallets
        .service
        .discard_multisig(session.id.clone())
        .await
        .unwrap();
    let session = wallets.complete("1").await;
    let built = wallets.build(&session, &wallets.owners[0]).await.unwrap();
    assert!(
        built.review.warnings.is_empty(),
        "{:?}",
        built.review.warnings
    );
}

/// What a Safe pays in a token is named by the token, though the transaction
/// executing it is its owner's, in the network's coin. A token the wallet's
/// list lacks has no amount or price to compare, and names nothing else.
#[tokio::test]
async fn an_execution_paying_a_token_warns_in_that_token() {
    let chain = Chain::Ethereum;
    let (server, _) = node(Safe { chain, ..safe() }).await;
    let wallets = wallets_on(&server, chain).await;
    let usdc = {
        let mut state = wallets.service.wallet_state.write().await;
        let usdc = state
            .token_preferences
            .iter()
            .map(|entry| entry.token.clone())
            .find(|token| token.chain_id == chain && token.symbol == "USDC")
            .unwrap();
        let coin = chain.native_holding_template().deployment_id();
        state.quotes.prices.insert(coin, 100_000.0);
        let token = usdc.holding_template().deployment_id();
        state.quotes.prices.insert(token, 1.0);
        usdc
    };
    assert_eq!(usdc.decimals, 6);
    for (contract, warned) in [(usdc.contract.as_str(), true), (UNLISTED, false)] {
        let paid = [address_word(SPENDER), word(5_000_000)];
        let data = call("transfer(address,uint256)", &paid);
        let session = wallets.import_call(contract, data).await;
        for owner in &wallets.owners {
            wallets.sign(&session, owner).await.unwrap();
        }
        let built = wallets.build(&session, &wallets.owners[0]).await.unwrap();
        assert_eq!((built.symbol.as_str(), built.amount.as_str()), ("ETH", "0"));
        let named: Vec<_> = built
            .review
            .warnings
            .iter()
            .map(|warning| match warning {
                ReviewWarning::HighFee { amount, symbol, .. } => (amount.as_str(), symbol.as_str()),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(named, [("5", "USDC")][..usize::from(warned)], "{contract}");
        wallets.service.discard_multisig(session.id).await.unwrap();
    }
}

/// The executions of Safe transactions are found by what their rows store:
/// each field the query reads is the one a stored send writes. One whose row
/// no longer decodes still counts, or its transaction would be sent twice.
#[tokio::test]
async fn an_execution_is_found_by_what_its_row_stores() {
    let (server, _) = node(safe()).await;
    let wallets = wallets(&server).await;
    let owner = &wallets.owners[0];
    let session = wallets.complete("0.01").await;
    let db = wallets.service.bound_database().await.unwrap();
    let found = || crate::wallet_db::safe_executions(&db).unwrap();
    let built = wallets.build(&session, owner).await.unwrap();
    let signed = wallets.sign_execution(&built).await.unwrap();
    assert_eq!(found(), []);
    let sent = wallets.broadcast(&signed).await.unwrap();
    let hash = sent.transaction_hash.unwrap();
    let execution = crate::wallet_db::SafeExecution {
        id: sent.id.clone(),
        executed: session.transaction_id.clone(),
        hash: hash.clone(),
    };
    assert_eq!(found(), [execution]);

    let raw = rusqlite::Connection::open(&*wallets._database).unwrap();
    let changed = raw
        .execute(
            "UPDATE send_artifacts SET payload = json_remove(payload, '$.prepared')",
            [],
        )
        .unwrap();
    assert_eq!(changed, 1);
    assert!(crate::wallet_db::send_list(&db).unwrap().is_empty());
    assert_eq!(found().len(), 1);
    assert_eq!(wallets.session(&session).await.submitted_txid, Some(hash));
    assert_eq!(
        wallets.build(&session, owner).await.unwrap_err(),
        "This session was already submitted."
    );
}

/// What another owner proposes is held to the rule a send of this wallet's
/// own is: coin or a token to an address no one holds, and a token to its
/// own contract, is refused on import, and before a key signs it should a
/// session hold it.
#[tokio::test]
async fn an_imported_payment_that_would_be_lost_is_refused() {
    let (server, _) = node(safe()).await;
    let wallets = wallets(&server).await;
    let zero = "0x0000000000000000000000000000000000000000";
    let no_one = "The recipient's address belongs to no one: what is sent to it is destroyed.";
    let token = "The recipient is the token's own address, which cannot send the token back.";
    let transfer = |to: &str| call("transfer(address,uint256)", &[address_word(to), word(5)]);
    let kept = wallets.create().await;
    for (to, value, data, why) in [
        (zero, 5, Vec::new(), no_one),
        (TOKEN, 0, transfer(zero), no_one),
        (TOKEN, 0, transfer(TOKEN), token),
    ] {
        let proposed = wallets.proposed(to, value, data).await;
        assert_eq!(wallets.import(&proposed).await.unwrap_err(), why);

        let mut stored = wallets.service.multisig_load(&kept.id).await.unwrap();
        let SessionBody::Safe(session) = &mut stored.body else {
            panic!("a Safe's session");
        };
        session.data = proposed;
        wallets.service.multisig_save(&stored).await.unwrap();
        let shown = wallets.session(&kept).await;
        assert_eq!(
            wallets.sign(&shown, &wallets.owners[0]).await.unwrap_err(),
            why
        );
        assert_eq!(wallets.signed_by(&kept).await, 0);
    }
    let sessions = wallets.service.multisig_sessions(wallets.safe.clone());
    assert_eq!(sessions.await.unwrap().len(), 1);
    // A payment to the Safe itself is no call to it, and is not built.
    let itself = MultisigSpend {
        asset: None,
        to_address: fixture()["safe"].as_str().unwrap().into(),
        amount: "0.01".into(),
        fee_rate: None,
        expires_in_secs: None,
        memo: None,
    };
    let refused = wallets
        .service
        .create_multisig(wallets.safe.clone(), itself)
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(refused, "The recipient is this wallet's own address.");
}

/// A Safe transaction another owner hands over that calls the Safe itself
/// for anything but its owners and threshold, here `enableModule` naming a
/// stranger, is refused on import for what it does, and so is a change the
/// Safe would revert; neither leaves a session.
#[tokio::test]
async fn an_imported_call_to_the_safe_itself_it_should_not_make_is_refused() {
    let (server, _) = node(safe()).await;
    let wallets = wallets(&server).await;
    let address = fixture()["safe"].as_str().unwrap().to_string();
    let stranger = address_word(&"66".repeat(20));
    for (data, refusal) in [
        (
            call("enableModule(address)", std::slice::from_ref(&stranger)),
            "This enables a module, which could then move the Safe's funds without its owners' signatures; Spectra does not sign one.".to_string(),
        ),
        (
            call("addOwnerWithThreshold(address,uint256)", &[stranger, word(5)]),
            "A threshold of 5 is not one the Safe's 4 owners can meet, so the Safe would refuse this change.".to_string(),
        ),
    ] {
        let session = wallets.proposed(&address, 0, data).await;
        assert_eq!(wallets.import(&session).await.unwrap_err(), refusal);
    }
    let sessions = wallets.service.multisig_sessions(wallets.safe.clone());
    assert!(sessions.await.unwrap().is_empty());
}

/// A token payment is protocol-kit's `transfer` from the Safe, scaled by the
/// token's own decimals, and takes no more of the token than the Safe holds
/// beside what its other sessions still pay of it.
#[tokio::test]
async fn a_token_payment_is_a_transfer_the_safe_can_cover() {
    let (server, node) = node(Safe {
        nonce: 8,
        tokens: 2 * 1_234_567,
        ..safe()
    })
    .await;
    let wallets = wallets(&server).await;
    let first = wallets.pay(Some(TOKEN), "1.234567").await.unwrap();
    let vector = &fixture()["transactions"][1];
    assert_eq!(
        first.transaction_id,
        vector["chains"][0]["safe_tx_hash"].as_str().unwrap()
    );
    let [paid] = first.outputs.as_slice() else {
        panic!("{first:?}");
    };
    assert_eq!(
        (
            paid.address.as_str(),
            paid.asset.as_deref(),
            paid.amount.as_deref()
        ),
        (
            "0x000000000000000000000000000000000000dead",
            Some(TOKEN),
            Some("1.234567")
        )
    );
    assert!(first.change.is_none());

    // The first session still pays its half; the coin has nothing to do
    // with it.
    let short = wallets.pay(Some(TOKEN), "1.234568").await.unwrap_err();
    assert!(short.contains("Insufficient funds"), "{short}");
    wallets.create().await;
    let second = wallets.pay(Some(TOKEN), "1.234567").await.unwrap();
    assert_eq!(second.sequence.as_deref(), Some("10"));
    // Once the Safe ran it, what it paid has left the balance.
    {
        let mut safe = node.lock().unwrap();
        (safe.nonce, safe.tokens) = (9, 1_234_567);
    }
    let short = wallets.pay(Some(TOKEN), "0.000001").await.unwrap_err();
    assert!(short.contains("Insufficient funds"), "{short}");
}

/// A token the contract would not move is not paid: one that reverts the
/// Safe's transfer or answers it failed, one whose decimals are not those
/// the amount was scaled by, one the wallet does not track, one paid to its
/// own contract, and an amount finer than its unit. One that answers a
/// transfer with nothing is paid.
#[tokio::test]
async fn a_token_payment_the_token_would_refuse_is_not_built() {
    let (server, node) = node(Safe {
        tokens: 10_000_000,
        ..safe()
    })
    .await;
    let wallets = wallets(&server).await;
    let refuses =
        "The token contract refuses this transfer: sent, it would fail and still burn its fee.";
    for takes in [None, Some(format!("0x{}", word(0)))] {
        node.lock().unwrap().takes = takes;
        assert_eq!(wallets.pay(Some(TOKEN), "1").await.unwrap_err(), refuses);
    }
    {
        let mut safe = node.lock().unwrap();
        (safe.takes, safe.places) = (Some("0x".into()), 18);
    }
    let decimals = wallets.pay(Some(TOKEN), "1").await.unwrap_err();
    assert!(decimals.contains("decimals do not match"), "{decimals}");
    node.lock().unwrap().places = 6;
    let untracked = wallets.pay(Some(UNLISTED), "1").await.unwrap_err();
    assert!(untracked.contains("is not a token this wallet tracks"));
    assert_eq!(
        wallets.pay(Some(TOKEN), "0.0000001").await.unwrap_err(),
        "Invalid amount"
    );
    let to_token = MultisigSpend {
        asset: Some(TOKEN.into()),
        to_address: TOKEN.into(),
        amount: "1".into(),
        fee_rate: None,
        expires_in_secs: None,
        memo: None,
    };
    let lost = wallets
        .service
        .create_multisig(wallets.safe.clone(), to_token)
        .await
        .unwrap_err()
        .to_string();
    assert!(lost.contains("the token's own address"), "{lost}");
    let sessions = wallets.service.multisig_sessions(wallets.safe.clone());
    assert!(sessions.await.unwrap().is_empty());
    wallets.pay(Some(TOKEN), "1").await.unwrap();
}

/// The fixture's change `name`: the owners and threshold asked for, and the
/// vector.
fn owner_change(name: &str) -> (Vec<String>, u64, serde_json::Value) {
    let changes = fixture()["owner_changes"].clone();
    let vector = changes
        .as_array()
        .unwrap()
        .iter()
        .find(|vector| vector["name"] == name)
        .unwrap()
        .clone();
    (
        serde_json::from_value(vector["owners"].clone()).unwrap(),
        vector["threshold"].as_u64().unwrap(),
        vector,
    )
}

/// A change of owners is protocol-kit's transaction, reviewed as what it
/// leaves of the Safe's policy and paying nothing. The Safe's present owners
/// sign and execute it, in the history as a change of signers, and then a
/// session built beside it is refused, as the change warned.
#[tokio::test]
async fn a_change_of_owners_is_reviewed_and_ends_the_sessions_beside_it() {
    let (server, node) = node(safe()).await;
    let wallets = wallets(&server).await;
    let (owners, threshold, vector) = owner_change("add");
    let session = wallets
        .change_named(Some("Safe 1.4.1"), &owners, threshold)
        .await
        .unwrap();
    assert_eq!(
        session.transaction_id,
        vector["chains"][0]["safe_tx_hash"].as_str().unwrap()
    );
    assert!(session.outputs.is_empty());
    let change = session.change.as_ref().unwrap();
    let [permission] = change.permissions.as_slice() else {
        panic!("{change:?}");
    };
    assert_eq!(
        (
            permission.name.as_str(),
            permission.threshold_before,
            permission.threshold
        ),
        ("Safe 1.4.1", Some(2), Some(2))
    );
    let mut expected: Vec<(String, u64, u64, Option<String>)> = safe()
        .owners
        .into_iter()
        .map(|owner| (owner, 1, 1, None))
        .collect();
    expected[0].3 = Some(wallets.owners[0].clone());
    expected[1].3 = Some(wallets.owners[1].clone());
    let added = owners[3].to_ascii_lowercase();
    expected.push((added.clone(), 0, 1, None));
    let shown: Vec<_> = permission
        .signers
        .iter()
        .map(|signer| {
            (
                signer.signer.clone(),
                signer.weight_before,
                signer.weight,
                signer.wallet_id.clone(),
            )
        })
        .collect();
    assert_eq!(shown, expected);
    assert!(
        change
            .warnings
            .iter()
            .any(|warning| warning.to_string().contains("any other open session"))
    );

    let beside = wallets.create().await;
    assert_eq!(beside.sequence.as_deref(), Some("8"));
    wallets.sign(&session, &wallets.owners[0]).await.unwrap();
    let signed = wallets.sign(&session, &wallets.owners[1]).await.unwrap();
    let executed = wallets.execute(&signed, &wallets.owners[0]).await;
    assert_eq!(
        executed.kind(),
        crate::store::wallet_domain::TransactionKind::ChangeSigners
    );
    {
        let mut safe = node.lock().unwrap();
        assert_eq!(safe.sent.len(), 1);
        safe.nonce = 8;
        safe.owners.insert(0, added);
    }
    assert_eq!(
        wallets.sign(&beside, &wallets.owners[0]).await.unwrap_err(),
        "The Safe's owners changed since this session was built; build it again."
    );
}

/// A change of several calls goes through Safe's own batch contract, where
/// the network has one whose code is the official one, and is otherwise
/// refused. Another owner's device reads the same change from its data.
#[tokio::test]
async fn a_change_of_several_calls_is_one_batch_through_an_official_contract() {
    let (server, node) = node(safe()).await;
    let wallets = wallets(&server).await;
    let (owners, threshold, vector) = owner_change("swap_and_threshold");
    let session = wallets.change(&owners, threshold).await.unwrap();
    assert_eq!(
        session.transaction_id,
        vector["chains"][0]["safe_tx_hash"].as_str().unwrap()
    );
    let change = session.change.as_ref().unwrap();
    assert_eq!(change.permissions[0].threshold, Some(1));
    let left: Vec<&str> = change.permissions[0]
        .signers
        .iter()
        .filter(|signer| signer.weight > 0)
        .map(|signer| signer.signer.as_str())
        .collect();
    let lists: Vec<String> = owners
        .iter()
        .map(|owner| owner.to_ascii_lowercase())
        .collect();
    assert_eq!(left, lists);

    let other = self::wallets(&server).await;
    let data = serde_json::from_str(&session.data).unwrap();
    let read = other.import(&data).await.unwrap();
    assert_eq!(read.transaction_id, session.transaction_id);
    assert_eq!(
        read.change.unwrap().permissions[0].threshold,
        change.permissions[0].threshold
    );

    let batch = contracts()["multi_send_call_only"]["address"]
        .as_str()
        .unwrap()
        .to_ascii_lowercase();
    for code in [None, Some("0x6001".to_string())] {
        {
            let mut safe = node.lock().unwrap();
            safe.codes.remove(&batch);
            safe.codes.extend(code.map(|code| (batch.clone(), code)));
        }
        let refusal = wallets.change(&owners, threshold).await.unwrap_err();
        assert!(refusal.contains("change one owner at a time"), "{refusal}");
    }
    // One call needs no such contract.
    let (owners, threshold, _) = owner_change("threshold");
    wallets.change(&owners, threshold).await.unwrap();
}

/// A change the Safe has nothing to do for, or would not take, is refused
/// before a session is made of it.
#[tokio::test]
async fn a_change_the_safe_would_not_take_is_not_built() {
    let (server, _) = node(safe()).await;
    let wallets = wallets(&server).await;
    let kept = safe().owners;
    let itself = fixture()["safe"].as_str().unwrap().to_ascii_lowercase();
    let sentinel = format!("0x{}1", "0".repeat(39));
    let with = |owner: &str| [kept.clone(), vec![owner.to_string()]].concat();
    let many: Vec<String> = (0..51).map(|index| format!("0x99{index:038x}")).collect();
    for (owners, threshold, why) in [
        (kept.clone(), 2, "already has these signers"),
        (with(&itself), 2, "cannot be an owner of this Safe"),
        (with(&sentinel), 2, "cannot be an owner of this Safe"),
        (with(&kept[0]), 2, "named twice"),
        (kept.clone(), 4, "no one could sign"),
        (many, 2, "at most 50 signers"),
        (Vec::new(), 0, "at least one signer"),
    ] {
        let refusal = wallets.change(&owners, threshold).await.unwrap_err();
        assert!(refusal.contains(why), "{why}: {refusal}");
    }
    let refusal = wallets
        .change_named(Some("Safe 1.3.0"), &kept, 1)
        .await
        .unwrap_err();
    assert_eq!(
        refusal,
        "The account has no permission named Safe 1.3.0 to change."
    );
    let sessions = wallets.service.multisig_sessions(wallets.safe.clone());
    assert!(sessions.await.unwrap().is_empty());
}

/// A batch another owner wrote that both pays and changes the owners shows
/// each: the payment among what it pays, the change as one.
#[tokio::test]
async fn an_imported_batch_shows_its_payment_beside_its_change() {
    let (server, _) = node(safe()).await;
    let wallets = wallets(&server).await;
    let address = safe::parse_address(fixture()["safe"].as_str().unwrap()).unwrap();
    let policy = SafePolicy {
        version: "1.4.1".into(),
        owners: safe().owners,
        threshold: 2,
    };
    let spender = safe::parse_address(SPENDER).unwrap();
    let threshold = call("changeThreshold(uint256)", &[word(3)]);
    let (contract, _) = safe::batch_contracts("1.4.1")[0];
    let tx = SafeTx::batch(
        contract,
        &[
            SafeTx::call(address, 0, threshold, 7),
            SafeTx::call(spender, 5, Vec::new(), 7),
        ],
        7,
    );
    let chain_id = CHAIN.evm_chain_id().unwrap();
    let data = safe::session_data(&address, chain_id, &policy, &tx, &[]);
    let session = wallets.import(&data).await.unwrap();
    let paid: Vec<_> = session
        .outputs
        .iter()
        .map(|output| (output.address.as_str(), output.value.as_str()))
        .collect();
    assert_eq!(paid, [(SPENDER, "5")]);
    let change = session.change.unwrap();
    assert_eq!(
        (
            change.permissions[0].threshold_before,
            change.permissions[0].threshold
        ),
        (Some(2), Some(3))
    );
}

/// A new Safe is protocol-kit's deployment of it, reviewed, signed and sent
/// as the deployer's own transaction and recorded as one: the deployer need
/// not be an owner.
#[tokio::test]
async fn a_deployment_is_reviewed_and_sent_as_its_deployers_transaction() {
    use crate::store::wallet_domain::TransactionKind;
    let (server, node) = node(safe()).await;
    let wallets = wallets(&server).await;
    let vector = &fixture()["deployments"][0];
    let owners: Vec<String> = serde_json::from_value(vector["owners"].clone()).unwrap();
    let built = wallets.deploy(&wallets.outsider, &owners, 2).await.unwrap();
    assert_eq!(
        (built.recipient.as_str(), built.amount.as_str()),
        (FACTORY, "0")
    );
    assert_eq!(
        built.operation,
        Some(WalletOperation::DeploySafe {
            safe: vector["address"].as_str().unwrap().to_ascii_lowercase(),
            owners: safe().owners,
            threshold: 2,
            version: "1.4.1".into(),
        })
    );
    let fee = built.review.network_fee.as_ref().unwrap();
    assert_eq!(fee.bound, FeeBound::AtMost);
    let stored = wallets
        .service
        .load_send_artifact(built.id.clone())
        .await
        .unwrap();
    let PreparedPayload::Evm(prepared) = &stored.prepared else {
        panic!("{built:?}");
    };
    assert_eq!(
        format!("0x{}", hex::encode(&prepared.data)),
        vector["data"].as_str().unwrap()
    );
    let signed = wallets.sign_execution(&built).await.unwrap();
    wallets.broadcast(&signed).await.unwrap();
    let sent = node.lock().unwrap().sent.clone();
    assert!(sent[0].contains(&vector["data"].as_str().unwrap()[2..]));
    let record = wallets.service.history_record(&built.id).await.unwrap();
    assert_eq!(record.unwrap().kind, TransactionKind::DeploySafe);
}

/// A deployment warns when no owner is a wallet here that signs, whoever
/// pays for it.
#[tokio::test]
async fn a_deployment_warns_when_no_owner_is_here() {
    use crate::send::stages::ReviewWarning;
    let (server, node) = node(safe()).await;
    let wallets = wallets(&server).await;
    for (vector, warned) in [(0, false), (2, true)] {
        let vector = &fixture()["deployments"][vector];
        let owners: Vec<String> = serde_json::from_value(vector["owners"].clone()).unwrap();
        node.lock().unwrap().deploys = vector["address"].as_str().map(str::to_string);
        let threshold = vector["threshold"].as_u64().unwrap();
        for deployer in [&wallets.outsider, &wallets.owners[0]] {
            let built = wallets.deploy(deployer, &owners, threshold).await.unwrap();
            assert_eq!(
                built.review.warnings.contains(&ReviewWarning::NoOwnerHere),
                warned
            );
        }
    }
}

/// The Safe a deployment makes is watched once a node takes the
/// transaction, at the address it names and under a name no wallet has, and
/// is not watched again after the user removes it.
#[tokio::test]
async fn a_deployed_safe_is_watched_without_typing_its_address() {
    let (server, _) = node(safe()).await;
    let wallets = wallets(&server).await;
    let vector = &fixture()["deployments"][0];
    let owners: Vec<String> = serde_json::from_value(vector["owners"].clone()).unwrap();
    let watched = async || {
        let state = wallets.service.app_state().await;
        state.wallets.into_iter().find(|wallet| {
            wallet
                .address
                .as_deref()
                .is_some_and(|held| held.eq_ignore_ascii_case(vector["address"].as_str().unwrap()))
        })
    };
    let built = wallets.deploy(&wallets.outsider, &owners, 2).await.unwrap();
    let signed = wallets.sign_execution(&built).await.unwrap();
    assert!(watched().await.is_none());
    wallets.broadcast(&signed).await.unwrap();
    let wallet = watched().await.unwrap();
    assert!(wallet.is_watch_only());
    assert_eq!((wallet.chain_id, wallet.name.as_str()), (CHAIN, "Safe 2"));

    wallets
        .service
        .apply_state_command(crate::store::state::StateCommand::RemoveWallet {
            wallet_id: wallet.id,
        })
        .await
        .unwrap();
    wallets.broadcast(&signed).await.unwrap();
    assert!(watched().await.is_none());
}

/// What refuses a deployment refuses it built, signed and broadcast alike:
/// a contract of Safe's own that is missing or is other code, the Safe there
/// already, and a factory that reverts or answers another address.
#[tokio::test]
async fn a_deployment_the_network_would_not_make_is_neither_built_signed_nor_sent() {
    let (server, node) = node(safe()).await;
    let wallets = wallets(&server).await;
    let vector = fixture()["deployments"][0].clone();
    let owners: Vec<String> = serde_json::from_value(vector["owners"].clone()).unwrap();
    type Change = Box<dyn Fn(&mut Safe)>;
    let absent = |name: &str| -> Change {
        let address = contracts()[name]["address"]
            .as_str()
            .unwrap()
            .to_ascii_lowercase();
        Box::new(move |safe| {
            safe.codes.remove(&address);
        })
    };
    let other = |address: &str, code: &str| -> Change {
        let (address, code) = (address.to_ascii_lowercase(), code.to_string());
        Box::new(move |safe| {
            safe.codes.insert(address.clone(), code.clone());
        })
    };
    let unofficial = "does not have the official Safe 1.4.1 contracts";
    let elsewhere = "Safe's factory would not deploy this Safe at";
    let changes: [(Change, &str); 7] = [
        (absent("safe_proxy_factory"), unofficial),
        (absent("safe_l2"), unofficial),
        (absent("compatibility_fallback_handler"), unofficial),
        (other(FACTORY, "0x6001"), unofficial),
        (
            other(vector["address"].as_str().unwrap(), PROXY),
            "is already deployed, at",
        ),
        (Box::new(|safe| safe.deploys = None), elsewhere),
        (
            Box::new(|safe| safe.deploys = Some(SPENDER.into())),
            elsewhere,
        ),
    ];
    let now = |change: Option<&Change>| {
        let mut held = node.lock().unwrap();
        *held = safe();
        if let Some(change) = change {
            change(&mut held);
        }
    };
    let deployer = &wallets.owners[0];
    for (change, why) in &changes {
        now(Some(change));
        let refusal = wallets.deploy(deployer, &owners, 2).await.unwrap_err();
        assert!(refusal.contains(why), "{why}: {refusal}");
    }
    assert!(wallets.service.list_sends().await.unwrap().is_empty());
    now(None);
    let built = wallets.deploy(deployer, &owners, 2).await.unwrap();
    for (change, why) in &changes {
        now(Some(change));
        let refusal = wallets.sign_execution(&built).await.unwrap_err();
        assert!(refusal.contains(why), "{why}: {refusal}");
    }
    now(None);
    let signed = wallets.sign_execution(&built).await.unwrap();
    for (change, why) in &changes {
        now(Some(change));
        let refusal = wallets.broadcast(&signed).await.unwrap_err();
        assert!(refusal.contains(why), "{why}: {refusal}");
        assert!(node.lock().unwrap().sent.is_empty());
    }
}

/// A deployment is refused for owners no Safe could be set up with, from a
/// wallet that holds no key, and on zkSync, whose addresses are derived
/// another way.
#[tokio::test]
async fn a_deployment_no_safe_could_come_of_is_not_built() {
    let (server, _) = node(safe()).await;
    let wallets = wallets(&server).await;
    let kept = safe().owners;
    let deployer = &wallets.owners[0];
    let zero = format!("0x{}", "00".repeat(20));
    for (owners, threshold, why) in [
        (Vec::new(), 1, "less than the threshold"),
        (Vec::new(), 0, "at least one signer"),
        (kept.clone(), 0, "at least 1"),
        (kept.clone(), 4, "no one could sign"),
        (vec![kept[0].clone(), kept[0].clone()], 1, "named twice"),
        (vec!["0x12".to_string()], 1, "Not an address"),
        (vec![zero], 1, "belongs to no one"),
        (
            vec![format!("0x{}1", "0".repeat(39))],
            1,
            "cannot be an owner of this Safe",
        ),
    ] {
        let refusal = wallets
            .deploy(deployer, &owners, threshold)
            .await
            .unwrap_err();
        assert!(refusal.contains(why), "{why}: {refusal}");
    }
    let watched = wallets.deploy(&wallets.safe, &kept, 2).await.unwrap_err();
    assert!(watched.contains("watch-only"), "{watched}");

    let chain = Chain::ZkSyncEra;
    let (server, _) = self::node(Safe { chain, ..safe() }).await;
    let wallets = wallets_on(&server, chain).await;
    let refusal = wallets
        .deploy(&wallets.owners[0], &kept, 2)
        .await
        .unwrap_err();
    assert!(refusal.contains("does not deploy a Safe"), "{refusal}");
}

/// A deployment is held to the Safe it names: other owners, another
/// threshold or address, another contract called or a value of its own is
/// not it, however the artifact is digested.
#[tokio::test]
async fn a_deployment_altered_from_the_safe_it_names_is_refused() {
    let (server, _) = node(safe()).await;
    let wallets = wallets(&server).await;
    let built = wallets
        .deploy(&wallets.owners[0], &safe().owners, 2)
        .await
        .unwrap();
    let stored = wallets
        .service
        .load_send_artifact(built.id.clone())
        .await
        .unwrap();
    stored.validate().unwrap();
    type Alter = fn(&mut crate::send::evm::PreparedEvmTransaction, &mut WalletOperation);
    let alterations: [Alter; 7] = [
        // The last byte of the first owner, in the setup call the factory
        // is given.
        |prepared, _| prepared.data[4 + 4 * 32 + 4 + 9 * 32 + 31] ^= 1,
        |prepared, _| prepared.value_wei = 1,
        |prepared, _| prepared.to = SPENDER.into(),
        |_, operation| {
            if let WalletOperation::DeploySafe { owners, .. } = operation {
                owners.reverse();
            }
        },
        |_, operation| {
            if let WalletOperation::DeploySafe { threshold, .. } = operation {
                *threshold = 1;
            }
        },
        |_, operation| {
            if let WalletOperation::DeploySafe { safe, .. } = operation {
                *safe = SPENDER.into();
            }
        },
        |_, operation| {
            if let WalletOperation::DeploySafe { version, .. } = operation {
                *version = "1.3.0".into();
            }
        },
    ];
    for (index, alteration) in alterations.iter().enumerate() {
        let mut altered = stored.clone();
        let PreparedPayload::Evm(prepared) = &mut altered.prepared else {
            panic!("{built:?}");
        };
        alteration(prepared, altered.view.operation.as_mut().unwrap());
        altered.view.review_digest = altered.digest().unwrap();
        assert!(altered.validate().is_err(), "{index}");
    }
}

/// A session takes the Safe's next nonce that no open session holds; once
/// the Safe has used a session's nonce, that session is neither signed nor
/// imported again, while one at a nonce still ahead is.
#[tokio::test]
async fn a_used_nonce_is_refused_and_a_new_session_takes_the_next_free_one() {
    let (server, node) = node(safe()).await;
    let wallets = wallets(&server).await;
    let first = wallets.create().await;
    let second = wallets.create().await;
    assert_eq!(
        (first.sequence.as_deref(), second.sequence.as_deref()),
        (Some("7"), Some("8"))
    );

    node.lock().unwrap().nonce = 8;
    let used = "This Safe transaction's nonce was already used.";
    assert_eq!(
        wallets.sign(&first, &wallets.owners[0]).await,
        Err(used.into())
    );
    let imported = wallets
        .service
        .import_multisig(wallets.safe.clone(), first.data.clone())
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(imported, used);
    assert_eq!(wallets.signed_by(&first).await, 0);
    wallets.sign(&second, &wallets.owners[0]).await.unwrap();

    assert_eq!(wallets.create().await.sequence.as_deref(), Some("9"));
}

/// An open session says that the Safe used its nonce, and takes no signature
/// then, or that earlier transactions wait before it. A Safe that cannot be
/// read leaves the page as it was.
#[tokio::test]
async fn an_open_session_says_where_its_nonce_stands() {
    let (server, node) = node(safe()).await;
    let wallets = wallets(&server).await;
    let first = wallets.create().await;
    let second = wallets.create().await;
    let used = "The Safe already ran a transaction at this session's nonce, this one or another in its place, so it can no longer run. Check what the Safe paid before paying again.";
    let waits = "The Safe runs nonce 7 next: its earlier transactions run before this one can.";
    for (nonce, threshold, stands) in [
        (7, 2, [(None, true), (Some(waits), true)]),
        (8, 2, [(Some(used), false), (None, true)]),
        (8, 0, [(None, true), (None, true)]),
    ] {
        {
            let mut safe = node.lock().unwrap();
            (safe.nonce, safe.threshold) = (nonce, threshold);
        }
        let listed = wallets
            .service
            .multisig_sessions(wallets.safe.clone())
            .await
            .unwrap();
        for (session, (notice, takes_signatures)) in [&first, &second].into_iter().zip(stands) {
            let listed = listed.iter().find(|one| one.id == session.id).unwrap();
            for shown in [listed, &wallets.session(session).await] {
                assert_eq!(
                    shown.notice.as_ref().map(ToString::to_string).as_deref(),
                    notice
                );
                assert_eq!(shown.takes_signatures, takes_signatures);
            }
        }
    }
}

/// Sepolia's USDC, which the fixture's token transfer calls.
const TOKEN: &str = "0x1c7d4b196cb0c7b01d743fbc6116a902379c7238";
/// A contract no token list names.
const UNLISTED: &str = "0x6666666666666666666666666666666666666666";
const SPENDER: &str = "0x7777777777777777777777777777777777777777";

/// The call data of `signature` with `words`.
fn call(signature: &str, words: &[String]) -> Vec<u8> {
    use sha3::{Digest as _, Keccak256};
    let mut data = Keccak256::digest(signature.as_bytes())[..4].to_vec();
    data.extend(hex::decode(words.concat()).unwrap());
    data
}

fn told(output: &MultisigOutput) -> Vec<String> {
    output.warnings.iter().map(ToString::to_string).collect()
}

/// What a Safe's review shows of `data` sent to the token with `value` wei.
fn shown(value: u128, data: Vec<u8>) -> Vec<MultisigOutput> {
    let address = |text: &str| safe::parse_address(text).unwrap();
    outputs(
        CHAIN,
        &address(fixture()["safe"].as_str().unwrap()),
        &SafeTx::call(address(TOKEN), value, data, 7),
    )
}

impl Wallets {
    async fn track_unlisted(&self, decimals: u32) {
        use crate::store::state::StateCommand;
        let _ = self
            .service
            .apply_state_command(StateCommand::RemoveCustomToken {
                chain_id: CHAIN,
                contract: UNLISTED.into(),
            })
            .await;
        self.service
            .apply_state_command(StateCommand::AddCustomToken {
                standard: None,
                chain_id: CHAIN,
                symbol: "TEST".into(),
                name: "Test".into(),
                contract: UNLISTED.into(),
                coingecko_id: String::new(),
                coinpaprika_id: String::new(),
                decimals: Some(decimals),
            })
            .await
            .unwrap();
    }

    /// Read in a call to `to` that another owner wrote.
    async fn import_call(&self, to: &str, data: Vec<u8>) -> MultisigSession {
        let data = self.proposed(to, 0, data).await;
        self.import(&data).await.unwrap()
    }

    async fn import(&self, data: &SafeSessionData) -> Result<MultisigSession, String> {
        self.service
            .import_multisig(self.safe.clone(), serde_json::to_string(data).unwrap())
            .await
            .map_err(|error| error.to_string())
    }

    /// The Safe transaction another owner proposes: `value` wei and `data`
    /// to `to`, at the Safe's next nonce.
    async fn proposed(&self, to: &str, value: u128, data: Vec<u8>) -> SafeSessionData {
        let address = safe::parse_address(fixture()["safe"].as_str().unwrap()).unwrap();
        let policy = SafePolicy {
            version: "1.4.1".into(),
            owners: safe().owners,
            threshold: 2,
        };
        let tx = SafeTx::call(safe::parse_address(to).unwrap(), value, data, 7);
        let wallet = self.service.stored_wallet(&self.safe).await.unwrap();
        let chain_id = wallet.chain_id.evm_chain_id().unwrap();
        safe::session_data(&address, chain_id, &policy, &tx, &[])
    }
}

/// Protocol-kit's transfer of Sepolia's USDC reads as who is paid and how
/// much, in the catalog's unit.
#[tokio::test]
async fn a_token_transfer_shows_its_recipient_and_amount() {
    let (server, _) = node(safe()).await;
    let wallets = wallets(&server).await;
    let vector = &fixture()["transactions"][1];
    let data = hex::decode(&vector["data"].as_str().unwrap()[2..]).unwrap();
    let session = wallets.import_call(TOKEN, data).await;
    assert_eq!(
        session.outputs,
        [MultisigOutput {
            address: "0x000000000000000000000000000000000000dead".into(),
            value: "1234567".into(),
            data: vector["data"].as_str().map(str::to_string),
            asset: Some(TOKEN.into()),
            symbol: Some("tUSDC".into()),
            decimals: Some(6),
            amount: Some("1.234567".into()),
            ..Default::default()
        }]
    );
}

/// The symbol and decimals are the wallet's token list's: a contract it lacks
/// is warned of, its amount left raw, and a signature given for what the list
/// showed then is not one for what it shows now.
#[tokio::test]
async fn a_signature_is_for_the_token_amount_as_shown() {
    let (server, _) = node(safe()).await;
    let wallets = wallets(&server).await;
    let mut reviewed = wallets
        .import_call(
            UNLISTED,
            call(
                "transfer(address,uint256)",
                &[address_word(SPENDER), word(1_234_567)],
            ),
        )
        .await;
    let output = &reviewed.outputs[0];
    assert_eq!(output.asset.as_deref(), Some(UNLISTED));
    assert_eq!((output.value.as_str(), &output.amount), ("1234567", &None));
    assert_eq!((&output.symbol, output.decimals), (&None, None));
    assert_eq!(
        told(output),
        [format!(
            "{UNLISTED} is not a token this wallet tracks: its amount is in its smallest unit, and what it is or does is not known here."
        )]
    );
    for (decimals, amount) in [(6, "1.234567"), (4, "123.4567")] {
        wallets.track_unlisted(decimals).await;
        let session = wallets
            .service
            .multisig_session(reviewed.id.clone())
            .await
            .unwrap();
        let output = &session.outputs[0];
        assert_eq!(
            (output.amount.as_deref(), output.symbol.as_deref()),
            (Some(amount), Some("TEST"))
        );
        assert!(output.warnings.is_empty());
        assert_eq!(session.transaction_id, reviewed.transaction_id);
        assert_eq!(
            wallets.sign(&reviewed, &wallets.owners[0]).await,
            Err("The session is not the one reviewed; review it again.".into())
        );
        reviewed = session;
    }
    // A signature changes nothing that is shown.
    let signed = wallets.sign(&reviewed, &wallets.owners[0]).await.unwrap();
    assert_eq!(signed.review_digest, reviewed.review_digest);
}

/// An allowance is no payment: it names its spender and is marked, and one
/// effectively without limit, or added to another, is warned of.
#[test]
fn an_allowance_names_its_spender_and_warns_when_it_has_no_limit() {
    let all = format!(
        "{SPENDER} could take all this Safe holds of the token, now and later, without its owners signing again."
    );
    let adds = format!("This adds to what {SPENDER} may already take.");
    let below = format!("{:0>64}", format!("{:x}", (1u128 << 96) - 2));
    let least = format!("{:0>64}", format!("{:x}", (1u128 << 96) - 1));
    for (signature, amount, unlimited, warnings) in [
        ("approve(address,uint256)", word(5), false, vec![]),
        ("approve(address,uint256)", below, false, vec![]),
        ("approve(address,uint256)", least, true, vec![all.clone()]),
        (
            "approve(address,uint256)",
            "f".repeat(64),
            true,
            vec![all.clone()],
        ),
        (
            "increaseAllowance(address,uint256)",
            "f".repeat(64),
            true,
            vec![all, adds],
        ),
    ] {
        let outputs = shown(0, call(signature, &[address_word(SPENDER), amount.clone()]));
        let [output] = outputs.as_slice() else {
            panic!("{outputs:?}");
        };
        assert_eq!(output.address, SPENDER);
        assert_eq!(output.asset.as_deref(), Some(TOKEN));
        assert!(output.is_allowance);
        assert_eq!(
            output.value,
            num_bigint::BigUint::parse_bytes(amount.as_bytes(), 16)
                .unwrap()
                .to_string()
        );
        assert_eq!((output.unlimited, told(output)), (unlimited, warnings));
    }
}

/// `transferFrom` pays its recipient, and says so where the tokens are
/// another's; coin sent along with a token call is a row of its own.
#[test]
fn tokens_taken_from_another_and_coin_sent_along_are_shown() {
    let own = fixture()["safe"].as_str().unwrap().to_string();
    for (from, warnings) in [
        (own.as_str(), vec![]),
        (
            SPENDER,
            vec![format!(
                "The tokens are taken from {SPENDER}, under an allowance it gave this Safe."
            )],
        ),
    ] {
        let recipient = "66".repeat(20);
        let outputs = shown(
            9,
            call(
                "transferFrom(address,address,uint256)",
                &[address_word(from), address_word(&recipient), word(5)],
            ),
        );
        let [coin, token] = outputs.as_slice() else {
            panic!("{outputs:?}");
        };
        assert_eq!((coin.address.as_str(), coin.value.as_str()), (TOKEN, "9"));
        assert!(coin.asset.is_none() && coin.data.is_none());
        assert_eq!(token.address, format!("0x{recipient}"));
        assert_eq!((token.value.as_str(), told(token)), ("5", warnings));
    }
}

/// A call core does not decode is its contract, coin and data with a
/// warning, and so is a token call whose arguments are not the standard's
/// exactly; one that gives a whole collection away says so.
#[test]
fn a_call_that_is_not_decoded_is_warned_of() {
    let undecoded = format!(
        "Spectra does not decode this call to {TOKEN}, which can move or give away what the Safe holds: sign only if you know what it does."
    );
    let transfer = |words: &[String]| call("transfer(address,uint256)", words);
    let approve_all = |approved: u64| {
        call(
            "setApprovalForAll(address,bool)",
            &[address_word(SPENDER), word(approved)],
        )
    };
    for (data, warning) in [
        (vec![1, 2, 3], undecoded.clone()),
        (
            call("multiSend(bytes)", &[word(32), word(0)]),
            undecoded.clone(),
        ),
        (transfer(&[address_word(SPENDER)]), undecoded.clone()),
        (
            transfer(&[address_word(SPENDER), word(5), word(0)]),
            undecoded.clone(),
        ),
        (transfer(&["1".repeat(64), word(5)]), undecoded.clone()),
        (approve_all(0), undecoded),
        (
            approve_all(1),
            format!(
                "{SPENDER} could take every item this Safe holds of the collection {TOKEN}, now and later, without its owners signing again."
            ),
        ),
    ] {
        let outputs = shown(9, data.clone());
        let [output] = outputs.as_slice() else {
            panic!("{outputs:?}");
        };
        assert_eq!(
            (output.address.as_str(), output.value.as_str()),
            (TOKEN, "9")
        );
        assert_eq!(output.asset, None);
        assert_eq!(output.data, Some(format!("0x{}", hex::encode(&data))));
        assert_eq!(told(output), [warning]);
    }
    assert!(told(&shown(9, Vec::new())[0]).is_empty());
}

/// Protocol-kit's batch, its Permit2 calls viem's, shows each call as a
/// single one is shown, the part that is not decoded as its data with a
/// warning; and it is signed and executed as protocol-kit encodes it.
#[tokio::test]
async fn a_batch_shows_each_of_its_calls_and_executes_whole() {
    let (server, node) = node(safe()).await;
    let wallets = wallets(&server).await;
    let vector = &fixture()["transactions"][3];
    let mut data = wallets.proposed(TOKEN, 0, Vec::new()).await;
    data.transaction = serde_json::from_value(json!({
        "to": vector["to"], "value": vector["value"], "data": vector["data"],
        "operation": vector["operation"], "safeTxGas": "0", "baseGas": "0", "gasPrice": "0",
        "gasToken": vector["gas_token"], "refundReceiver": vector["refund_receiver"],
        "nonce": vector["nonce"],
    }))
    .unwrap();
    let session = wallets.import(&data).await.unwrap();
    let chain = &vector["chains"][0];
    assert_eq!(session.transaction_id, chain["safe_tx_hash"]);

    let permit2 = CHAIN.permit2_contract();
    let all = |spender: &str| {
        format!(
            "{spender} could take all this Safe holds of the token, now and later, without its owners signing again."
        )
    };
    let largest = |bits: u32| ((num_bigint::BigUint::from(1u8) << bits) - 1u8).to_string();
    let allowance = |spender: &str, token: &str, value: String, unlimited, expires_at| {
        (
            spender.to_string(),
            Some(token.to_string()),
            value,
            true,
            unlimited,
            expires_at,
        )
    };
    let coin =
        |to: &str, value: &str| (to.to_string(), None, value.to_string(), false, false, None);
    let expected = [
        (
            coin(
                "0x000000000000000000000000000000000000dead",
                "10000000000000000",
            ),
            vec![],
        ),
        (
            allowance(permit2, TOKEN, largest(256), true, None),
            vec![all(permit2)],
        ),
        (
            allowance(SPENDER, TOKEN, "1234567".into(), false, Some(1_900_000_000)),
            vec![],
        ),
        // Its expiration, the largest, is never.
        (
            allowance(SPENDER, TOKEN, largest(160), true, None),
            vec![all(SPENDER)],
        ),
        (
            allowance(SPENDER, TOKEN, "5".into(), false, None),
            vec!["This allowance ends with the block that gives it.".into()],
        ),
        (
            allowance(SPENDER, UNLISTED, "6".into(), false, Some(1_900_000_001)),
            vec![format!(
                "{UNLISTED} is not a token this wallet tracks: its amount is in its smallest unit, and what it is or does is not known here."
            )],
        ),
        (
            coin(UNLISTED, "7"),
            vec![format!(
                "Spectra does not decode this call to {UNLISTED}, which can move or give away what the Safe holds: sign only if you know what it does."
            )],
        ),
    ];
    let shown: Vec<_> = session
        .outputs
        .iter()
        .map(|output| {
            let row = (
                output.address.clone(),
                output.asset.clone(),
                output.value.clone(),
                output.is_allowance,
                output.unlimited,
                output.expires_at,
            );
            (row, told(output))
        })
        .collect();
    assert_eq!(shown, expected);
    assert_eq!(session.outputs[6].data.as_deref(), Some("0x010203"));

    wallets.sign(&session, &wallets.owners[0]).await.unwrap();
    let signed = wallets.sign(&session, &wallets.owners[1]).await.unwrap();
    wallets.execute(&signed, &wallets.owners[0]).await;
    let sent = node.lock().unwrap().sent.clone();
    let execution = &chain["exec_transaction_p0_p1"].as_str().unwrap()[2..];
    assert!(sent[0].contains(execution), "{sent:?}");
}

/// A Permit2 call is read only as the allowance the contract makes of it: a
/// permit another account signed gives nothing of the Safe's, and a number
/// wider than its type reverts.
#[test]
fn a_permit2_call_that_gives_no_allowance_of_the_safes_is_not_decoded() {
    let fixture = fixture();
    let calls = &fixture["transactions"][3]["calls"];
    let data = |index: usize| hex::decode(&calls[index]["data"].as_str().unwrap()[2..]).unwrap();
    let address = |text: &str| safe::parse_address(text).unwrap();
    let rows = |data: Vec<u8>| {
        outputs(
            CHAIN,
            &address(fixture["safe"].as_str().unwrap()),
            &SafeTx::call(address(CHAIN.permit2_contract()), 0, data, 7),
        )
    };
    // `permit`'s owner, and the top byte of `approve`'s amount and of its
    // expiration.
    for (index, byte) in [(3, 4 + 31), (4, 4 + 31), (2, 4 + 2 * 32), (2, 4 + 3 * 32)] {
        assert!(rows(data(index)).iter().all(|row| row.is_allowance));
        let mut altered = data(index);
        altered[byte] ^= 1;
        let altered = rows(altered);
        let [row] = altered.as_slice() else {
            panic!("{altered:?}");
        };
        assert!(!row.is_allowance && row.asset.is_none());
        assert!(told(row)[0].starts_with("Spectra does not decode this call"));
    }
}

/// A stored session is listed and discarded by its row's id, whatever its
/// payload says: here one that names nothing and one that names another id.
#[tokio::test]
async fn a_stored_session_that_names_no_id_is_listed_and_discarded() {
    let (server, _) = node(safe()).await;
    let wallets = wallets(&server).await;
    let good = wallets.create().await;
    let db = wallets.service.bound_database().await.unwrap();
    for (id, payload) in [
        ("nameless", "{}"),
        (
            "renamed",
            r#"{"id":"other","created_at":2.0,"body":{"scheme":"retired"}}"#,
        ),
    ] {
        crate::wallet_db::multisig_session_save(&db, id, &wallets.safe, payload).unwrap();
    }
    let list = || async {
        wallets
            .service
            .multisig_sessions(wallets.safe.clone())
            .await
            .unwrap()
    };
    let listed = list().await;
    let ids: Vec<&str> = listed.iter().map(|session| session.id.as_str()).collect();
    assert_eq!(ids, ["nameless", "renamed", good.id.as_str()]);
    assert_eq!(
        (listed[0].created_at, listed[1].created_at),
        (None, Some(2))
    );
    for unread in &listed[..2] {
        assert!(unread.problem.is_some() && !unread.takes_signatures);
        let service = &wallets.service;
        assert_eq!(
            service.multisig_session(unread.id.clone()).await.unwrap(),
            *unread
        );
        service.discard_multisig(unread.id.clone()).await.unwrap();
    }
    assert_eq!(list().await, [good]);
}
