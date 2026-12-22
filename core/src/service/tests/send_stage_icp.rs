//! An ICP transfer is built only at the ledger's own fee, to an account
//! identifier whose checksum holds.
use super::*;
use crate::secrets::backends::InMemorySecretStore;
use crate::secrets::wallet::store_seed_phrase;
use crate::send::SendExecutionRequest;
use crate::store::state::WalletState;
use std::sync::atomic::{AtomicU64, Ordering};
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

const SEED: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

#[tokio::test]
async fn an_icp_transfer_is_built_only_at_the_ledger_fee_to_a_checksummed_account() {
    let suggested_fee = Arc::new(AtomicU64::new(10_001));
    let quoted = suggested_fee.clone();
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(move |request: &Request| {
            let body = match request.url.path() {
                "/network/list" => json!({"network_identifiers": [
                    crate::api::icp_rosetta::network_identifier()
                ]}),
                // As the ICP node answered on 2026-11-26: no options.
                "/construction/preprocess" => json!({"required_public_keys": []}),
                "/construction/metadata" => json!({"suggested_fee": [{
                    "value": quoted.load(Ordering::SeqCst).to_string(),
                    "currency": {"symbol": "ICP", "decimals": 8},
                }]}),
                path => panic!("unexpected Rosetta request {path}"),
            };
            ResponseTemplate::new(200).set_body_json(body)
        })
        .mount(&server)
        .await;
    let service = WalletService::serving(vec![ChainEndpoints {
        capabilities: EndpointCapability::ALL.to_vec(),
        chain_id: Chain::Icp,
        endpoints: vec![server.uri()],
    }])
    .unwrap();
    let scratch = crate::test_support::temp_path("icp-stages.sqlite");
    let database = scratch.string();
    service.opened(database).await.unwrap();
    let secrets = Arc::new(InMemorySecretStore::new());
    store_seed_phrase(&*secrets, "w", SEED, &Default::default(), None).unwrap();
    service.set_secret_store(secrets);
    let path = crate::derivation::path::default_path_from_catalog(Chain::Icp).unwrap();
    let address = crate::derivation::dispatch::derive_for_chain(
        Chain::Icp,
        SEED,
        &path,
        None,
        None,
        None,
        crate::derivation::types::Wants::ADDRESS,
    )
    .unwrap()
    .address
    .unwrap();
    service
        .upsert_wallet(WalletState::single_address(
            "w",
            "ICP",
            Chain::Icp,
            address.clone(),
            Some(path),
            false,
        ))
        .await
        .unwrap();
    let request = |to: &str| SendExecutionRequest {
        token_standard: None,
        chain_id: Chain::Icp,
        wallet_id: "w".into(),
        password: None,
        to_address: to.into(),
        amount_str: "0.001".into(),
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
    };

    let refused = service.build_send(request(&address)).await.unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("ICP ledger fee changed or is unsupported"),
        "{refused}"
    );
    // Thirty-two zero bytes: the checksum their last 28 need is not zero.
    let read = server.received_requests().await.unwrap().len();
    let refused = service
        .build_send(request(&"00".repeat(32)))
        .await
        .unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("Invalid destination for selected network"),
        "{refused}"
    );
    assert_eq!(server.received_requests().await.unwrap().len(), read);
    assert!(service.list_sends().await.unwrap().is_empty());

    suggested_fee.store(10_000, Ordering::SeqCst);
    let built = service.build_send(request(&address)).await.unwrap();
    let details = service.prepared_json(&built).await;
    assert_eq!(details["Icp"]["fee"], 10_000);
}

