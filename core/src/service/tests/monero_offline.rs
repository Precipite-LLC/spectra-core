//! A view-only wallet's send as the service holds it: which wallet each step
//! takes, and a signed file taken back once, against a daemon that has
//! nothing new.

use super::super::monero_wallet::{
    cache_key,
    tests::{PASSWORD, commit, service},
};
use super::*;
use crate::derivation::import::WalletImportKind;
use crate::send::monero_local::{LocalWallet, PreparedMoneroTransaction};
use crate::send::stages::{FeeBound, NetworkFee, NewArtifact, SendArtifactReview};
use crate::service::SendNextStep;
use serde_json::json;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

fn fixture() -> serde_json::Value {
    serde_json::from_str(include_str!("../../../tests/fixtures/monero-offline.json")).unwrap()
}

fn text(value: &serde_json::Value) -> &str {
    value.as_str().unwrap()
}

fn bytes(value: &serde_json::Value) -> Vec<u8> {
    hex::decode(text(value)).unwrap()
}

fn refusal<T>(result: Result<T, SpectraBridgeError>) -> String {
    match result {
        Ok(_) => panic!("accepted"),
        Err(error) => error.to_string(),
    }
}

/// A daemon whose chain ends at the block `wallet` was scanned to.
async fn daemon_at(wallet: &LocalWallet) -> MockServer {
    let daemon = MockServer::start().await;
    let (height, hash) = (wallet.next_height, hex::encode(wallet.last_hash.unwrap()));
    Mock::given(any())
        .respond_with(move |request: &wiremock::Request| {
            let answer = |body: serde_json::Value| ResponseTemplate::new(200).set_body_json(body);
            match request.url.path() {
                "/get_info" => {
                    return answer(
                        json!({"nettype": "mainnet", "synchronized": true, "height": height}),
                    );
                }
                "/get_transaction_pool_hashes" => return answer(json!({"status": "OK"})),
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
                Some("get_output_distribution") => answer(result(
                    &body["id"],
                    json!({"distributions": [{"distribution": [1000]}]}),
                )),
                _ => ResponseTemplate::new(404),
            }
        })
        .mount(&daemon)
        .await;
    daemon
}

/// The fixture's view-only wallet, imported and scanned, with the send it
/// built stored: the wallet's id and the send.
async fn hot(service: &Arc<WalletService>, scanned: &LocalWallet) -> (String, StoredSend) {
    let fixture = fixture();
    let id = service
        .import_wallets(commit(
            Chain::Monero,
            WalletImportKind::WatchViewKey {
                address: Some(text(&fixture["address"]).into()),
                view_key: text(&fixture["private_view_key"]).into(),
            },
            "Hot",
        ))
        .await
        .unwrap()
        .wallets[0]
        .id
        .clone();
    let view = bytes(&fixture["private_view_key"]);
    let mut wallet = scanned.clone();
    wallet.wallet_id = id.clone();
    let key = cache_key(&id, &view);
    service.save_monero(None, &wallet, &key).await.unwrap();

    // The plan, sealed for this wallet.
    let stored = &fixture["spectra"];
    let mut prepared: PreparedMoneroTransaction =
        serde_json::from_value(stored["prepared"].clone()).unwrap();
    let plan = Zeroizing::new(
        crate::secrets::seed_envelope::decrypt(
            prepared.encrypted_plan.as_bytes(),
            &cache_key(text(&stored["wallet_id"]), &view),
        )
        .unwrap(),
    );
    prepared.encrypted_plan =
        String::from_utf8(crate::secrets::seed_envelope::encrypt(plan.as_bytes(), &key).unwrap())
            .unwrap();
    let xmr = |amount: u64| crate::amount::decimal::from_units(amount.into(), 12);
    let payment = |at: usize| crate::send::SendPayment {
        address: prepared.payments[at].address.clone(),
        amount: xmr(prepared.payments[at].amount),
        memo: None,
    };
    let (first, second) = (payment(0), payment(1));
    let fee = NetworkFee::of_units(Chain::Monero, prepared.fee.into(), FeeBound::Exact);
    let send = StoredSend::prepared(
        NewArtifact {
            request: crate::send::SendExecutionRequest {
                chain_id: Chain::Monero,
                wallet_id: id.clone(),
                to_address: first.address,
                amount_str: first.amount,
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
                additional_payments: vec![second],
                fee_priority: None,
                expires_at: None,
                references: Vec::new(),
            },
            sender: prepared.sender.clone(),
            prepared: PreparedPayload::Monero(prepared),
            asset: "XMR".into(),
            symbol: "XMR".into(),
            staking: None,
            operation: None,
            review: SendArtifactReview {
                network_fee: Some(fee),
                ..SendArtifactReview::default()
            },
            signing_payload_hex: String::new(),
        },
        |_, _| Default::default(),
    )
    .unwrap();
    service.save_send_artifact(&send, &[]).await.unwrap();
    (id, send)
}

