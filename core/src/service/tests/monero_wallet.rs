//! A Monero wallet's scan from its restore height, and the keys that never
//! leave the device: what the wallet reports before it has scanned, what a
//! sync refuses without sending anything but the daemon's own question, and
//! what a view key alone can do until its phrase is given.

use super::*;
use crate::derivation::import::{WalletImportCommit, WalletImportKind, WalletImportRequest};
use crate::secrets::backends::InMemorySecretStore;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

pub(in crate::service) const PASSWORD: &str = "monero-password";

fn fixture() -> serde_json::Value {
    serde_json::from_str(include_str!(
        "../../../tests/fixtures/monero-subaddresses.json"
    ))
    .unwrap()
}

pub(in crate::service) fn commit(
    chain: Chain,
    kind: WalletImportKind,
    name: &str,
) -> WalletImportCommit {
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

/// The fixture's phrase as a Monero wallet, sealed under `PASSWORD`, to
/// scan from `restore_height`.
fn phrase(restore_height: u64) -> WalletImportCommit {
    let mut phrase = commit(Chain::Monero, WalletImportKind::Phrase, "Phrase");
    phrase.seed_phrase = Some(fixture()["phrase"].as_str().unwrap().into());
    phrase.password = Some(PASSWORD.into());
    phrase.restore_height = Some(restore_height);
    phrase
}

/// A service whose Monero daemon is `daemon`.
pub(in crate::service) async fn service(
    daemon: &MockServer,
) -> (Arc<WalletService>, crate::test_support::TempPath) {
    let service = WalletService::serving(vec![ChainEndpoints {
        capabilities: EndpointCapability::ALL.to_vec(),
        chain_id: Chain::Monero,
        endpoints: vec![daemon.uri()],
    }])
    .unwrap();
    service.set_secret_store(Arc::new(InMemorySecretStore::new()));
    let database = crate::test_support::temp_path("monero-wallet.sqlite");
    service.opened(database.string()).await.unwrap();
    (service, database)
}

/// A synchronized stagenet daemon.
async fn stagenet_daemon() -> MockServer {
    let daemon = MockServer::start().await;
    Mock::given(any())
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"nettype": "stagenet", "synchronized": true})),
        )
        .mount(&daemon)
        .await;
    daemon
}

/// Only a Monero wallet, or a Zcash wallet restored from its phrase, scans
/// from a restore height; any other import naming one is refused before
/// anything is stored.
#[tokio::test]
async fn only_a_scanning_wallet_takes_a_restore_height() {
    let daemon = MockServer::start().await;
    let (service, _database) = service(&daemon).await;
    let mut bitcoin = commit(Chain::Bitcoin, WalletImportKind::Phrase, "Bitcoin");
    bitcoin.seed_phrase = Some(crate::derivation::phrase::test_phrase(Chain::Bitcoin).into());
    bitcoin.restore_height = Some(1);
    let refused = service.import_wallets(bitcoin).await.unwrap_err();
    assert!(
        refused.to_string().contains(
            "Only Monero wallets, and Zcash wallets restored from a phrase or watched by a viewing key, take a restore height"
        ),
        "{refused}"
    );
    assert!(service.app_state().await.wallets.is_empty());
}

/// Before its first scan a wallet reports the restore height it will scan
/// from. A sync without the wallet's password, or against a daemon on
/// another network, refuses having asked the daemon nothing but `get_info`,
/// so no key reaches it, and leaves that report as it was.
#[tokio::test]
async fn a_sync_refused_sends_no_key_and_changes_nothing() {
    let daemon = stagenet_daemon().await;
    let (service, _database) = service(&daemon).await;
    service.network_checks.forget();
    let wallet = service
        .import_wallets(phrase(3_000_000))
        .await
        .unwrap()
        .wallets
        .remove(0);
    assert_eq!(wallet.restore_height, Some(3_000_000));
    let status = || service.monero_sync_status(wallet.id.clone());
    let before = status().await.unwrap().unwrap();
    assert_eq!(
        (
            before.scanned_height,
            before.target_height,
            before.complete,
            before.spends_known
        ),
        (3_000_000, 0, false, true)
    );
    for password in [None, Some("wrong".to_string())] {
        let refused = service
            .sync_monero_wallet(wallet.id.clone(), password)
            .await
            .unwrap_err();
        assert!(
            refused.to_string().to_lowercase().contains("password"),
            "{refused}"
        );
    }
    assert!(daemon.received_requests().await.unwrap().is_empty());
    let refused = service
        .sync_monero_wallet(wallet.id.clone(), Some(PASSWORD.into()))
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("wrong network"), "{refused}");
    let asked: Vec<_> = daemon
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| {
            (
                request.method.to_string(),
                request.url.path().to_string(),
                request.body.clone(),
            )
        })
        .collect();
    assert_eq!(asked, [("POST".into(), "/get_info".into(), b"{}".to_vec())]);
    assert_eq!(
        serde_json::to_value(status().await.unwrap()).unwrap(),
        serde_json::to_value(Some(before)).unwrap()
    );
}

