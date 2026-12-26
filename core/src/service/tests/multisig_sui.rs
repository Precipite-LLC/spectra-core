//! A Sui multisig account watched from its policy (`sui-multisig.json`): the
//! wallets here that hold its members' keys, and the gas a session pays with
//! and its last epoch, read again before a signature and before execution.

use super::*;
use crate::api::sui_graphql::node as graphql;
use crate::secrets::backends::InMemorySecretStore;
use crate::secrets::wallet::store_seed_phrase;
use serde_json::Value;
use std::sync::Mutex;
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

const OUTSIDER: &str = "zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo wrong";

fn fixture() -> Value {
    serde_json::from_str(include_str!("../../../tests/fixtures/sui-multisig.json")).unwrap()
}

fn policy() -> String {
    let fixture = fixture();
    let keys = fixture["keys"].as_array().unwrap();
    json!({"threshold": fixture["multisig"]["threshold"], "publicKeys": keys
        .iter()
        .map(|key| json!({"publicKey": key["sui_public_key"], "weight": key["weight"]}))
        .collect::<Vec<_>>()})
    .to_string()
}

/// What the loopback node holds: the version of the account's one gas coin,
/// the epoch, a transaction's effects once it executed one, and every method
/// asked. It refuses to execute any itself.
struct Node {
    coins: bool,
    version: u64,
    epoch: u64,
    effects: Value,
    operations: Vec<String>,
}

async fn node() -> (MockServer, Arc<Mutex<Node>>) {
    let live = Arc::new(Mutex::new(Node {
        coins: true,
        version: 7,
        epoch: 10,
        effects: Value::Null,
        operations: Vec::new(),
    }));
    let state = live.clone();
    let account = fixture()["multisig"]["address"].clone();
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(move |request: &Request| {
            let (operation, variables) = graphql::operation(request);
            let mut live = state.lock().unwrap();
            live.operations.push(operation.clone());
            graphql::respond(match operation.as_str() {
                "Chain" => graphql::chain(Chain::Sui),
                "Epoch" => graphql::epoch(live.epoch, 1000),
                "Status" => json!({"transactionEffects": live.effects}),
                "Between" => graphql::between(live.effects.clone(), live.epoch, 0),
                "Execute" => return ResponseTemplate::new(400),
                "Objects" => {
                    assert_eq!(variables["owner"], account);
                    let coin = graphql::coin(
                        &format!("0x{}", "33".repeat(32)),
                        live.version,
                        "0x2::sui::SUI",
                        200_000_000,
                    );
                    graphql::objects(
                        account.as_str().unwrap(),
                        live.coins.then_some(coin).into_iter().collect(),
                    )
                }
                other => panic!("unexpected {other}"),
            })
        })
        .mount(&server)
        .await;
    (server, live)
}

/// The watched account; `signer0`, holding its Ed25519 member's phrase; a
/// wallet whose phrase holds none of its keys; and a watched wallet at its
/// secp256k1 member's own address.
async fn wallets(endpoint: String) -> (Arc<WalletService>, crate::test_support::TempPath) {
    let service = WalletService::serving(vec![ChainEndpoints {
        capabilities: EndpointCapability::ALL.to_vec(),
        chain_id: Chain::Sui,
        endpoints: vec![endpoint],
    }])
    .unwrap();
    let db = crate::test_support::temp_path("sui-multisig.sqlite");
    service.opened(db.to_string_lossy().into()).await.unwrap();
    let secrets = Arc::new(InMemorySecretStore::new());
    service.set_secret_store(secrets.clone());
    let fixture = fixture();
    let mut vault = WalletState::single_address(
        "vault",
        "Vault",
        Chain::Sui,
        fixture["multisig"]["address"].as_str().unwrap(),
        None,
        true,
    );
    vault.multisig_policy = Some(policy());
    let path = fixture["keys"][0]["path"].as_str().unwrap();
    let mut wallets = vec![
        vault,
        WalletState::single_address(
            "watched-k1",
            "Watched",
            Chain::Sui,
            fixture["keys"][1]["address"].as_str().unwrap(),
            None,
            true,
        ),
    ];
    for (id, phrase) in [
        ("signer0", fixture["keys"][0]["phrase"].as_str().unwrap()),
        ("outsider", OUTSIDER),
    ] {
        let address = crate::derivation::dispatch::derive_for_chain(
            Chain::Sui,
            phrase,
            path,
            None,
            None,
            None,
            crate::derivation::types::Wants::ADDRESS,
        )
        .unwrap()
        .address
        .unwrap();
        wallets.push(WalletState::single_address(
            id,
            id,
            Chain::Sui,
            address,
            Some(path.into()),
            false,
        ));
        store_seed_phrase(&*secrets, id, phrase, &Default::default(), None).unwrap();
    }
    assert_eq!(
        wallets[2].address.as_deref(),
        fixture["keys"][0]["address"].as_str()
    );
    for wallet in wallets {
        service.upsert_wallet(wallet).await.unwrap();
    }
    (service, db)
}

#[tokio::test]
async fn a_member_key_a_wallet_here_holds_is_named_by_that_wallet() {
    let (server, _) = node().await;
    let (service, _database) = wallets(server.uri()).await;
    let account = service.multisig_account("vault".into()).await.unwrap();
    let [permission] = account.permissions.as_slice() else {
        panic!("{account:?}");
    };
    // Only a wallet with keys at the member's own address signs as it: not
    // a watched one, nor one holding another phrase.
    assert_eq!(
        permission
            .signers
            .iter()
            .map(|signer| (signer.weight, signer.wallet_id.as_deref()))
            .collect::<Vec<_>>(),
        [(1, Some("signer0")), (1, None), (2, None)]
    );
    assert_eq!(account.signer_wallet_ids, ["signer0"]);
}