/// The fixture's wallet scan.
fn scanned() -> LocalWallet {
    let fixture = fixture();
    let key = cache_key(
        text(&fixture["spectra"]["wallet_id"]),
        &bytes(&fixture["private_view_key"]),
    );
    let cache =
        crate::secrets::seed_envelope::decrypt(text(&fixture["spectra"]["cache"]).as_bytes(), &key)
            .unwrap();
    serde_json::from_str(&cache).unwrap()
}

/// The fixture's spend key, sealed under `PASSWORD`, on a device of its own.
async fn cold(daemon: &MockServer) -> (Arc<WalletService>, crate::test_support::TempPath, String) {
    let (service, database) = service(daemon).await;
    let mut import = commit(Chain::Monero, WalletImportKind::PrivateKey, "Cold");
    import.private_key = Some(text(&fixture()["private_spend_key"]).into());
    import.password = Some(PASSWORD.into());
    import.restore_height = Some(0);
    let id = service.import_wallets(import).await.unwrap().wallets[0]
        .id
        .clone();
    (service, database, id)
}

/// The view-only wallet writes its send out, takes the official wallet's
/// signature of it back once, and spends its outputs no more; the change's
/// key image is known before the change arrives.
#[tokio::test]
async fn a_signed_file_is_taken_back_once_for_the_send_it_signs() {
    let fixture = fixture();
    let scanned = scanned();
    let daemon = daemon_at(&scanned).await;
    let (service, _database) = service(&daemon).await;
    let (id, send) = hot(&service, &scanned).await;
    let send = send.view.id;
    let balance = async || {
        let status = service.monero_sync_status(id.clone()).await.unwrap();
        status.unwrap().unlocked_piconeros
    };
    assert!(balance().await > 0);

    let view = crate::derivation::monero::view_keys(
        Chain::Monero,
        text(&fixture["address"]),
        text(&fixture["private_view_key"]),
    )
    .unwrap();
    let scan = view.scalar().unwrap();
    let next = async || service.send_progress(send.clone()).await.unwrap().next;
    assert_eq!(next().await, SendNextStep::SignOffline);
    let written = service.export_monero_unsigned(send.clone()).await.unwrap();
    assert_eq!(
        files::UnsignedSet::read(&written, &scan).unwrap(),
        files::UnsignedSet::read(&bytes(&fixture["spectra"]["unsigned"]), &scan).unwrap()
    );
    let outputs = service.export_monero_outputs(id.clone()).await.unwrap();
    let (_, outputs) = files::read_outputs(&outputs, &scan).unwrap();
    assert_eq!(outputs.outputs.len(), scanned.outputs.len());

    let signed = bytes(&fixture["spectra"]["signed"]);
    let import = async |file: &[u8]| {
        service
            .import_monero_signed(send.clone(), file.to_vec())
            .await
    };
    let other = &fixture["official"]["transactions"][0];
    assert!(refusal(import(&bytes(&other["signed"])).await).contains("signs another transaction"));
    assert!(refusal(import(&written).await).contains("not a signed Monero transaction file"));
    assert!(balance().await > 0, "a refused file holds nothing");
    let artifact = import(&signed).await.unwrap();
    assert_eq!(artifact.stage, SendStage::Signed);
    assert_eq!(next().await, SendNextStep::Broadcast);
    assert_eq!(
        artifact.transaction_hash.as_deref(),
        fixture["spectra"]["txid"].as_str()
    );
    assert_eq!(
        artifact.signed_payload.as_deref(),
        fixture["spectra"]["raw"].as_str()
    );
    assert_eq!(balance().await, 0, "both outputs are signed away");
    let (_, wallet, _) = service.load_monero(&id).await.unwrap();
    assert_eq!(
        wallet.imported_key_images.len(),
        scanned.imported_key_images.len() + 1
    );
    assert!(refusal(import(&signed).await).contains("already signed"));
    assert!(refusal(service.export_monero_unsigned(send.clone()).await).contains("already signed"));
    // The device that signed it has its key, and this one makes no proof.
    let txid = artifact.transaction_hash.unwrap();
    assert!(
        service
            .monero_payment_proof(id.clone(), txid)
            .await
            .unwrap()
            .is_none()
    );
}