/// A phrase wallet and a view-only wallet both hand out the primary
/// address without the password: the view key is stored beside the
/// wallet. A view-only wallet knows nothing it spends, until its phrase
/// gives it its spend key in place, keeping its id and name.
#[tokio::test]
async fn a_view_key_receives_without_a_password_and_its_phrase_upgrades_it_in_place() {
    let daemon = MockServer::start().await;
    let (service, _database) = service(&daemon).await;
    let fixture = fixture();
    let mainnet = &fixture["networks"][0];
    let primary = mainnet["primary"].as_str().unwrap();
    let held = service
        .import_wallets(phrase(3_000_000))
        .await
        .unwrap()
        .wallets
        .remove(0);
    assert_eq!(
        service
            .receive_address(held.id.clone(), Chain::Monero, true)
            .await
            .unwrap()
            .as_deref(),
        Some(primary)
    );
    service
        .apply_state_command(StateCommand::RemoveWallet { wallet_id: held.id })
        .await
        .unwrap();

    let mut view = commit(
        Chain::Monero,
        WalletImportKind::WatchViewKey {
            address: Some(primary.into()),
            view_key: mainnet["private_view_key"].as_str().unwrap().into(),
        },
        "View",
    );
    view.restore_height = Some(3_000_000);
    let watched = service
        .import_wallets(view)
        .await
        .unwrap()
        .wallets
        .remove(0);
    assert!(watched.signing.is_watch_only());
    assert_eq!(
        service
            .receive_address(watched.id.clone(), Chain::Monero, true)
            .await
            .unwrap()
            .as_deref(),
        Some(primary)
    );
    let status = service
        .monero_sync_status(watched.id.clone())
        .await
        .unwrap()
        .unwrap();
    assert!(!status.spends_known && status.used_subaddresses.is_empty());

    let outcome = service.import_wallets(phrase(3_000_000)).await.unwrap();
    assert!(outcome.upgraded);
    let upgraded = &outcome.wallets[0];
    assert_eq!(
        (upgraded.id.as_str(), upgraded.name.as_str()),
        (watched.id.as_str(), "View")
    );
    assert!(!upgraded.signing.is_watch_only());
    assert_eq!(service.app_state().await.wallets.len(), 1);
    assert!(
        service
            .monero_sync_status(watched.id)
            .await
            .unwrap()
            .unwrap()
            .spends_known
    );
    assert!(daemon.received_requests().await.unwrap().is_empty());
}

#[test]
fn real_daemon_fixture_keeps_keys_local_and_binds_reviewed_content() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/monero-local.json")).unwrap();
    let private = crate::derivation::dispatch::derive_for_chain(
        crate::registry::Chain::Monero,
        crate::derivation::phrase::test_phrase(crate::registry::Chain::Monero),
        "",
        None,
        None,
        None,
        crate::derivation::types::Wants::ALL,
    )
    .unwrap()
    .private_key_hex
    .unwrap();
    let key = cache_key(
        fixture["wallet_id"].as_str().unwrap(),
        &hex::decode(private.as_str()).unwrap()[32..],
    );
    let wallet: LocalWallet = serde_json::from_str(
        &crate::secrets::seed_envelope::decrypt(
            fixture["cache"].as_str().unwrap().as_bytes(),
            &key,
        )
        .unwrap(),
    )
    .unwrap();
    let prepared: PreparedMoneroTransaction =
        serde_json::from_value(fixture["prepared"].clone()).unwrap();
    assert!(wallet.balance().unwrap() > prepared.payments[0].amount + prepared.fee);
    let raw = hex::decode(fixture["accepted_raw"].as_str().unwrap()).unwrap();
    let accepted = ::monero_wallet::transaction::Transaction::read(&mut raw.as_slice()).unwrap();
    assert_eq!(hex::encode(accepted.hash()), fixture["txid"]);
    let (raw, hash) = prepared.sign(&private, &key, &wallet).unwrap();
    let raw = hex::decode(raw).unwrap();
    let signed = ::monero_wallet::transaction::Transaction::read(&mut raw.as_slice()).unwrap();
    assert_eq!(hash, hex::encode(signed.hash()));
    assert_eq!(signed.prefix(), accepted.prefix());
    let mut changed = prepared.clone();
    changed.payments[0].amount += 1;
    assert!(changed.sign(&private, &key, &wallet).is_err());
    changed = prepared.clone();
    changed.payments[0].address.push('1');
    assert!(changed.sign(&private, &key, &wallet).is_err());
    changed = prepared.clone();
    changed.account = 1;
    assert!(changed.sign(&private, &key, &wallet).is_err());
    changed = prepared.clone();
    changed.fee -= 10_000;
    assert!(changed.sign(&private, &key, &wallet).is_err());
    // An output of the wallet's that the plan does not spend, or one of
    // those it spends left unnamed.
    let unspent = wallet.outputs.iter().filter(|output| !output.spent);
    let other = unspent
        .filter_map(|output| output.key_image.clone())
        .find(|image| !prepared.input_key_images.contains(image));
    changed = prepared.clone();
    changed.input_key_images = other.into_iter().collect();
    assert!(changed.sign(&private, &key, &wallet).is_err());
    assert!(prepared.sign(&private, &[0; 32], &wallet).is_err());
    let mut spent = wallet.clone();
    for o in &mut spent.outputs {
        o.spent = true;
    }
    assert!(prepared.sign(&private, &key, &spent).is_err());
    let mut locked = wallet.clone();
    locked.next_height = locked.restore_height + 1;
    assert_eq!(locked.balance().unwrap(), 0);
    assert!(prepared.sign(&private, &key, &locked).is_err());
}

