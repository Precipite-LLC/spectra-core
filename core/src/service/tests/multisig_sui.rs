//! A Sui multisig account watched from its policy (`sui-multisig.json`): the
//! wallets here that hold its members' keys, the token a session pays, which
//! the network names, and the objects it spends and its last epoch, read
//! again before a signature and before execution.

use super::*;
use crate::api::sui_graphql::node as graphql;
use crate::secrets::backends::InMemorySecretStore;
use crate::secrets::wallet::store_seed_phrase;
use serde_json::Value;
use std::sync::Mutex;
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

/// The token of the SDK's token transfers, and its objects there.
const TOKEN: &str =
    "0x7777777777777777777777777777777777777777777777777777777777777777::usdx::USDX";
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
/// its other coin objects, each an id, a version, a type and a balance, the
/// decimals every token states, the epoch, a transaction's effects once it executed one, and every method
/// asked. It refuses to execute any itself.
struct Node {
    coins: bool,
    version: u64,
    tokens: Vec<(String, u64, String, u64)>,
    decimals: u8,
    epoch: u64,
    effects: Value,
    operations: Vec<String>,
}

/// The objects of [`TOKEN`] the SDK's transfers spend, holding `balances`.
fn token_objects<const N: usize>(balances: [u64; N]) -> Vec<(String, u64, String, u64)> {
    ["44", "55"]
        .into_iter()
        .zip(8..)
        .zip(balances)
        .map(|((id, version), balance)| {
            (
                format!("0x{}", id.repeat(32)),
                version,
                TOKEN.into(),
                balance,
            )
        })
        .collect()
}