/// The wallet with the spend key signs only the file whose review it was
/// given, and no step takes the other kind of wallet.
#[tokio::test]
async fn each_offline_step_takes_its_own_kind_of_wallet() {
    let fixture = fixture();
    let scanned = scanned();
    let daemon = daemon_at(&scanned).await;
    let (hot_service, _hot_database) = service(&daemon).await;
    let (hot_id, _) = hot(&hot_service, &scanned).await;
    let (service, _database, id) = cold(&daemon).await;
    let password = || Some(PASSWORD.to_string());
    let asked = daemon.received_requests().await.unwrap().len();

    let unsigned = bytes(&fixture["official"]["transactions"][0]["unsigned"]);
    let review = service
        .review_monero_unsigned(id.clone(), unsigned.clone())
        .await
        .unwrap();
    let [transaction] = review.transactions.as_slice() else {
        panic!("one transaction");
    };
    assert_eq!(transaction.fee, "0.0026328");
    assert_eq!(transaction.change, "2.2473672");
    let amounts: Vec<_> = transaction
        .payments
        .iter()
        .map(|payment| payment.amount.as_str())
        .collect();
    assert_eq!(amounts, ["0.7", "0.05"]);
    let digest = review.review_digest;
    let sign = async |service: &Arc<WalletService>, id: &str, file: &[u8], password| {
        service
            .sign_monero_unsigned(id.into(), file.to_vec(), digest.clone(), password)
            .await
    };
    let another = bytes(&fixture["official"]["transactions"][1]["unsigned"]);
    assert!(
        refusal(sign(&service, &id, &another, password()).await)
            .contains("not the file that was reviewed")
    );
    assert!(sign(&service, &id, &unsigned, None).await.is_err());
    assert!(
        sign(&service, &id, &unsigned, Some("wrong password".into()))
            .await
            .is_err()
    );
    let signed = sign(&service, &id, &unsigned, password()).await.unwrap();
    assert_eq!(signed.transactions.len(), 1);

    // The view-only wallet reads the file, as it wrote it, and signs none.
    hot_service
        .review_monero_unsigned(hot_id.clone(), unsigned.clone())
        .await
        .unwrap();
    let no_key = "holds no spend key to sign with";
    assert!(refusal(sign(&hot_service, &hot_id, &unsigned, None).await).contains(no_key));
    let outputs = bytes(&fixture["official"]["outputs"]);
    assert!(
        refusal(
            hot_service
                .export_monero_key_images(hot_id, outputs.clone(), None)
                .await
        )
        .contains(no_key)
    );
    // The wallet that signs has no outputs to ask another about.
    assert!(
        refusal(service.export_monero_outputs(id.clone()).await).contains("signs its own sends")
    );
    service
        .export_monero_key_images(id, outputs, password())
        .await
        .unwrap();
    assert_eq!(
        daemon.received_requests().await.unwrap().len(),
        asked,
        "none of it asks a daemon"
    );
}

/// A scan cache written in another shape is started over by the next scan,
/// and until then reads as a wallet not scanned yet.
#[tokio::test]
async fn an_unreadable_scan_cache_is_scanned_again() {
    let scanned = scanned();
    let daemon = daemon_at(&scanned).await;
    let (service, _database) = service(&daemon).await;
    let (id, _) = hot(&service, &scanned).await;
    let key = cache_key(&id, &bytes(&fixture()["private_view_key"]));
    let sealed = crate::secrets::seed_envelope::encrypt(b"{\"wallet_id\":\"old\"}", &key).unwrap();
    let database = service.bound_database().await.unwrap();
    crate::wallet_db::scan_cache_save(
        &database,
        &id,
        Chain::Monero,
        Some(0),
        std::str::from_utf8(&sealed).unwrap(),
    )
    .unwrap();
    let status = service.monero_sync_status(id.clone()).await.unwrap();
    assert!(status.is_none_or(|status| !status.complete));
    assert!(
        refusal(service.export_monero_outputs(id).await).contains("Sync this Monero wallet first")
    );
}