/// A cancel spends every output of the send it cancels, in the same rings,
/// back to the wallet, and is signed as any send. Rings of its own would
/// share little with the send's but the outputs really spent.
#[tokio::test]
async fn a_cancel_spends_the_same_outputs_in_the_same_rings() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/monero-local.json")).unwrap();
    let private = fixture_private();
    let view = &hex::decode(private.as_str()).unwrap()[32..];
    let key = cache_key(fixture["wallet_id"].as_str().unwrap(), view);
    let wallet = fixture_wallet();
    let send: PreparedMoneroTransaction =
        serde_json::from_value(fixture["prepared"].clone()).unwrap();
    let pair = monero_local::ScanKeys::signing(Chain::Monero, &private)
        .unwrap()
        .view
        .pair()
        .unwrap();
    let rate = ::monero_wallet::interface::FeeRate::new(20_000, 10_000).unwrap();
    let cancel = monero_local::prepare_cancel(&wallet, &pair, &send, rate, &key)
        .await
        .unwrap();
    assert_eq!(cancel.input_key_images, send.input_key_images);
    assert_eq!(cancel.payments[0].address, wallet.sender);
    assert_eq!(
        cancel.plan(&key).unwrap().inputs,
        send.plan(&key).unwrap().inputs,
        "each output, its decoys and their order"
    );
    let held: u64 = send
        .plan(&key)
        .unwrap()
        .inputs
        .iter()
        .map(|input| input.commitment().amount)
        .sum();
    let back = cancel.payments[0].amount;
    assert!(back + cancel.fee <= held && back > held - 2 * cancel.fee);
    let (raw, hash) = cancel.sign(&private, &key, &wallet).unwrap();
    assert_ne!(hash, fixture["txid"]);
    let raw = hex::decode(raw).unwrap();
    let signed = ::monero_wallet::transaction::Transaction::read(&mut raw.as_slice()).unwrap();
    let sent = hex::decode(fixture["accepted_raw"].as_str().unwrap()).unwrap();
    let sent = ::monero_wallet::transaction::Transaction::read(&mut sent.as_slice()).unwrap();
    assert_eq!(hash, hex::encode(signed.hash()));
    assert_eq!(hex::encode(sent.hash()), fixture["txid"]);
    assert_eq!(signed.prefix().inputs, sent.prefix().inputs);
}

/// The key derived from the stored plan is the one the daemon-accepted
/// transaction was built with, and proves exactly the payment.
#[test]
fn the_tx_key_proves_the_payment_the_daemon_accepted() {
    use curve25519_dalek::{constants::ED25519_BASEPOINT_TABLE, scalar::Scalar as Dalek};
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/monero-local.json")).unwrap();
    let private = crate::derivation::dispatch::derive_for_chain(
        crate::registry::Chain::Monero,
        crate::derivation::phrase::test_phrase(crate::registry::Chain::Monero),
        "",
        None,
        None,
        None,
        crate::derivation::types::Wants::ALL,
    )
    .unwrap()
    .private_key_hex
    .unwrap();
    let key = cache_key(
        fixture["wallet_id"].as_str().unwrap(),
        &hex::decode(&private).unwrap()[32..],
    );
    let prepared: PreparedMoneroTransaction =
        serde_json::from_value(fixture["prepared"].clone()).unwrap();
    let (tx_key, additional_keys) = prepared.transaction_keys(&key, 0).unwrap();
    assert!(additional_keys.is_empty());
    let raw = hex::decode(fixture["accepted_raw"].as_str().unwrap()).unwrap();
    let accepted = ::monero_wallet::transaction::Transaction::read(&mut raw.as_slice()).unwrap();
    let paid = &prepared.payments[0];
    let recipient = MoneroAddress::from_str_with_unchecked_network(&paid.address).unwrap();
    // Its public half is the transaction's own key; no additional keys.
    let (keys, additional) =
        ::monero_wallet::extra::Extra::read(&mut accepted.prefix().extra.as_slice())
            .unwrap()
            .keys()
            .unwrap();
    assert!(additional.is_none());
    let r = Dalek::from_canonical_bytes(*tx_key).unwrap();
    let public = if recipient.is_subaddress() {
        r * recipient.spend().into()
    } else {
        &r * ED25519_BASEPOINT_TABLE
    };
    assert_eq!(keys[0].compress().to_bytes(), public.compress().to_bytes());
    // The fixture pays its own address: the payment and the change both
    // go to it, and the payment is one of them.
    assert_eq!(prepared.sender, paid.address);
    let received =
        crate::send::monero_proof::received_with_tx_key(&accepted, &tx_key, &[], &recipient)
            .unwrap();
    assert_eq!(received.len(), 2);
    assert!(received.contains(&paid.amount));
    // Another address received nothing, and another key proves nothing.
    let other_address = MoneroAddress::from_str_with_unchecked_network(
        "44AFFq5kSiGBoZ4NMDwYtN18obc8AemS33DBLWs3H7otXft3XjrpDtQGv7SqSsaBYBb98uNbr2VBBEt7f2wfn3RVGQBEP3A",
    )
    .unwrap();
    assert!(
        crate::send::monero_proof::received_with_tx_key(&accepted, &tx_key, &[], &other_address)
            .unwrap()
            .is_empty()
    );
    let mut other = *tx_key;
    other[0] ^= 1;
    assert!(
        crate::send::monero_proof::received_with_tx_key(&accepted, &other, &[], &recipient)
            .unwrap()
            .is_empty()
    );
}