/// A transfer no status read finds closes as failed for its expiry once its
/// ingress expiry is a minute behind this device's clock and behind the
/// newest block of a Rosetta node holding the whole ledger, which does not
/// find it. Not before, not when Rosetta has dropped blocks, and not when
/// it finds the transfer: then it takes its outcome.
#[tokio::test]
async fn a_transfer_closes_as_expired_only_on_the_whole_proof() {
    use crate::service::send_stage_support::{Secret, Wallet, node};
    use crate::store::persistence_models::TransactionFailure;
    use crate::store::wallet_domain::TransactionStatus as Status;
    use std::sync::Mutex;
    /// When Rosetta's newest block was made, the oldest it keeps if it
    /// dropped any, whether it has the transfer once `unfound_reads`
    /// searches found nothing, and the hash it accepted.
    #[derive(Default)]
    struct Rosetta {
        time: u64,
        oldest: Option<u64>,
        found: bool,
        unfound_reads: u32,
        accepted: String,
    }
    for found in [false, true] {
        let held = Arc::new(Mutex::new(Rosetta::default()));
        let rosetta = held.clone();
        let server = node(move |path, body| {
            let mut rosetta = rosetta.lock().unwrap();
            Some(match path {
                "/network/list" => json!({"network_identifiers": [
                    crate::api::icp_rosetta::network_identifier()
                ]}),
                "/network/status" => {
                    let mut status = json!({"current_block_identifier": {"index": 9, "hash": "09"},
                        "current_block_timestamp": rosetta.time, "peers": []});
                    if let Some(index) = rosetta.oldest {
                        status["oldest_block_identifier"] = json!({"index": index, "hash": "05"});
                    }
                    status
                }
                "/construction/preprocess" => json!({"required_public_keys": []}),
                "/construction/metadata" => json!({"suggested_fee": [{"value": "10000",
                    "currency": {"symbol": "ICP", "decimals": 8}}]}),
                "/construction/submit" => {
                    json!({"transaction_identifier": {"hash": rosetta.accepted}})
                }
                "/account/balance" => json!({"balances": [{"value": "1000000000"}]}),
                "/search/transactions" if body["transaction_identifier"].is_null() => {
                    json!({"transactions": [], "total_count": 0})
                }
                "/search/transactions" if !rosetta.found || rosetta.unfound_reads > 0 => {
                    rosetta.unfound_reads = rosetta.unfound_reads.saturating_sub(1);
                    json!({"transactions": [], "total_count": 0})
                }
                "/search/transactions" => json!({"transactions": [{
                    "block_identifier": {"index": 7},
                    "transaction": {"transaction_identifier": body["transaction_identifier"],
                        "operations": [{"status": "COMPLETED"}]}}]}),
                other => panic!("unexpected Rosetta request {other}"),
            })
        })
        .await;
        let wallet = Wallet::import(Chain::Icp, &server.uri(), Secret::Phrase(SEED)).await;
        let built = wallet
            .build(wallet.request(&wallet.address, "0.001"))
            .await
            .unwrap();
        let signed = wallet.sign(&built).await.unwrap();
        held.lock().unwrap().accepted = signed.transaction_hash.clone().unwrap();
        wallet.broadcast(&signed).await.unwrap();
        let service = &wallet.service;
        // The transfer as if its ingress expiry had been `seconds` ago; when
        // that was, in milliseconds.
        let expired = |seconds: u64| {
            let id = signed.id.clone();
            async move {
                let mut stored = service.load_send_artifact(id).await.unwrap();
                let at = (crate::store::now_unix() * 1000.0) as u64 - seconds * 1000;
                let PreparedPayload::Icp(prepared) = &mut stored.prepared else {
                    panic!("not an ICP transfer");
                };
                prepared.ingress_expiry_ns = at * 1_000_000;
                stored.view.review_digest = stored.digest().unwrap();
                stored.view.revision += 1;
                service.save_send_artifact(&stored, &[]).await.unwrap();
                at
            }
        };
        let poll = || async {
            for tracker in service.status_trackers.write().await.values_mut() {
                tracker.next_check_at_unix = 0.0;
            }
            service.poll_pending_transactions(Chain::Icp).await.unwrap()
        };
        let record = || async {
            service
                .transaction(built.id.clone())
                .await
                .unwrap()
                .unwrap()
        };
        if !found {
            // Not a minute past on this device's clock, whatever Rosetta says.
            let expiry = expired(50).await;
            held.lock().unwrap().time = expiry + 600_000;
            assert!(poll().await.is_empty());
            assert_eq!(record().await.status, Status::Pending);
        }
        let expiry = expired(600).await;
        if !found {
            for (time, oldest) in [(expiry + 59_999, None), (expiry + 60_000, Some(5))] {
                {
                    let mut rosetta = held.lock().unwrap();
                    (rosetta.time, rosetta.oldest) = (time, oldest);
                }
                assert!(poll().await.is_empty(), "{time} {oldest:?}");
                assert_eq!(record().await.status, Status::Pending);
            }
        }
        {
            let mut rosetta = held.lock().unwrap();
            (rosetta.time, rosetta.oldest) = (expiry + 60_000, None);
            // The status read finds nothing; the read after the window does.
            (rosetta.found, rosetta.unfound_reads) = (found, u32::from(found));
        }
        assert_eq!(poll().await.len(), 1);
        let closed = record().await;
        if found {
            assert_eq!(closed.status, Status::Confirmed);
            assert_eq!(closed.failure_reason, None);
        } else {
            assert_eq!(closed.status, Status::Failed);
            assert_eq!(closed.failure_reason, Some(TransactionFailure::Expired));
        }
    }
}
