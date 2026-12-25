//! A Monero wallet's scan from its restore height, and the keys that never
//! leave the device: what the wallet reports before it has scanned, what a
//! sync refuses without sending anything but the daemon's own question, and
//! what a view key alone can do until its phrase is given.

use super::*;
use crate::derivation::import::{WalletImportCommit, WalletImportKind, WalletImportRequest};
use crate::secrets::backends::InMemorySecretStore;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

const PASSWORD: &str = "monero-password";

fn fixture() -> serde_json::Value {
    serde_json::from_str(include_str!(
        "../../../tests/fixtures/monero-subaddresses.json"
    ))
    .unwrap()
}

fn commit(chain: Chain, kind: WalletImportKind, name: &str) -> WalletImportCommit {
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
async fn service(daemon: &MockServer) -> (Arc<WalletService>, crate::test_support::TempPath) {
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
        &hex::decode(&private).unwrap()[32..],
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

fn fixture_wallet() -> LocalWallet {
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
    serde_json::from_str(
        &crate::secrets::seed_envelope::decrypt(
            fixture["cache"].as_str().unwrap().as_bytes(),
            &key,
        )
        .unwrap(),
    )
    .unwrap()
}

/// More outputs than one transaction can spend: the most it spends is as
/// many as fit under the relay rule's size limit, with the fee bound for
/// those, and one more is refused.
#[test]
fn one_transaction_spends_at_most_what_fits_the_size_limit() {
    use crate::send::monero_local::{fee_bound, most_at_once};
    let wallet = fixture_wallet();
    let output = wallet.unlocked().unwrap().remove(0);
    let address = MoneroAddress::from_str_with_unchecked_network(&wallet.sender).unwrap();
    let rate = ::monero_wallet::interface::prelude::FeeRate::new(20_000, 10_000).unwrap();
    let change = ::monero_wallet::send::Change::fingerprintable(Some(address));
    let payments = [(address, 1)];
    // Distinct outputs, as monero-wallet takes no input twice: the
    // fixture's, each with another key.
    let bytes = output.serialize();
    let key = output.key().compress().to_bytes();
    let at = bytes.windows(32).position(|w| w == key).unwrap();
    let many: Vec<_> = (1..=400_u64)
        .map(|i| {
            use curve25519_dalek::{constants::ED25519_BASEPOINT_TABLE, scalar::Scalar};
            let mut changed = bytes.clone();
            let point = &Scalar::from(i) * ED25519_BASEPOINT_TABLE;
            changed[at..at + 32].copy_from_slice(&point.compress().to_bytes());
            ::monero_wallet::WalletOutput::read(&mut changed.as_slice()).unwrap()
        })
        .collect();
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

/// What a signed send spends is no longer in the balance, though no pool
/// was seen to hold it, and is again once the send is discarded.
#[tokio::test]
async fn a_signed_send_s_outputs_leave_the_balance_until_it_is_discarded() {
    use crate::send::stages::*;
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
            wallet_id: id.clone(),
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
            wallet_id: id.clone(),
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
        },
        prepared,
        submission: Some(crate::send::payload::PreparedSubmission {
            payload,
            transaction_hash: hash,
            nonce: None,
        }),
        substrate_verified_through: None,
        icp_staking_receipts: vec![],
    };
    stored.view.review_digest = stored.digest().unwrap();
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