/// [`fixture_wallet`]'s spend and view keys.
fn fixture_private() -> zeroize::Zeroizing<String> {
    crate::derivation::dispatch::derive_for_chain(
        crate::registry::Chain::Monero,
        crate::derivation::phrase::test_phrase(crate::registry::Chain::Monero),
        "",
        None,
        None,
        None,
        crate::derivation::types::Wants::ALL,
    )
    .unwrap()
    .private_key_hex
    .unwrap()
}

fn fixture_wallet() -> LocalWallet {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/monero-local.json")).unwrap();
    let private = fixture_private();
    let key = cache_key(
        fixture["wallet_id"].as_str().unwrap(),
        &hex::decode(&private).unwrap()[32..],
    );
    serde_json::from_str(
        &crate::secrets::seed_envelope::decrypt(
            fixture["cache"].as_str().unwrap().as_bytes(),
            &key,
        )
        .unwrap(),
    )
    .unwrap()
}

/// `count` copies of the fixture wallet's largest output in account 0, each
/// to another key, as monero-wallet takes no input twice.
fn copies(count: u64) -> Vec<::monero_wallet::WalletOutput> {
    use curve25519_dalek::{constants::ED25519_BASEPOINT_TABLE, scalar::Scalar};
    let output = monero_local::accounts(&fixture_wallet())
        .unwrap()
        .remove(&0)
        .unwrap()
        .remove(0);
    let bytes = output.serialize();
    let key = output.key().compress().to_bytes();
    let at = bytes.windows(32).position(|w| w == key).unwrap();
    (1..=count)
        .map(|i| {
            let mut changed = bytes.clone();
            let point = &Scalar::from(i) * ED25519_BASEPOINT_TABLE;
            changed[at..at + 32].copy_from_slice(&point.compress().to_bytes());
            ::monero_wallet::WalletOutput::read(&mut changed.as_slice()).unwrap()
        })
        .collect()
}

/// More outputs than one transaction can spend: the most it spends is as
/// many as fit under the relay rule's size limit, with the fee bound for
/// those, and one more is refused.
#[test]
fn one_transaction_spends_at_most_what_fits_the_size_limit() {
    use crate::send::monero_local::{fee_bound, most_at_once};
    let address = MoneroAddress::from_str_with_unchecked_network(&fixture_wallet().sender).unwrap();
    let rate = ::monero_wallet::interface::prelude::FeeRate::new(20_000, 10_000).unwrap();
    let change = ::monero_wallet::send::Change::fingerprintable(Some(address));
    let payments = [(address, 1)];
    let many = copies(400);
    let few = &many[..3];
    assert_eq!(
        most_at_once(rate, few, &payments, &change).unwrap(),
        (3, fee_bound(rate, few, &payments, change.clone()).unwrap())
    );
    let (most, bound) = most_at_once(rate, &many, &payments, &change).unwrap();
    assert!(1 < most && most < many.len(), "{most}");
    assert_eq!(
        bound,
        fee_bound(rate, &many[..most], &payments, change.clone()).unwrap()
    );
    assert!(fee_bound(rate, &many[..=most], &payments, change).is_err());
}

/// A send spends the fewest outputs that cover its payments and the fee
/// bound for spending them, and as many as fit one transaction where none
/// do, whatever the amounts asked for. The quote and the build take them
/// alike.
#[test]
fn a_send_spends_the_fewest_outputs_that_cover_it_and_its_fee_bound() {
    use crate::send::monero_local::{LocalOutput, fee_bound, most_at_once, quote};
    use ::monero_wallet::{address::SubaddressIndex, interface::prelude::FeeRate, send::Change};
    let many = copies(400);
    let mut wallet = fixture_wallet();
    wallet.outputs = many
        .iter()
        .map(|output| LocalOutput {
            encoded: hex::encode(output.serialize()),
            key_image: None,
            tx_key: String::new(),
            received_height: 0,
            spent: false,
        })
        .collect();
    let address = MoneroAddress::from_str_with_unchecked_network(&wallet.sender).unwrap();
    let keys = monero_local::ScanKeys::signing(Chain::Monero, &fixture_private()).unwrap();
    let pair = keys.view.pair().unwrap();
    let rate = FeeRate::new(20_000, 10_000).unwrap();
    let change = Change::new(pair.clone(), SubaddressIndex::new(0, 0));
    let bound =
        |count: usize| fee_bound(rate, &many[..count], &[(address, 1)], change.clone()).unwrap();
    let (most, most_bound) = most_at_once(rate, &many, &[(address, 1)], &change).unwrap();
    let each = many[0].commitment().amount;

    let within_one = each - bound(1);
    for (amount, fee) in [
        (0, bound(1)),
        (within_one, bound(1)),
        (within_one + 1, bound(2)),
        (each, bound(2)),
        (u64::MAX, most_bound),
    ] {
        let quote = quote(&wallet, &pair, rate, &[(address, amount)]).unwrap();
        assert_eq!(quote.fee, fee, "{amount}");
        assert_eq!(quote.held, 400 * u128::from(each));
        let spent = most as u128 * u128::from(each);
        assert_eq!(quote.max, spent - u128::from(most_bound));
    }
}

