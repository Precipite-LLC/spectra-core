//! A wallet's EVM sends that share a nonce, a send and what replaces it:
//! which one history says was sent as the network goes on.
use super::*;
use crate::secrets::backends::InMemorySecretStore;
use crate::send::SendExecutionRequest;
use crate::send::ethereum::{EvmCustomFeeConfiguration, EvmSendOverridesInput};
use crate::store::state::WalletState;
use serde_json::{Value, json};
use std::sync::Mutex;
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

const SEED: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
/// The phrase's first Ethereum address.
const SENDER: &str = "0x9858EfFD232B4033E47d90003D41EC34EcaEda94";
const NONCE: u64 = 7;

/// What a node says of the account's nonce and of the transactions mined.
#[derive(Default)]
struct View {
    latest: u64,
    /// Its count in the finalized block; `None` where it refuses the tag
    /// and its state 64 blocks down has `deep`.
    finalized: Option<u64>,
    deep: u64,
    /// Whether each mined transaction succeeded, by hash.
    mined: HashMap<String, bool>,
    /// Whether it refuses every submission.
    refuses: bool,
}

type Shared = Arc<Mutex<View>>;

async fn node(view: Shared) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(move |request: &Request| {
            let body: Value = request.body_json().unwrap();
            let answer = |call: &Value| {
                let view = view.lock().unwrap();
                let count = |count: u64| json!(format!("0x{count:x}"));
                let result = match call["method"].as_str().unwrap() {
                    "eth_chainId" => json!("0x1"),
                    "eth_blockNumber" => json!("0x100"),
                    "eth_getTransactionCount" => match call["params"][1].as_str().unwrap() {
                        "finalized" => match view.finalized {
                            Some(finalized) => count(finalized),
                            None => {
                                return json!({"jsonrpc":"2.0","id":call["id"],"error":{
                                    "code":-32000,"message":"finalized block not found"}});
                            }
                        },
                        // 0x100 less 64.
                        "0xc0" => count(view.deep),
                        "latest" | "pending" => count(view.latest),
                        other => panic!("unexpected block {other}"),
                    },
                    "eth_getBalance" => json!("0x8ac7230489e80000"),
                    "eth_estimateGas" => json!("0x5208"),
                    "eth_getCode" => json!("0x"),
                    // Every allowance stands at 1.
                    "eth_call" => json!(format!("0x{:064x}", 1)),
                    "eth_feeHistory" => {
                        json!({"baseFeePerGas":["0x3b9aca00"],"reward":[["0x77359400"]]})
                    }
                    "eth_sendRawTransaction" if view.refuses => {
                        return json!({"jsonrpc":"2.0","id":call["id"],"error":{
                            "code":-32000,"message":"transaction underpriced"}});
                    }
                    "eth_sendRawTransaction" => {
                        let raw = call["params"][0].as_str().unwrap();
                        let raw = hex::decode(&raw[2..]).unwrap();
                        json!(format!(
                            "0x{}",
                            hex::encode(crate::derivation::evm::keccak256(&raw))
                        ))
                    }
                    "eth_getTransactionReceipt" => {
                        match view.mined.get(call["params"][0].as_str().unwrap()) {
                            Some(succeeded) => json!({
                                "blockNumber": "0x50",
                                "status": if *succeeded { "0x1" } else { "0x0" },
                                "gasUsed": "0x5208",
                                "effectiveGasPrice": "0x3b9aca00"
                            }),
                            None => Value::Null,
                        }
                    }
                    other => panic!("unexpected RPC {other}"),
                };
                json!({"jsonrpc":"2.0","id":call["id"],"result":result})
            };
            ResponseTemplate::new(200).set_body_json(match body.as_array() {
                Some(batch) => json!(batch.iter().map(answer).collect::<Vec<_>>()),
                None => answer(&body),
            })
        })
        .mount(&server)
        .await;
    server
}