async fn node() -> (MockServer, Arc<Mutex<Node>>) {
    let live = Arc::new(Mutex::new(Node {
        coins: true,
        version: 7,
        tokens: Vec::new(),
        decimals: 6,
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
                "CoinMetadata" => graphql::metadata(live.decimals),
                "Object" => {
                    let (id, version, coin_type, balance) = live
                        .tokens
                        .iter()
                        .find(|(id, ..)| variables["id"] == *id)
                        .expect("the object of a token transfer");
                    graphql::owned(
                        graphql::coin(id, *version, coin_type, *balance),
                        account.as_str().unwrap(),
                    )
                }
                "Objects" => {
                    assert_eq!(variables["owner"], account);
                    let gas = (
                        format!("0x{}", "33".repeat(32)),
                        live.version,
                        "0x2::sui::SUI".to_string(),
                        200_000_000,
                    );
                    graphql::objects(
                        account.as_str().unwrap(),
                        live.coins
                            .then_some(&gas)
                            .into_iter()
                            .chain(&live.tokens)
                            .map(|(id, version, coin_type, balance)| {
                                graphql::coin(id, *version, coin_type, *balance)
                            })
                            .filter(|coin| coin["contents"]["type"]["repr"] == variables["type"])
                            .collect(),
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

/// A session of `amount` of [`TOKEN`].
async fn pay_token(
    service: &WalletService,
    amount: &str,
) -> Result<MultisigSession, SpectraBridgeError> {
    service
        .create_multisig(
            "vault".into(),
            MultisigSpend {
                asset: Some(TOKEN.into()),
                to_address: fixture()["transaction"]["recipient"]
                    .as_str()
                    .unwrap()
                    .into(),
                amount: amount.into(),
                fee_rate: None,
                expires_in_secs: None,
                memo: None,
            },
        )
        .await
}

/// A token is paid out of the account's own objects of it, in one or in two,
/// by the transaction the SDK builds, which the SDK's own signature
/// completes; the review and the history name the token.
#[tokio::test]
async fn a_token_session_is_the_transfer_the_sdk_signs() {
    use crate::service::multisig::record_tests::{record, submit_unanswered, track};
    for (balances, vector) in [([3_000_000, 1_000_000], 0), ([2_000_000, 1_000_000], 1)] {
        let vector = fixture()["token_transfers"][vector].clone();
        let (server, live) = node().await;
        let (service, _database) = wallets(server.uri()).await;
        assert!(
            service
                .multisig_account("vault".into())
                .await
                .unwrap()
                .pays_tokens
        );
        track(&service, Chain::Sui, TOKEN, 6).await;
        live.lock().unwrap().tokens = token_objects(balances);
        let created = pay_token(&service, "2.5").await.unwrap();
        let data: Value = serde_json::from_str(&created.data).unwrap();
        assert_eq!(
            data,
            json!({"transaction": vector["raw_base64"], "signatures": []})
        );
        assert_eq!(json!(created.transaction_id), vector["digest"]);
        let [output] = created.outputs.as_slice() else {
            panic!("{created:?}");
        };
        assert_eq!(output.asset.as_deref(), Some(TOKEN));
        assert_eq!(output.symbol.as_deref(), Some("TEST"));
        assert_eq!(output.value, "2500000");
        sign(&service, &created).await.unwrap();
        let joined = service
            .import_multisig(
                "vault".into(),
                json!({"transaction": vector["raw_base64"],
                    "signatures": [vector["partial_signatures"][1]]})
                .to_string(),
            )
            .await
            .unwrap();
        assert_eq!(joined.id, created.id);
        assert!(joined.complete);
        submit_unanswered(&service, &joined).await;
        let sent = record(&service, &joined).await;
        assert_eq!(
            (sent.symbol.as_str(), sent.amount.as_str()),
            ("TEST", "2.5")
        );
    }
}

/// Which token a transaction from another member pays is what the network
/// says its objects are, whatever the member's file claims, and one whose
/// objects are not all of it, or are no longer the account's, is not taken.
#[tokio::test]
async fn a_token_session_read_from_a_member_is_named_by_the_network() {
    use crate::service::multisig::record_tests::track;
    let (server, live) = node().await;
    let (service, _database) = wallets(server.uri()).await;
    let vector = fixture()["token_transfers"][1].clone();
    let shared = json!({"transaction": vector["raw_base64"],
        "signatures": [vector["partial_signatures"][1]]});
    let import = async |data: &Value| {
        service
            .import_multisig("vault".into(), data.to_string())
            .await
            .map_err(|error| error.to_string())
    };
    live.lock().unwrap().tokens = token_objects([2_000_000, 1_000_000]);
    let mut claims = shared.clone();
    claims["coinType"] = json!("0x2::sui::SUI");
    assert_eq!(
        import(&claims).await.unwrap_err(),
        "Not a Sui multisig session."
    );
    let other = format!("0x{}::other::OTHER", "78".repeat(32));
    live.lock().unwrap().tokens[1].2 = other.clone();
    let refusal = import(&shared).await.unwrap_err();
    assert!(refusal.contains("coin object"), "{refusal}");
    live.lock().unwrap().tokens[1].2 = TOKEN.into();
    live.lock().unwrap().tokens[1].1 = 10;
    let refusal = import(&shared).await.unwrap_err();
    assert!(refusal.contains("coin object"), "{refusal}");
    live.lock().unwrap().tokens[1].1 = 9;

    // Not on this wallet's list, it is said not to be known here.
    let read = import(&shared).await.unwrap();
    assert_eq!(read.outputs[0].asset.as_deref(), Some(TOKEN));
    assert_eq!(read.outputs[0].symbol, None);
    let warnings = &read.outputs[0].warnings;
    assert!(
        warnings.iter().any(|warning| warning
            .to_string()
            .contains("not a token this wallet tracks")),
        "{warnings:?}"
    );
    assert_eq!(read.signed_weight, 1);
    service.discard_multisig(read.id).await.unwrap();
    // The same bytes over objects of another coin pay that coin.
    for token in &mut live.lock().unwrap().tokens {
        token.2 = other.clone();
    }
    track(&service, Chain::Sui, TOKEN, 6).await;
    let read = import(&shared).await.unwrap();
    assert_eq!(read.outputs[0].asset, Some(other));
    assert_eq!(read.outputs[0].symbol, None);
}

/// Refused: a token the wallet does not track, one whose network states
/// other decimals than the list, and more than its objects hold.
#[tokio::test]
async fn a_token_session_the_account_cannot_pay_as_reviewed_is_not_built() {
    use crate::service::multisig::record_tests::track;
    let (server, live) = node().await;
    let (service, _database) = wallets(server.uri()).await;
    live.lock().unwrap().tokens = token_objects([2_000_000, 1_000_000]);
    let refusal = async |amount: &str| pay_token(&service, amount).await.unwrap_err().to_string();
    let untracked = refusal("1").await;
    assert!(
        untracked.contains("is not a token this wallet tracks"),
        "{untracked}"
    );
    track(&service, Chain::Sui, TOKEN, 9).await;
    let decimals = refusal("0.001").await;
    assert!(decimals.contains("decimals do not match"), "{decimals}");
    track(&service, Chain::Sui, TOKEN, 6).await;
    let short = refusal("3.000001").await;
    assert_eq!(
        short,
        format!(
            "A multisig account pays only with {TOKEN} in coin objects, and this one's hold too little."
        )
    );
    assert!(
        service
            .multisig_sessions("vault".into())
            .await
            .unwrap()
            .is_empty()
    );
}

/// The objects a token transfer pays with are read again, as its gas is.
#[tokio::test]
async fn a_token_transfer_whose_coin_changed_is_neither_signed_nor_executed() {
    use crate::service::multisig::record_tests::track;
    let (server, live) = node().await;
    let (service, _database) = wallets(server.uri()).await;
    track(&service, Chain::Sui, TOKEN, 6).await;
    live.lock().unwrap().tokens = token_objects([3_000_000]);
    let created = pay_token(&service, "2.5").await.unwrap();
    live.lock().unwrap().tokens[0].1 = 9;
    let refusal = sign(&service, &created).await.unwrap_err().to_string();
    assert!(refusal.contains("coin object"), "{refusal}");
    live.lock().unwrap().tokens[0].1 = 8;
    sign(&service, &created).await.unwrap();
    let vector = fixture()["token_transfers"][0].clone();
    service
        .import_multisig(
            "vault".into(),
            json!({"transaction": vector["raw_base64"],
                "signatures": [vector["partial_signatures"][1]]})
            .to_string(),
        )
        .await
        .unwrap();
    live.lock().unwrap().tokens.clear();
    let refusal = service
        .submit_multisig(created.id.clone())
        .await
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("coin object"), "{refusal}");
    assert!(
        !live
            .lock()
            .unwrap()
            .operations
            .iter()
            .any(|operation| operation == "Execute")
    );
}