/// An output a pool transaction spends is not spendable while it waits.
#[test]
fn an_output_spent_in_the_pool_leaves_the_balance() {
    let mut wallet = fixture_wallet();
    let before = wallet.balance().unwrap();
    let spent = wallet
        .outputs
        .iter()
        .find(|o| !o.spent && o.key_image.is_some() && o.received_height + 10 <= wallet.next_height)
        .unwrap();
    let amount =
        ::monero_wallet::WalletOutput::read(&mut hex::decode(&spent.encoded).unwrap().as_slice())
            .unwrap()
            .commitment()
            .amount;
    wallet.in_use = vec![spent.key_image.clone().unwrap()];
    assert_eq!(wallet.balance().unwrap(), before - amount);
}

/// A daemon ready to send through whose fee rates are 20,000, 80,000,
/// 320,000 and 4,000,000 piconero per unit of weight, slowest first. It
/// answers nothing else, so a quote that asked for decoys fails.
async fn quoting_daemon() -> MockServer {
    let daemon = MockServer::start().await;
    Mock::given(any())
        .respond_with(|request: &wiremock::Request| {
            if request.url.path() == "/get_info" {
                return ResponseTemplate::new(200)
                    .set_body_json(json!({"nettype": "mainnet", "synchronized": true}));
            }
            let body: serde_json::Value = request.body_json().unwrap();
            let result = |id: &serde_json::Value, result| {
                json!({"jsonrpc": "2.0", "id": id, "result": result})
            };
            // The batch the client asks a daemon's support with.
            if let Some(batch) = body.as_array() {
                let answers: Vec<_> = batch
                    .iter()
                    .map(|call| result(&call["id"], json!("00".repeat(32))))
                    .collect();
                return ResponseTemplate::new(200).set_body_json(answers);
            }
            let answer = match body["method"].as_str() {
                Some("hard_fork_info") => json!({"version": 16}),
                Some("get_fee_estimate") => json!({"status": "OK", "fee": 20_000,
                    "fees": [20_000, 80_000, 320_000, 4_000_000], "quantization_mask": 10_000}),
                _ => return ResponseTemplate::new(500),
            };
            ResponseTemplate::new(200).set_body_json(result(&body["id"], answer))
        })
        .mount(&daemon)
        .await;
    daemon
}

/// Mainnet's genesis block and its hash, as a daemon's `get_block` gives
/// them.
const GENESIS: &str = "0100000000000000000000000000000000000000000000000000000000000000\
    00000010270000013c01ff0001ffffffffffff03029b2e4c0281c0b02e7c53291a94d1d0cbff8883f8024f51\
    42ee494ffbbd08807121017767aafcde9be00dcfd098715ebcf7f410daebc582fda69d24a28e9d0bc890d100";
const GENESIS_HASH: &str = "418015bb9ae982a1975da7d79277c2705727a56894ba0fb246adaabb1f4632e3";

/// A daemon that holds one block, which it says hashes to `hash`. Where it
/// does not `serve`, it fails when asked for the block itself or its pool.
async fn one_block_daemon(hash: &str, serves: bool) -> MockServer {
    let daemon = MockServer::start().await;
    let hash = hash.to_string();
    Mock::given(any())
        .respond_with(move |request: &wiremock::Request| {
            let answer = |body: serde_json::Value| ResponseTemplate::new(200).set_body_json(body);
            match request.url.path() {
                "/get_info" => {
                    return answer(
                        json!({"nettype": "mainnet", "synchronized": true, "height": 1}),
                    );
                }
                "/get_transaction_pool_hashes" if serves => {
                    return answer(json!({"status": "OK"}));
                }
                "/json_rpc" => {}
                _ => return ResponseTemplate::new(404),
            }
            let body: serde_json::Value = request.body_json().unwrap();
            let result = |id: &serde_json::Value, result: serde_json::Value| {
                json!({"jsonrpc": "2.0", "id": id, "result": result})
            };
            // The batch the client asks a daemon's support with.
            if let Some(batch) = body.as_array() {
                return answer(
                    batch
                        .iter()
                        .map(|call| result(&call["id"], json!("00".repeat(32))))
                        .collect(),
                );
            }
            match body["method"].as_str() {
                Some("hard_fork_info") => answer(result(&body["id"], json!({"version": 16}))),
                Some("on_get_block_hash") => answer(result(&body["id"], json!(hash))),
                Some("get_block") if serves => {
                    answer(result(&body["id"], json!({"blob": GENESIS})))
                }
                _ => ResponseTemplate::new(404),
            }
        })
        .mount(&daemon)
        .await;
    daemon
}