struct Account {
    database: crate::test_support::TempPath,
    service: Arc<WalletService>,
    view: Shared,
    server: MockServer,
    secrets: Arc<InMemorySecretStore>,
}

impl Account {
    async fn new() -> Self {
        let view = Shared::default();
        {
            let mut view = view.lock().unwrap();
            (view.latest, view.finalized) = (NONCE, Some(NONCE));
        }
        let server = node(view.clone()).await;
        let database = crate::test_support::temp_path("evm-replacement.sqlite");
        let secrets = Arc::new(InMemorySecretStore::new());
        crate::secrets::wallet::store_seed_phrase(&*secrets, "w", SEED, &Default::default(), None)
            .unwrap();
        let service = Self::open(&database, &secrets, &[&server]).await;
        let mut wallet = WalletState::single_address(
            "w",
            "Wallet",
            Chain::Ethereum,
            SENDER,
            Some("m/44'/60'/0'/0/0".into()),
            false,
        );
        let mut ether = Chain::Ethereum.native_holding_template();
        ether.amount = "10".into();
        wallet.holdings.push(ether);
        service.upsert_wallet(wallet).await.unwrap();
        Self {
            database,
            service,
            view,
            server,
            secrets,
        }
    }

    /// A service on `database` and the device's `secrets`, as the app opens
    /// them when it starts.
    async fn open(
        database: &crate::test_support::TempPath,
        secrets: &Arc<InMemorySecretStore>,
        nodes: &[&MockServer],
    ) -> Arc<WalletService> {
        let service = WalletService::serving(vec![ChainEndpoints {
            capabilities: EndpointCapability::ALL.to_vec(),
            chain_id: Chain::Ethereum,
            endpoints: nodes.iter().map(|node| node.uri()).collect(),
        }])
        .unwrap();
        service.set_secret_store(secrets.clone());
        service.opened(database.string()).await.unwrap();
        service
    }

    /// Build, sign and broadcast a send at the nonce, offering `max_fee`
    /// gwei, and settle, as a broadcast a node accepts does.
    async fn send(&self, amount: &str, max_fee: u32) -> SendArtifact {
        let fees = EvmCustomFeeConfiguration {
            max_fee_per_gas_gwei: max_fee.to_string(),
            max_priority_fee_per_gas_gwei: (max_fee / 2).to_string(),
        };
        self.send_to(format!("0x{}", "22".repeat(20)), amount, fees)
            .await
    }

    /// Broadcast the cancel core drafts of `send`, as a front end does.
    async fn cancel(&self, send: &SendArtifact) -> SendArtifact {
        let draft = self
            .service
            .replacement_draft(send.id.clone(), true)
            .await
            .unwrap();
        assert_eq!(
            (draft.nonce, draft.destination.as_str(), &*draft.amount),
            (NONCE as i64, SENDER, "0")
        );
        let fees = EvmCustomFeeConfiguration {
            max_fee_per_gas_gwei: draft.max_fee_gwei,
            max_priority_fee_per_gas_gwei: draft.priority_fee_gwei,
        };
        self.send_to(draft.destination, &draft.amount, fees).await
    }

    async fn send_to(
        &self,
        to_address: String,
        amount: &str,
        fees: EvmCustomFeeConfiguration,
    ) -> SendArtifact {
        let request = SendExecutionRequest {
            token_standard: None,
            chain_id: Chain::Ethereum,
            wallet_id: "w".into(),
            to_address,
            amount_str: amount.into(),
            contract_address: None,
            token_decimals: None,
            fee_rate_svb: None,
            fee_sat: None,
            gas_budget: None,
            fee_amount: None,
            evm_overrides: Some(EvmSendOverridesInput {
                nonce: Some(NONCE as i64),
                custom_fees: Some(fees),
                ..Default::default()
            }),
            memo: None,
            coins: Vec::new(),
            additional_payments: Vec::new(),
            fee_priority: None,
            expires_at: None,
            references: Vec::new(),
        };
        let built = self.service.build_send(request).await.unwrap();
        self.submit(built).await
    }

