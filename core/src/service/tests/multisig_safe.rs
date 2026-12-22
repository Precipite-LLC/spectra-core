//! A Safe's sessions through the service, against a loopback Sepolia node
//! that answers for an official 1.4.1 proxy whose owners are
//! `safe-multisig.json`'s. The node is read again before each signature and
//! execution; what it says is changed between them.

use super::*;
use crate::derivation::import::{WalletImportCommit, WalletImportKind, WalletImportRequest};
use crate::secrets::backends::InMemorySecretStore;
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

const CHAIN: Chain = Chain::EthereumSepolia;
/// The 1.4.1 factory's proxy, its singleton in slot 0.
const PROXY: &str = "0x608060405273ffffffffffffffffffffffffffffffffffffffff600054167fa619486e0000000000000000000000000000000000000000000000000000000060003514156050578060005260206000f35b3660008037600080366000845af43d6000803e60008114156070573d6000fd5b3d6000f3fea264697066735822122003d1488ee65e08fa41e58e888a9865554c535f2c77126a82cb4c0f917f31441364736f6c63430007060033";
const SINGLETON: &str = "41675c099f32341bf84bfc5382af534df5c7461a";
const GUARD_SLOT: &str = "0x4a204f620c8c5ccdca3fd54d003badd85ba500436a431f0cbda4f558c93c34c8";

fn fixture() -> serde_json::Value {
    serde_json::from_str(include_str!("../../../tests/fixtures/safe-multisig.json")).unwrap()
}

/// What the node says of the Safe, and the transactions sent to it.
#[derive(Clone)]
struct Safe {
    owners: Vec<String>,
    threshold: u64,
    nonce: u64,
    module: Option<String>,
    guard: Option<String>,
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

/// One JSON-RPC call answered from `safe`.
fn answer(safe: &mut Safe, address: &str, call: &serde_json::Value) -> serde_json::Value {
    let params = &call["params"];
    let to_safe = |value: &serde_json::Value| {
        value
            .as_str()
            .is_some_and(|value| value.eq_ignore_ascii_case(address))
    };
    let result = match call["method"].as_str().unwrap_or_default() {
        "eth_chainId" => json!(format!("0x{:x}", CHAIN.evm_chain_id().unwrap())),
        "eth_getBalance" => json!(format!("0x{:x}", 10u128 * 10u128.pow(18))),
        "eth_getCode" if to_safe(&params[0]) => json!(PROXY),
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
        "eth_sendRawTransaction" => {
            safe.sent.push(params[0].as_str().unwrap().to_string());
            json!(format!("0x{}", "00".repeat(32)))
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

/// The fixture's Safe as the network holds it: three owners, two of whom
/// sign, at nonce 7.
fn safe() -> Safe {
    Safe {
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
        sent: Vec::new(),
    }
}

fn commit(name: &str, kind: WalletImportKind) -> WalletImportCommit {
    WalletImportCommit {
        password: None,
        request: WalletImportRequest {
            wallet_name: name.into(),
            chain: CHAIN,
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
    let service = WalletService::serving(vec![ChainEndpoints {
        capabilities: EndpointCapability::ALL.to_vec(),
        chain_id: CHAIN,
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
        let mut commit = commit(name, WalletImportKind::PrivateKey);
        commit.private_key = Some(key.trim_start_matches("0x").into());
        commit
    };
    let owner = |index: usize| fixture["owners"][index]["private_key"].as_str().unwrap();
    Wallets {
        safe: import(commit(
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
        self.service
            .create_multisig(
                self.safe.clone(),
                MultisigSpend {
                    to_address: fixture()["transactions"][0]["to"].as_str().unwrap().into(),
                    amount: "0.01".into(),
                    fee_rate: None,
                    expires_in_secs: None,
                    memo: None,
                },
            )
            .await
            .unwrap()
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

    async fn execute(&self, session: &MultisigSession, executor: &str) -> String {
        self.service
            .submit_multisig(session.id.clone(), Some(executor.into()), None)
            .await
            .unwrap_err()
            .to_string()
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
    let short = wallets.execute(&session, &wallets.owners[0]).await;
    assert_eq!(
        short,
        "The session does not yet carry enough owners' signatures."
    );
    assert!(
        wallets
            .sign(&session, &wallets.owners[1])
            .await
            .unwrap()
            .complete
    );
    let outsider = wallets.execute(&session, &wallets.outsider).await;
    assert_eq!(outsider, "Outsider is not one of the Safe's owners.");
    assert!(node.lock().unwrap().sent.is_empty());
    let kept = wallets.service.multisig_session(session.id).await.unwrap();
    assert_eq!(kept.submitted_txid, None);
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
    let changed = "The Safe's owners, threshold or version changed since this session was built; build it again.";

    node.lock().unwrap().threshold = 3;
    assert_eq!(
        wallets.sign(&session, &wallets.owners[1]).await,
        Err(changed.into())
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
    assert_eq!(wallets.execute(&session, &wallets.owners[0]).await, changed);
    assert!(node.lock().unwrap().sent.is_empty());
}

/// A Safe transaction another owner hands over that calls the Safe itself,
/// here `addOwnerWithThreshold` naming a stranger, is refused on import and
/// leaves no session.
#[tokio::test]
async fn an_imported_call_to_the_safe_itself_is_refused() {
    use sha3::{Digest as _, Keccak256};
    let (server, _) = node(safe()).await;
    let wallets = wallets(&server).await;
    let address = safe::parse_address(fixture()["safe"].as_str().unwrap()).unwrap();
    let chain_id = CHAIN.evm_chain_id().unwrap();
    let policy = SafePolicy {
        version: "1.4.1".into(),
        owners: safe().owners,
        threshold: 2,
    };
    let mut data = Keccak256::digest(b"addOwnerWithThreshold(address,uint256)")[..4].to_vec();
    data.extend(hex::decode(address_word(&"66".repeat(20))).unwrap());
    data.extend(hex::decode(word(1)).unwrap());
    let tx = SafeTx::call(address, 0, data, 7);
    let session = safe::session_data(&address, chain_id, &policy, &tx, &[]);
    let refusal = wallets
        .service
        .import_multisig(
            wallets.safe.clone(),
            serde_json::to_string(&session).unwrap(),
        )
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(
        refusal,
        "A call to the Safe itself can change its owners, threshold, modules, guard or fallback handler; Spectra does not sign one."
    );
    assert!(
        wallets
            .service
            .multisig_sessions(wallets.safe.clone())
            .await
            .unwrap()
            .is_empty()
    );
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
        let address = safe::parse_address(fixture()["safe"].as_str().unwrap()).unwrap();
        let policy = SafePolicy {
            version: "1.4.1".into(),
            owners: safe().owners,
            threshold: 2,
        };
        let tx = SafeTx::call(safe::parse_address(to).unwrap(), 0, data, 7);
        let data = safe::session_data(&address, CHAIN.evm_chain_id().unwrap(), &policy, &tx, &[]);
        self.service
            .import_multisig(self.safe.clone(), serde_json::to_string(&data).unwrap())
            .await
            .unwrap()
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