/// What a scan finds is kept only where two daemons state its last block
/// alike, and the block a wallet scanned to is given up only where two
/// state another; a daemon that fails on the way gives way to the next.
#[tokio::test]
async fn a_scan_takes_two_daemons_that_state_the_same_block() {
    let honest = one_block_daemon(GENESIS_HASH, true).await;
    let failing = one_block_daemon(GENESIS_HASH, false).await;
    let lying = one_block_daemon(&"07".repeat(32), true).await;
    let agreeing = one_block_daemon(&"07".repeat(32), true).await;
    let keys = monero_local::ScanKeys::signing(Chain::Monero, &fixture_private()).unwrap();
    let scan = async |wallet: &mut LocalWallet, asked: [&MockServer; 2]| {
        monero_local::scan(wallet, &asked.map(MockServer::uri), &keys, 0).await
    };
    let genesis: [u8; 32] = hex::decode(GENESIS_HASH).unwrap().try_into().unwrap();
    let mut wallet = fixture_wallet();
    wallet.restore_height = 0;
    wallet.reset();

    assert!(scan(&mut wallet, [&honest, &lying]).await.is_err());
    assert_eq!((wallet.next_height, wallet.last_hash), (0, None));
    // Two that state one block and serve another.
    assert!(scan(&mut wallet, [&lying, &agreeing]).await.is_err());
    assert_eq!((wallet.next_height, wallet.last_hash), (0, None));
    scan(&mut wallet, [&failing, &honest]).await.unwrap();
    assert_eq!((wallet.next_height, wallet.last_hash), (1, Some(genesis)));

    // One daemon's other block changes nothing; two daemons' starts the scan
    // over.
    wallet.last_hash = Some([9; 32]);
    assert!(scan(&mut wallet, [&honest, &lying]).await.is_err());
    assert_eq!((wallet.next_height, wallet.last_hash), (1, Some([9; 32])));
    scan(&mut wallet, [&honest, &failing]).await.unwrap();
    assert_eq!((wallet.next_height, wallet.last_hash), (1, Some(genesis)));

    // Two that hold less than was scanned are behind, and change nothing.
    wallet.next_height = 5;
    wallet.last_hash = Some([9; 32]);
    scan(&mut wallet, [&honest, &failing]).await.unwrap();
    assert_eq!((wallet.next_height, wallet.last_hash), (5, Some([9; 32])));
}

/// [`fixture_wallet`]'s phrase imported, with that wallet as its scan
/// cache.
async fn synced(service: &Arc<WalletService>) -> LocalWallet {
    let mut import = commit(Chain::Monero, WalletImportKind::Phrase, "Phrase");
    import.seed_phrase = Some(crate::derivation::phrase::test_phrase(Chain::Monero).to_string());
    import.password = Some(PASSWORD.into());
    import.restore_height = Some(0);
    let id = service.import_wallets(import).await.unwrap().wallets[0]
        .id
        .clone();
    let mut wallet = fixture_wallet();
    wallet.wallet_id = id.clone();
    let view = crate::secrets::wallet::load_scan_key(&*service.secrets().unwrap(), &id)
        .unwrap()
        .unwrap();
    let key = cache_key(&id, &hex::decode(view.as_str()).unwrap());
    service.save_monero(None, &wallet, &key).await.unwrap();
    wallet
}

/// The fixture's send, signed from `wallet` and not submitted.
fn signed_send(wallet: &LocalWallet) -> crate::send::stages::StoredSend {
    use crate::send::stages::*;
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/monero-local.json")).unwrap();
    let prepared: PreparedMoneroTransaction =
        serde_json::from_value(fixture["prepared"].clone()).unwrap();
    let (recipient, amount) = (prepared.payments[0].address.clone(), "0.001".to_string());
    let network_fee = NetworkFee::of_units(Chain::Monero, prepared.fee.into(), FeeBound::Exact);
    let payload = crate::send::payload::SignedPayload::Hex(
        fixture["accepted_raw"].as_str().unwrap().to_string(),
    );
    let hash = fixture["txid"].as_str().map(str::to_string);
    let prepared = PreparedPayload::Monero(prepared);
    let mut stored = StoredSend {
        view: SendArtifact {
            id: crate::store::new_id(),
            revision: 0,
            stage: SendStage::Signed,
            wallet_id: wallet.wallet_id.clone(),
            chain_id: Chain::Monero,
            sender: wallet.sender.clone(),
            recipient: recipient.clone(),
            amount: amount.clone(),
            asset: "XMR".into(),
            symbol: "XMR".into(),
            staking: None,
            operation: None,
            created_at: 1.0,
            review_digest: String::new(),
            review: SendArtifactReview {
                network_fee: Some(network_fee),
                ..SendArtifactReview::default()
            },
            prepared_fields: crate::send::prepared_fields::prepared_fields(&prepared).unwrap(),
            signing_payload_hex: String::new(),
            signed_payload: Some(payload.to_string()),
            transaction_hash: hash.clone(),
            attempts: vec![],
            selected_endpoints: vec![],
            memo: None,
            additional_payments: Vec::new(),
        },
        request: crate::send::SendExecutionRequest {
            chain_id: Chain::Monero,
            wallet_id: wallet.wallet_id.clone(),
            to_address: recipient,
            amount_str: amount,
            contract_address: None,
            token_standard: None,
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
        },
        prepared,
        submission: Some(crate::send::payload::PreparedSubmission {
            payload,
            transaction_hash: hash,
            nonce: None,
        }),
        icp_staking_receipts: vec![],
    };
    stored.view.review_digest = stored.digest().unwrap();
    stored
}