    /// Sign and broadcast what was built.
    async fn submit(&self, built: SendArtifact) -> SendArtifact {
        let signed = self
            .service
            .sign_send(built.id, built.review_digest, None, None)
            .await
            .unwrap();
        self.service
            .broadcast_send(signed.id, vec![self.server.uri()])
            .await
            .unwrap()
    }

    /// A send, and one a node accepted in its place.
    async fn replaced(&self) -> (SendArtifact, SendArtifact) {
        let original = self.send("1", 10).await;
        assert_eq!(
            self.status(&original).await,
            (TransactionStatus::Pending, None)
        );
        let replacement = self.send("1", 20).await;
        assert_eq!(self.status(&original).await, replaced_by(&replacement));
        assert_eq!(
            self.status(&replacement).await,
            (TransactionStatus::Pending, None)
        );
        (original, replacement)
    }

    /// `sends` are mined, or fail when they run, using the nonce.
    fn mine(&self, send: &SendArtifact, succeeded: bool) {
        let mut view = self.view.lock().unwrap();
        view.latest = NONCE + 1;
        view.mined.insert(hash(send), succeeded);
    }

    async fn poll(&self) -> BTreeMap<String, TransactionStatus> {
        self.service
            .poll_pending_transactions(Chain::Ethereum)
            .await
            .unwrap()
            .into_iter()
            .map(|change| (change.id, change.new_status))
            .collect()
    }

    async fn status(&self, send: &SendArtifact) -> (TransactionStatus, Option<TransactionFailure>) {
        status(&self.service, &send.id).await
    }

    /// The pending transactions the history snapshot offers a cancel of,
    /// each with whether it offers a speed-up too.
    async fn offered(&self) -> Vec<(String, bool)> {
        self.service
            .transaction_snapshot()
            .await
            .unwrap()
            .replaceable
            .into_iter()
            .map(|send| (send.transaction_id, send.can_speed_up))
            .collect()
    }
}

async fn status(
    service: &WalletService,
    id: &str,
) -> (TransactionStatus, Option<TransactionFailure>) {
    let record = service.history_record(id).await.unwrap().unwrap();
    (record.status, record.failure_reason)
}

fn hash(send: &SendArtifact) -> String {
    send.transaction_hash.clone().unwrap()
}

fn replaced_by(send: &SendArtifact) -> (TransactionStatus, Option<TransactionFailure>) {
    (
        TransactionStatus::Failed,
        Some(TransactionFailure::Replaced {
            transaction_hash: hash(send),
        }),
    )
}

fn used_elsewhere() -> (TransactionStatus, Option<TransactionFailure>) {
    (
        TransactionStatus::Failed,
        Some(TransactionFailure::NonceUsedElsewhere),
    )
}

/// The replaced send is mined after all: the poll, which reads only its
/// replacement, finds the nonce used, confirms the send with its block and
/// fee, and fails the replacement for it. Settled, nothing more changes.
#[tokio::test]
async fn a_replaced_send_that_is_mined_fails_its_replacement() {
    let account = Account::new().await;
    let (original, replacement) = account.replaced().await;
    assert!(account.poll().await.is_empty());
    assert_eq!(account.status(&original).await, replaced_by(&replacement));

    account.mine(&original, true);
    account.service.status_trackers.write().await.clear();
    assert_eq!(
        account.poll().await,
        BTreeMap::from([
            (original.id.clone(), TransactionStatus::Confirmed),
            (replacement.id.clone(), TransactionStatus::Failed),
        ])
    );
    assert_eq!(
        account.status(&original).await,
        (TransactionStatus::Confirmed, None)
    );
    let record = account
        .service
        .history_record(&original.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.receipt_block_number, Some(0x50));
    assert_eq!(record.receipt_network_fee.as_deref(), Some("0.000021"));
    assert_eq!(account.status(&replacement).await, replaced_by(&original));
    assert!(account.poll().await.is_empty());
}