/// The session of the transaction the SDK signed.
async fn create(service: &WalletService) -> MultisigSession {
    create_for(service, None).await
}

/// [`create`], to gather signatures for `expires_in_secs`.
async fn create_for(service: &WalletService, expires_in_secs: Option<u64>) -> MultisigSession {
    service
        .create_multisig(
            "vault".into(),
            MultisigSpend {
                asset: None,
                to_address: fixture()["transaction"]["recipient"]
                    .as_str()
                    .unwrap()
                    .into(),
                amount: "0.001".into(),
                fee_rate: None,
                expires_in_secs,
                memo: None,
            },
        )
        .await
        .unwrap()
}

/// The members may sign later than a draw on the address balance lasts, so an
/// account whose SUI is all there is told why it cannot pay.
#[tokio::test]
async fn an_account_without_coin_objects_opens_no_session() {
    let (server, live) = node().await;
    let (service, _db) = wallets(server.uri()).await;
    live.lock().unwrap().coins = false;
    let error = service
        .create_multisig(
            "vault".into(),
            MultisigSpend {
                asset: None,
                to_address: fixture()["transaction"]["recipient"]
                    .as_str()
                    .unwrap()
                    .into(),
                amount: "0.001".into(),
                fee_rate: None,
                expires_in_secs: None,
                memo: None,
            },
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("SUI in coin objects"), "{error}");
}

/// Sign `session` as its Ed25519 member.
async fn sign(
    service: &WalletService,
    session: &MultisigSession,
) -> Result<MultisigSession, SpectraBridgeError> {
    service
        .sign_multisig(
            session.id.clone(),
            session.review_digest.clone(),
            Some("signer0".into()),
            None,
        )
        .await
}

/// The secp256k1 member's signature of `session`, made by the SDK, which
/// completes it.
async fn join(service: &WalletService, session: &MultisigSession) -> MultisigSession {
    let fixture = fixture();
    let joined = service
        .import_multisig(
            "vault".into(),
            json!({"transaction": fixture["transaction"]["raw_base64"],
                "signatures": [fixture["partial_signatures"][1]["signature"]]})
            .to_string(),
        )
        .await
        .unwrap();
    assert_eq!(joined.id, session.id);
    assert!(joined.complete);
    joined
}

#[tokio::test]
async fn a_transfer_whose_gas_coin_changed_is_neither_signed_nor_executed() {
    let (server, live) = node().await;
    let (service, _database) = wallets(server.uri()).await;
    let created = create(&service).await;
    live.lock().unwrap().version = 8;
    let refusal = sign(&service, &created).await.unwrap_err().to_string();
    assert!(refusal.contains("gas object"), "{refusal}");
    assert_eq!(
        service
            .multisig_session(created.id.clone())
            .await
            .unwrap()
            .signed_weight,
        0
    );
    live.lock().unwrap().version = 7;
    sign(&service, &created).await.unwrap();
    join(&service, &created).await;
    live.lock().unwrap().version = 8;
    let refusal = service
        .submit_multisig(created.id.clone())
        .await
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("gas object"), "{refusal}");
    assert!(
        !live
            .lock()
            .unwrap()
            .operations
            .iter()
            .any(|operation| operation == "Execute")
    );
    let stored = service.multisig_session(created.id).await.unwrap();
    assert_eq!(stored.submitted_txid, None);
}

/// A submission is recorded before it is sent and followed by its digest,
/// though no server answered it.
#[tokio::test]
async fn a_submission_nobody_answered_is_followed_by_its_digest() {
    use crate::service::multisig::record_tests::{poll, submit_unanswered};
    use crate::store::wallet_domain::TransactionStatus;
    let (server, live) = node().await;
    let (service, _database) = wallets(server.uri()).await;
    let created = create(&service).await;
    sign(&service, &created).await.unwrap();
    let session = join(&service, &created).await;
    submit_unanswered(&service, &session).await;
    assert!(poll(&service, Chain::Sui).await.is_empty());
    live.lock().unwrap().effects = json!({"digest": session.transaction_id,
        "status": "SUCCESS", "checkpoint": {"sequenceNumber": 9}});
    assert_eq!(
        poll(&service, Chain::Sui).await,
        [TransactionStatus::Confirmed]
    );
    let shown = service.multisig_session(session.id).await.unwrap();
    assert_eq!(shown.submitted_txid, Some(session.transaction_id));
    assert_eq!(shown.notice, None);
}

/// A session takes signatures through its last epoch and no longer, a whole
/// day of them by default; its submission, not found once that epoch has
/// ended, never landed.
#[tokio::test]
async fn a_session_ends_with_its_last_epoch() {
    use crate::service::multisig::record_tests::{closes_as_expired, poll, submit_unanswered};
    let (server, live) = node().await;
    let (service, _database) = wallets(server.uri()).await;
    let longer = create_for(&service, Some(24 * 60 * 60 + 1)).await;
    assert_eq!(longer.expires_at_height, Some(12));
    let created = create(&service).await;
    assert_eq!(created.expires_at_height, Some(11));
    live.lock().unwrap().epoch = 12;
    let refusal = sign(&service, &created).await.unwrap_err().to_string();
    assert!(refusal.contains("expiration has passed"), "{refusal}");
    live.lock().unwrap().epoch = 11;
    sign(&service, &created).await.unwrap();
    let session = join(&service, &created).await;
    submit_unanswered(&service, &session).await;
    assert!(poll(&service, Chain::Sui).await.is_empty());
    live.lock().unwrap().epoch = 12;
    closes_as_expired(&service, &session).await;
}