/// What a signed send spends is no longer in the balance, though no pool
/// was seen to hold it, and is again once the send is discarded.
#[tokio::test]
async fn a_signed_send_s_outputs_leave_the_balance_until_it_is_discarded() {
    let daemon = quoting_daemon().await;
    let (service, _database) = service(&daemon).await;
    let wallet = synced(&service).await;
    let id = wallet.wallet_id.clone();
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/monero-local.json")).unwrap();
    let prepared: PreparedMoneroTransaction =
        serde_json::from_value(fixture["prepared"].clone()).unwrap();
    let spent: u64 = wallet
        .outputs
        .iter()
        .filter(|output| {
            let image = output.key_image.as_ref();
            image.is_some_and(|image| prepared.input_key_images.contains(image))
        })
        .map(|output| {
            let encoded = hex::decode(&output.encoded).unwrap();
            ::monero_wallet::WalletOutput::read(&mut encoded.as_slice())
                .unwrap()
                .commitment()
                .amount
        })
        .sum();
    assert!(spent > 0);

    let stored = signed_send(&wallet);
    let balance = async || {
        service
            .monero_sync_status(id.clone())
            .await
            .unwrap()
            .unwrap()
            .unlocked_piconeros
    };
    let before = balance().await;
    assert_eq!(before, wallet.balance().unwrap());
    service.save_send_artifact(&stored, &[]).await.unwrap();
    assert_eq!(balance().await, before - spent);
    service.discard_send(stored.view.id.clone()).await.unwrap();
    assert_eq!(balance().await, before);
}

/// A send's cancel takes over its key images. Neither of the two is failed
/// before two daemons, or the only one, place the other ten blocks deep, and
/// one that no block holds any more is pending again.
#[tokio::test]
async fn a_send_and_its_cancel_settle_once_one_is_ten_blocks_deep() {
    use crate::send::stages::{PreparedPayload, WalletOperation};
    use crate::store::persistence_models::{TransactionFailure, TransactionRecord};
    use crate::store::wallet_domain::TransactionStatus as Status;
    let cancel_hash = "cc".repeat(32);
    for (height, mined, sent, cancelled) in [
        (109, true, Status::Pending, Status::Confirmed),
        (110, true, Status::Failed, Status::Confirmed),
        (110, false, Status::Pending, Status::Pending),
    ] {
        let daemon = MockServer::start().await;
        Mock::given(any())
            .respond_with(move |request: &wiremock::Request| {
                let answer = if request.url.path() == "/get_info" {
                    json!({"nettype": "mainnet", "synchronized": true, "height": height})
                } else {
                    let body: serde_json::Value = request.body_json().unwrap();
                    let hash = body["txs_hashes"][0].clone();
                    if mined {
                        json!({"status": "OK", "txs": [
                            {"tx_hash": hash, "in_pool": false, "block_height": 100}]})
                    } else {
                        json!({"status": "OK", "missed_tx": [hash]})
                    }
                };
                ResponseTemplate::new(200).set_body_json(answer)
            })
            .mount(&daemon)
            .await;
        let (service, _database) = service(&daemon).await;
        let wallet = synced(&service).await;
        let send = signed_send(&wallet);
        let mut cancel = signed_send(&wallet);
        cancel.view.id = crate::store::new_id();
        cancel.view.operation = Some(WalletOperation::ReplaceTransaction {
            replaced: send.view.transaction_hash.clone().unwrap(),
            cancel: true,
            asset: None,
        });
        cancel.view.recipient = wallet.sender.clone();
        cancel.request.to_address = wallet.sender.clone();
        let PreparedPayload::Monero(prepared) = &mut cancel.prepared else {
            unreachable!()
        };
        prepared.payments[0].address = wallet.sender.clone();
        cancel.view.prepared_fields =
            crate::send::prepared_fields::prepared_fields(&cancel.prepared).unwrap();
        cancel.view.transaction_hash = Some(cancel_hash.clone());
        cancel.submission.as_mut().unwrap().transaction_hash = Some(cancel_hash.clone());
        cancel.view.review_digest = cancel.digest().unwrap();
        for (stored, status, block) in [(&send, "pending", None), (&cancel, "confirmed", Some(100))]
        {
            let reservations = stored.reservations().unwrap();
            service
                .save_send_artifact(stored, &reservations)
                .await
                .unwrap();
            let kind = if stored.replaces_transaction() {
                "cancelSend"
            } else {
                "send"
            };
            let record: TransactionRecord = serde_json::from_value(json!({
                "id": stored.view.id, "walletId": wallet.wallet_id, "walletName": "Phrase",
                "kind": kind, "status": status, "chainId": "monero", "symbol": "XMR",
                "assetDisplayName": "Monero", "amount": "0.001", "address": stored.view.recipient,
                "createdAtUnix": 1.0, "transactionHash": stored.view.transaction_hash,
                "receiptBlockNumber": block,
            }))
            .unwrap();
            service.upsert_history_records(vec![record]).await.unwrap();
        }

        service.settle_monero_cancels(Chain::Monero).await.unwrap();
        let record = async |stored: &crate::send::stages::StoredSend| {
            service
                .transaction(stored.view.id.clone())
                .await
                .unwrap()
                .unwrap()
        };
        let (send, cancel) = (record(&send).await, record(&cancel).await);
        assert_eq!((send.status, cancel.status), (sent, cancelled));
        let replaced = (sent == Status::Failed).then(|| TransactionFailure::Replaced {
            transaction_hash: cancel_hash.clone(),
        });
        assert_eq!(send.failure_reason, replaced);
        // What is pending can be cancelled, and the send paid again only
        // once it is not.
        let pending = [sent, cancelled]
            .iter()
            .filter(|status| **status == Status::Pending)
            .count();
        let offered = service.replaceable_sends().await.unwrap();
        assert_eq!(offered.len(), pending);
        assert!(
            offered
                .iter()
                .all(|send| send.core_priced && !send.can_speed_up)
        );
        let unsettled = service
            .cancelled_monero_sends(Chain::Monero, &wallet.wallet_id)
            .await
            .unwrap();
        assert_eq!(unsettled.len(), usize::from(sent == Status::Pending));
    }
}