/// The replacement is mined, and the send it replaced stays failed for it:
/// where it fails when it runs too, since it used the nonce.
#[tokio::test]
async fn a_replacement_that_is_mined_keeps_the_send_it_replaced_failed() {
    for (succeeded, settled) in [
        (true, (TransactionStatus::Confirmed, None)),
        (
            false,
            (
                TransactionStatus::Failed,
                Some(TransactionFailure::ExecutionFailed),
            ),
        ),
    ] {
        let account = Account::new().await;
        let (original, replacement) = account.replaced().await;
        account.mine(&replacement, succeeded);
        account.poll().await;
        assert_eq!(account.status(&replacement).await, settled);
        assert_eq!(account.status(&original).await, replaced_by(&replacement));
    }
}

/// Neither is mined and the nonce is used: both are failed, but only once
/// the block that used it is finalized at every node asked, or lies 64
/// blocks down at one that has no finalized block.
#[tokio::test]
async fn a_nonce_used_outside_the_wallet_closes_every_send_at_it() {
    let account = Account::new().await;
    let (original, replacement) = account.replaced().await;
    let lagging = Shared::default();
    {
        let mut lagging = lagging.lock().unwrap();
        (lagging.latest, lagging.finalized) = (NONCE + 1, Some(NONCE));
    }
    let second = node(lagging.clone()).await;
    let service = Account::open(
        &account.database,
        &account.secrets,
        &[&account.server, &second],
    )
    .await;
    let poll = || async {
        service.status_trackers.write().await.clear();
        service
            .poll_pending_transactions(Chain::Ethereum)
            .await
            .unwrap()
            .len()
    };
    {
        let mut view = account.view.lock().unwrap();
        (view.latest, view.finalized) = (NONCE + 1, Some(NONCE + 1));
    }
    assert_eq!(poll().await, 0);
    assert_eq!(account.status(&original).await, replaced_by(&replacement));
    assert_eq!(
        account.status(&replacement).await,
        (TransactionStatus::Pending, None)
    );

    lagging.lock().unwrap().finalized = None;
    assert_eq!(poll().await, 0, "used less than 64 blocks down");
    lagging.lock().unwrap().deep = NONCE + 1;
    assert_eq!(poll().await, 1);
    assert_eq!(account.status(&original).await, used_elsewhere());
    assert_eq!(account.status(&replacement).await, used_elsewhere());
}

/// The nonce is used at the one node that answers while the wallet's other
/// node is unreachable: nothing is closed on that node's word, which stands
/// only where the network has no other.
#[tokio::test]
async fn one_node_of_two_does_not_close_a_send_whose_nonce_is_used() {
    let account = Account::new().await;
    let (_, replacement) = account.replaced().await;
    {
        let mut view = account.view.lock().unwrap();
        (view.latest, view.finalized) = (NONCE + 1, Some(NONCE + 1));
    }
    let refusing = MockServer::start().await;
    for (nodes, closed) in [
        (vec![&account.server, &refusing], false),
        (vec![&account.server], true),
    ] {
        let service = Account::open(&account.database, &account.secrets, &nodes).await;
        service
            .poll_pending_transactions(Chain::Ethereum)
            .await
            .unwrap();
        assert_eq!(
            account.status(&replacement).await == used_elsewhere(),
            closed,
            "{} nodes",
            nodes.len()
        );
    }
}

/// One node has the send reverted and the other never has it. Each says that
/// it was not paid, but the second only once it has finalized the block that
/// used the nonce: the send stays pending until then, and fails after it.
#[tokio::test]
async fn a_send_one_node_failed_and_another_never_has_closes_with_its_nonce() {
    let account = Account::new().await;
    let send = account.send("1", 10).await;
    account.mine(&send, false);
    account.view.lock().unwrap().finalized = Some(NONCE + 1);
    let without = Shared::default();
    {
        let mut without = without.lock().unwrap();
        (without.latest, without.finalized) = (NONCE + 1, Some(NONCE));
    }
    let second = node(without.clone()).await;
    let service = Account::open(
        &account.database,
        &account.secrets,
        &[&account.server, &second],
    )
    .await;
    for (finalized, expected) in [
        (NONCE, (TransactionStatus::Pending, None)),
        (
            NONCE + 1,
            (
                TransactionStatus::Failed,
                Some(TransactionFailure::ExecutionFailed),
            ),
        ),
    ] {
        without.lock().unwrap().finalized = Some(finalized);
        service.status_trackers.write().await.clear();
        service
            .poll_pending_transactions(Chain::Ethereum)
            .await
            .unwrap();
        assert_eq!(status(&service, &send.id).await, expected);
    }
}

/// What settles the sends is all in the store: a service opened again on
/// it, after the replaced send was mined, confirms that send and fails its
/// replacement on a recheck of either.
#[tokio::test]
async fn a_replaced_send_is_settled_after_a_restart() {
    let account = Account::new().await;
    let (original, replacement) = account.replaced().await;
    account.mine(&original, true);
    let reopened = Account::open(&account.database, &account.secrets, &[&account.server]).await;
    let change = reopened
        .recheck_transaction_status(replacement.id.clone())
        .await
        .unwrap();
    assert_eq!(
        (change.old_status, change.new_status, change.status_changed),
        (TransactionStatus::Pending, TransactionStatus::Failed, true)
    );
    assert_eq!(
        status(&reopened, &original.id).await,
        (TransactionStatus::Confirmed, None)
    );
    assert_eq!(
        status(&reopened, &replacement.id).await,
        replaced_by(&original)
    );
    let again = reopened
        .recheck_transaction_status(original.id.clone())
        .await
        .unwrap();
    assert!(!again.status_changed);
}

/// A send signed elsewhere is settled with the one that replaces it, by the
/// nonce its signed bytes proved when the replacement was drafted.
#[tokio::test]
async fn a_send_signed_elsewhere_is_replaced_at_its_proven_nonce() {
    let account = Account::new().await;
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/evm-signed-transactions.json"
    ))
    .unwrap();
    let signed = fixture["transactions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["name"] == "eip1559")
        .unwrap()
        .clone();
    // This node serves the pending transaction's bytes; the account's own
    // knows nothing of it.
    let fields = signed["fields"].clone();
    let raw = signed["raw"].clone();
    Mock::given(any())
        .and(move |request: &Request| {
            request
                .body_json::<Value>()
                .is_ok_and(|call| call["method"] == "eth_getRawTransactionByHash")
        })
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"jsonrpc":"2.0","id":1,"result":raw})),
        )
        .with_priority(1)
        .mount(&account.server)
        .await;
    let record: TransactionRecord = serde_json::from_value(json!({
        "id": "elsewhere", "walletId": "w", "kind": "send", "status": "pending",
        "walletName": "Wallet", "assetDisplayName": "Ether", "symbol": "ETH",
        "chainId": "ethereum", "deploymentId": "ethereum:native", "amount": "0.123456789012",
        "address": fields["to"], "transactionHash": signed["hash"], "createdAtUnix": 1234.0
    }))
    .unwrap();
    account
        .service
        .upsert_history_records(vec![record])
        .await
        .unwrap();
    let draft = account
        .service
        .replacement_draft("elsewhere".into(), false)
        .await
        .unwrap();
    assert_eq!(draft.nonce, NONCE as i64);
    let replacement = account.send(&draft.amount, 20).await;
    assert_eq!(
        status(&account.service, "elsewhere").await,
        replaced_by(&replacement)
    );
}