/// A send at another priority, or with further recipients, is reviewed at
/// the most the transaction they make can pay, which the build is held to
/// and the warning goes by; the most it sends leaves out what they are paid.
#[tokio::test]
async fn a_monero_send_with_options_is_reviewed_at_the_fee_they_cost() {
    use crate::send::monero_local::{accounts, fee_bound};
    use crate::send::{FeePriority, SendOptions, SendPayment};
    use ::monero_wallet::{address::SubaddressIndex, interface::prelude::FeeRate, send::Change};
    let daemon = quoting_daemon().await;
    let (service, _database) = service(&daemon).await;
    let wallet = synced(&service).await;
    let id = wallet.wallet_id.clone();
    let xmr = |units: u64| crate::amount::decimal::from_units(units.into(), 12);
    let holding = service
        .hold_coin(&id, &xmr(wallet.balance().unwrap()))
        .await;

    let other = "44AFFq5kSiGBoZ4NMDwYtN18obc8AemS33DBLWs3H7otXft3XjrpDtQGv7SqSsaBYBb98uNbr2VBBEt7f2wfn3RVGQBEP3A";
    let (amount, further) = (50_000_000_000_u64, 30_000_000_000_u64);
    let review = |options| {
        service.review_owned_send(crate::service::send_review::SendReviewInput {
            wallet_id: id.clone(),
            holding_key: holding.clone(),
            amount: xmr(amount),
            destination: other.into(),
            overrides: None,
            memo: None,
            expires_at: None,
            references: Vec::new(),
            options,
        })
    };
    let outputs = accounts(&wallet).unwrap().remove(&0).unwrap();
    let address = |text: &str| MoneroAddress::from_str_with_unchecked_network(text).unwrap();
    let pair = service
        .monero_view_keys(&id, Chain::Monero, &wallet.sender)
        .unwrap()
        .unwrap()
        .pair()
        .unwrap();
    let bound = |rate, spent: usize, payments: &[(MoneroAddress, u64)]| {
        let change = Change::new(pair.clone(), SubaddressIndex::new(0, 0));
        let rate = FeeRate::new(rate, 10_000).unwrap();
        fee_bound(rate, &outputs[..spent], payments, change).unwrap()
    };

    let plain = review(None).await.unwrap();
    let fee = bound(80_000, 1, &[(address(other), amount)]);
    assert_eq!(plain.request.fee_amount, Some(xmr(fee)));
    assert_eq!(plain.fee_warning, None);

    let priced = review(Some(SendOptions {
        fee_priority: Some(FeePriority::Fastest),
        additional_payments: vec![SendPayment {
            address: wallet.sender.clone(),
            amount: xmr(further),
            memo: None,
        }],
        ..Default::default()
    }))
    .await
    .unwrap();
    let paid = [(address(other), amount), (address(&wallet.sender), further)];
    let fee = xmr(bound(4_000_000, 1, &paid));
    let preview = priced.preview.unwrap();
    assert_eq!(preview.estimated_network_fee, fee);
    assert_eq!(priced.request.fee_amount.as_ref(), Some(&fee));
    assert!(matches!(
        &priced.fee_warning,
        Some(crate::send::stages::ReviewWarning::HighFee { fee: high, amount: sent, .. })
            if *high == fee && *sent == xmr(amount + further)
    ));
    let held: u64 = outputs.iter().map(|o| o.commitment().amount).sum();
    assert_eq!(
        preview.max_sendable,
        xmr(held - further - bound(4_000_000, outputs.len(), &paid))
    );

    // The further recipients count against the balance too.
    let refused = review(Some(SendOptions {
        additional_payments: vec![SendPayment {
            address: wallet.sender.clone(),
            amount: xmr(held),
            memo: None,
        }],
        ..Default::default()
    }))
    .await
    .unwrap_err()
    .to_string();
    assert!(refused.contains("Insufficient XMR"), "{refused}");
}