/// A send every node refused, and none knows, is cancelled at its nonce
/// from the bytes signed here, which no node is asked for: the cancel, once
/// a node takes it, has replaced the send.
#[tokio::test]
async fn a_send_every_node_refused_is_cancelled_at_its_nonce() {
    let account = Account::new().await;
    account.view.lock().unwrap().refuses = true;
    let refused = account.send("1", 10).await;
    assert_eq!(refused.attempts[0].outcome, SubmissionOutcome::Uncertain);
    account.view.lock().unwrap().refuses = false;
    let cancel = account.cancel(&refused).await;
    assert_eq!(account.status(&refused).await, replaced_by(&cancel));
    assert_eq!(
        account.status(&cancel).await,
        (TransactionStatus::Pending, None)
    );
}

/// A revocation no node took holds its nonce like any send, so it is offered
/// a cancel, and no speed-up, which would pay the token's contract instead
/// of calling it. The cancel is made from the bytes signed here and, mined,
/// leaves the revocation failed.
#[tokio::test]
async fn a_stuck_revocation_is_cancelled_and_not_sped_up() {
    let account = Account::new().await;
    account.view.lock().unwrap().refuses = true;
    let built = account
        .service
        .build_approval_revocation(
            "w".into(),
            format!("0x{}", "aa".repeat(20)),
            format!("0x{}", "11".repeat(20)),
            crate::service::ApprovalKind::Allowance,
        )
        .await
        .unwrap();
    let revocation = account.submit(built).await;
    let record = account
        .service
        .history_record(&revocation.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        record.kind,
        crate::store::wallet_domain::TransactionKind::RevokeApproval
    );
    assert_eq!(account.offered().await, [(revocation.id.clone(), false)]);
    let refusal = account
        .service
        .replacement_draft(revocation.id.clone(), false)
        .await
        .unwrap_err();
    assert_eq!(
        refusal.to_string(),
        format!(
            "Transaction {} does more than pay its recipient, so it cannot be sped up; cancel it instead.",
            hash(&revocation)
        )
    );
    account.view.lock().unwrap().refuses = false;
    let cancel = account.cancel(&revocation).await;
    assert_eq!(account.status(&revocation).await, replaced_by(&cancel));
    account.mine(&cancel, true);
    account.poll().await;
    assert_eq!(
        account.status(&cancel).await,
        (TransactionStatus::Confirmed, None)
    );
    assert_eq!(account.status(&revocation).await, replaced_by(&cancel));
    assert!(account.offered().await.is_empty());
}

/// A speed-up is offered for what the stored send does, which its record
/// need not say: with one record, a coin send is offered it, and not once
/// the stored send calls with data (no build stores a coin send that does,
/// so the row is altered here) or cannot be read. Where no send is stored,
/// the record decides. A cancel is offered each time.
#[tokio::test]
async fn a_speed_up_is_offered_only_for_a_send_that_does_nothing_but_pay() {
    let account = Account::new().await;
    let id = account.send("1", 10).await.id;
    let store = rusqlite::Connection::open(&account.database).unwrap();
    let change = |sql: &str| assert_eq!(store.execute(sql, [&id]).unwrap(), 1, "{sql}");
    assert_eq!(account.offered().await, [(id.clone(), true)]);
    change(
        "UPDATE send_artifacts SET payload=
         json_set(payload,'$.prepared.Evm.data',json('[208,227,13,176]')) WHERE id=?1",
    );
    assert_eq!(account.offered().await, [(id.clone(), false)]);
    change("UPDATE send_artifacts SET payload=json_remove(payload,'$.prepared') WHERE id=?1");
    assert_eq!(account.offered().await, [(id.clone(), false)]);
    store
        .execute("DELETE FROM send_reservations WHERE artifact_id=?1", [&id])
        .unwrap();
    change("DELETE FROM send_artifacts WHERE id=?1");
    assert_eq!(account.offered().await, [(id.clone(), true)]);
}
