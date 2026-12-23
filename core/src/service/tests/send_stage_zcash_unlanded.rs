//! A Zcash send no indexer finds, once its expiry height is settled: a
//! transparent one, and a shielded one lightwalletd is asked about.
use super::*;
use crate::service::send_stage_support::{Secret, Wallet};
use crate::store::persistence_models::TransactionFailure;
use crate::store::wallet_domain::TransactionStatus as Status;
use serde_json::{Value, json};
use std::sync::Mutex;
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

const CHAIN: Chain = Chain::Zcash;
const PHRASE: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

/// What the indexer holds: its tip, whether the wallet's one output is still
/// unspent, and the send's confirmations once `unfound_reads` lookups have
/// found nothing.
struct Indexer {
    tip: u32,
    unspent: bool,
    found: Option<u64>,
    unfound_reads: u32,
}

/// Blockbook over `held`, whose one output pays the first address asked for.
async fn blockbook(held: Arc<Mutex<Indexer>>) -> MockServer {
    let owner = Mutex::new(None::<String>);
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(move |request: &Request| {
            let mut held = held.lock().unwrap();
            let path = request.url.path().to_string();
            let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
            let answer = |value: Value| ResponseTemplate::new(200).set_body_json(value);
            match parts.as_slice() {
                ["api", "v2", "block-index", "0"] => {
                    answer(json!({"blockHash": CHAIN.zcash_genesis().unwrap()}))
                }
                ["api", "v2"] => {
                    let branch =
                        |height| format!("{:08x}", CHAIN.zcash_consensus_branch(height).unwrap());
                    answer(json!({
                        "blockbook": {"coin": "Zcash", "decimals": 8, "bestHeight": held.tip},
                        "backend": {"blocks": held.tip, "consensus":
                            {"chaintip": branch(held.tip), "nextblock": branch(held.tip + 1)}},
                    }))
                }
                ["api", "v2", "utxo", address] => {
                    let mut owner = owner.lock().unwrap();
                    let owner = owner.get_or_insert_with(|| address.to_string());
                    answer(if held.unspent && owner == address {
                        json!([{"txid": "11".repeat(32), "vout": 1, "value": "1000000",
                            "confirmations": 6, "height": 1}])
                    } else {
                        json!([])
                    })
                }
                ["api", "v2", "tx", txid] => match held.found {
                    Some(confirmations) if held.unfound_reads == 0 => answer(json!({
                        "txid": txid, "confirmations": confirmations,
                        "blockHeight": (confirmations > 0).then_some(3_620_050),
                    })),
                    _ => {
                        held.unfound_reads = held.unfound_reads.saturating_sub(1);
                        ResponseTemplate::new(400).set_body_json(
                            json!({"error": format!("Transaction '{txid}' not found")}),
                        )
                    }
                },
                ["api", "v2", "sendtx", ..] => {
                    let raw = String::from_utf8(request.body.clone()).unwrap();
                    let txid = zcash_primitives::transaction::Transaction::read(
                        hex::decode(raw).unwrap().as_slice(),
                        zcash_protocol::consensus::BranchId::Sapling,
                    )
                    .unwrap()
                    .txid();
                    answer(json!({"result": txid.to_string()}))
                }
                _ => panic!("unexpected Blockbook request {path}"),
            }
        })
        .mount(&server)
        .await;
    server
}

/// A transfer no indexer finds closes as failed for its expiry once a tip
/// is the reorganization limit past its expiry height and an input of it is
/// still unspent. Not before, not while its input is spent, not while the
/// indexer holds it unconfirmed, not while the network has another indexer
/// that cannot be asked, and never once it is confirmed: then it takes its
/// outcome.
#[tokio::test]
async fn a_transfer_closes_as_expired_only_on_the_whole_proof() {
    let held = Arc::new(Mutex::new(Indexer {
        tip: 3_620_000,
        unspent: true,
        found: None,
        unfound_reads: 0,
    }));
    let server = blockbook(held.clone()).await;
    let wallet = Wallet::import(CHAIN, &server.uri(), Secret::Phrase(PHRASE)).await;
    let to = wallet.address.clone();
    let built = wallet.build(wallet.request(&to, "0.001")).await.unwrap();
    let signed = wallet.sign(&built).await.unwrap();
    wallet.broadcast(&signed).await.unwrap();
    let service = &wallet.service;
    let poll = || async {
        for tracker in service.status_trackers.write().await.values_mut() {
            tracker.next_check_at_unix = 0.0;
        }
        service.poll_pending_transactions(CHAIN).await.unwrap()
    };
    let record = || async {
        service
            .transaction(built.id.clone())
            .await
            .unwrap()
            .unwrap()
    };
    // Built at 3,620,000, so it expires at 3,620,121.
    let settled = 3_620_121 + 1_000;
    let stored = service.load_send_artifact(built.id.clone()).await.unwrap();
    for (tip, unspent, found) in [
        (settled - 1, true, None),
        (settled, false, None),
        (settled, true, Some(0)),
    ] {
        {
            let mut held = held.lock().unwrap();
            (held.tip, held.unspent, held.found) = (tip, unspent, found);
            // The status read finds nothing; the read after the window may.
            held.unfound_reads = 1;
        }
        assert!(poll().await.is_empty(), "{tip} {unspent} {found:?}");
        assert_eq!(record().await.status, Status::Pending);
    }
    {
        let mut held = held.lock().unwrap();
        (held.unspent, held.found, held.unfound_reads) = (false, Some(1_071), 0);
    }
    assert_eq!(
        service.zcash_unlanded(CHAIN, &stored).await.unwrap(),
        UnlandedSend::Landed(
            crate::api::transaction_status::TransactionStatus::Confirmed {
                succeeded: true,
                block: Some(3_620_050),
            }
        )
    );
    {
        let mut held = held.lock().unwrap();
        (held.unspent, held.found) = (true, None);
    }
    // The whole proof, from one of two servers the other of which cannot be
    // asked whether it is on the network.
    let serve = |endpoints: Vec<String>| async {
        let endpoints = crate::service::ChainEndpoints {
            chain_id: CHAIN,
            endpoints,
            capabilities: EndpointCapability::ALL.to_vec(),
        };
        service.serve(vec![endpoints]).await.unwrap();
        service.network_checks.forget();
    };
    serve(vec![server.uri(), "http://127.0.0.1:1".into()]).await;
    assert!(poll().await.is_empty());
    assert_eq!(record().await.status, Status::Pending);
    serve(vec![server.uri()]).await;
    assert_eq!(poll().await.len(), 1);
    let closed = record().await;
    assert_eq!(closed.status, Status::Failed);
    assert_eq!(closed.failure_reason, Some(TransactionFailure::Expired));
}

/// The mainnet transaction `name` of `zcash-nu7-transactions.json`, and the
/// height it expires at.
fn mined(name: &str) -> (String, u64) {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/zcash-nu7-transactions.json"
    ))
    .unwrap();
    let vector = &fixture[name];
    (
        vector["hex"].as_str().unwrap().into(),
        vector["expiry_height"].as_u64().unwrap(),
    )
}

/// A mainnet lightwalletd whose tip has settled `expiry`, and which knows
/// no transaction.
fn lightwalletd(expiry: u64) -> crate::api::lightwalletd::tests::Server {
    let mut server = crate::api::lightwalletd::tests::server("main", 419_200);
    server.tip = expiry + 1_000;
    server
}

/// The transaction spending output `index` of `first`, as a TEX payment's
/// second does.
fn spending(first: &str, index: u32, expiry: u64) -> String {
    use zcash_primitives::transaction::{TransactionData, TxVersion};
    use zcash_protocol::consensus::BranchId;
    use zcash_transparent::bundle::{Authorized, Bundle, OutPoint, TxIn};
    let network = CHAIN.zcash_network().unwrap();
    let first =
        crate::service::zcash_shielded::read_transaction(&network, &hex::decode(first).unwrap())
            .unwrap();
    let transaction = TransactionData::from_parts(
        TxVersion::V5,
        BranchId::Nu7,
        0,
        u32::try_from(expiry).unwrap().into(),
        Some(Bundle {
            vin: vec![TxIn::from_parts(
                OutPoint::new(*first.txid().as_ref(), index),
                Default::default(),
                u32::MAX,
            )],
            vout: first.transparent_bundle().unwrap().vout.clone(),
            authorization: Authorized,
        }),
        None,
        None,
        None,
    )
    .freeze()
    .unwrap();
    let mut raw = Vec::new();
    transaction.write(&mut raw).unwrap();
    hex::encode(raw)
}

/// A server proves a shielded transaction never landed from a tip the
/// reorganization limit past its expiry, not knowing it and listing it in
/// no block it could be in. Not knowing it is not enough: a node without a
/// transaction index does not either, and its blocks then give the outcome.
#[tokio::test]
async fn a_shielded_transaction_is_proved_by_the_blocks_it_could_be_in() {
    use crate::api::lightwalletd::tests::serve;
    let (raw, expiry) = mined("shielding");
    let send = ShieldedSend::read(CHAIN, &SignedPayload::Hex(raw.clone())).unwrap();
    assert_eq!((send.txid, send.hop.is_none()), (send.listed, true));
    assert_eq!(u64::from(send.expiry_height), expiry);
    let landed = |block| {
        Some(UnlandedSend::Landed(SendStatus::Confirmed {
            succeeded: true,
            block: Some(block),
        }))
    };
    let known = vec![(send.txid, hex::decode(&raw).unwrap())];
    for (what, tip, known, height, listed, outcome) in [
        ("not settled", expiry + 999, vec![], 0, None, None),
        (
            "nowhere",
            expiry + 1_000,
            vec![],
            0,
            None,
            Some(UnlandedSend::Expired),
        ),
        (
            "in the mempool",
            expiry + 1_000,
            known.clone(),
            0,
            None,
            None,
        ),
        (
            "on a fork",
            expiry + 1_000,
            known.clone(),
            u64::MAX,
            None,
            None,
        ),
        (
            "mined",
            expiry + 1_000,
            known,
            expiry - 9,
            None,
            landed(expiry - 9),
        ),
        (
            "first block",
            expiry + 1_000,
            vec![],
            0,
            Some(expiry - 240),
            landed(expiry - 240),
        ),
        (
            "last block",
            expiry + 1_000,
            vec![],
            0,
            Some(expiry),
            landed(expiry),
        ),
    ] {
        let mut server = lightwalletd(expiry);
        (server.tip, server.transactions, server.height) = (tip, known, height);
        server.listed = listed.map(|at| (at, send.txid)).into_iter().collect();
        let read = send.at(CHAIN, serve(server).await).await;
        assert_eq!(read.as_ref().ok(), outcome.as_ref(), "{what}: {read:?}");
    }
}

/// A TEX payment never landed where its first transaction did not, or where
/// the address between the two shows the first alone up to the expiry. Its
/// second is in no compact block, so the first landing proves nothing of it,
/// and nor does a server that does not list the first at that address.
#[tokio::test]
async fn a_tex_payment_is_proved_by_what_moved_at_its_one_time_address() {
    use crate::api::lightwalletd::tests::serve;
    let (first, expiry) = mined("transparent");
    let second = spending(&first, 0, expiry);
    let send = ShieldedSend::read(
        CHAIN,
        &SignedPayload::ZcashTransactions(vec![first.clone(), second.clone()]),
    )
    .unwrap();
    let address = send.hop.clone().unwrap();
    assert!(address.starts_with("t1"), "{address}");
    assert_ne!(send.txid, send.listed);
    let raw = |hex: &str, height| (hex::decode(hex).unwrap(), height);
    let paid = raw(&first, expiry - 20);
    let landed = UnlandedSend::Landed(SendStatus::Confirmed {
        succeeded: true,
        block: Some(expiry),
    });
    for (what, listed, moved, outcome) in [
        ("neither", None, vec![], Some(UnlandedSend::Expired)),
        ("no address index", Some(expiry - 20), vec![], None),
        (
            "the first alone",
            Some(expiry - 20),
            vec![paid.clone()],
            Some(UnlandedSend::Expired),
        ),
        (
            "both",
            Some(expiry - 20),
            vec![paid.clone(), raw(&second, expiry)],
            Some(landed),
        ),
        (
            "one past the blocks asked for",
            Some(expiry - 20),
            vec![paid, raw(&second, expiry + 1)],
            None,
        ),
    ] {
        let mut server = lightwalletd(expiry);
        server.listed = listed.map(|at| (at, send.listed)).into_iter().collect();
        (server.moved, server.address) = (moved, address.clone());
        let read = send.at(CHAIN, serve(server).await).await;
        assert_eq!(read.as_ref().ok(), outcome.as_ref(), "{what}: {read:?}");
    }
    // Two transactions that are no TEX payment.
    let unlinked = SignedPayload::ZcashTransactions(vec![second, first]);
    assert!(ShieldedSend::read(CHAIN, &unlinked).is_err());
}

/// The poll closes a shielded send as expired once two lightwalletd servers
/// prove it: not while one of the two cannot be reached, or is still a block
/// short of settling its expiry.
#[tokio::test]
async fn a_shielded_send_closes_as_expired_on_two_servers() {
    use crate::api::lightwalletd::tests::serve;
    use crate::send::payload::PreparedSubmission;
    use crate::send::stages::{NewArtifact, SendStage, StoredSend, WalletOperation};
    use crate::store::state::{AppSettingUpdate, StateCommand};
    const OWN: &str = "u14hxpxnwfzfujl6n36gfpr2e90mxzupmaksy3ly7ztgcey8qa06703yutk3m3u46tfkeywk9w69atu6zmdlp0lekh8jpsxmpzngrspf379dtgyvyfggtqlyvcq3wjr5y5xngex2qtsxheywdyzdfalk5clnms8wy3fje0j560wvsjm6d8";
    let held = Arc::new(Mutex::new(Indexer {
        tip: 3_620_000,
        unspent: false,
        found: None,
        unfound_reads: 0,
    }));
    let indexer = blockbook(held).await;
    let wallet = Wallet::import(CHAIN, &indexer.uri(), Secret::Phrase(PHRASE)).await;
    let service = &wallet.service;
    let (raw, expiry) = mined("shielding");
    let txid = crate::service::zcash_shielded::zcash_txid(
        &CHAIN.zcash_network().unwrap(),
        &hex::decode(&raw).unwrap(),
    )
    .unwrap();
    let mut stored = StoredSend::prepared(
        NewArtifact {
            request: wallet.request(OWN, "0.49985"),
            prepared: PreparedPayload::ZcashShielded(
                crate::send::zcash_shielded::PreparedZcashShielded {
                    proposal_hex: "00".into(),
                    payments: vec![],
                    fee_zat: 15_000,
                    transparent_in_zat: 50_000_000,
                    shielded_in_zat: 0,
                    change_zat: 49_985_000,
                    ephemeral_zat: 0,
                    spends_sapling: false,
                    uses_sapling: false,
                },
            ),
            sender: wallet.address.clone(),
            asset: "ZEC".into(),
            symbol: "ZEC".into(),
            staking: None,
            operation: Some(WalletOperation::ShieldTransparent {
                amount: "0.49985".into(),
            }),
            review: Default::default(),
            signing_payload_hex: String::new(),
        },
        |_, _| Default::default(),
    )
    .unwrap();
    let payload = SignedPayload::Hex(raw);
    stored.view.stage = SendStage::Signed;
    stored.view.signed_payload = Some(payload.to_string());
    stored.view.transaction_hash = Some(txid.clone());
    stored.submission = Some(PreparedSubmission {
        payload,
        transaction_hash: Some(txid.clone()),
        nonce: None,
    });
    stored.signed_digest = stored.submission_digest().unwrap();
    service.save_send_artifact(&stored, &[]).await.unwrap();
    let id = stored.view.id.clone();
    let record = serde_json::from_value(json!({
        "id": id, "walletId": wallet.id, "walletName": "Sender", "kind": "send",
        "status": "pending", "chainId": "zcash", "transactionHash": txid, "amount": "0.49985",
        "symbol": "ZEC", "assetDisplayName": "Zcash", "address": OWN, "createdAtUnix": 1.0,
    }))
    .unwrap();
    service.upsert_history_records(vec![record]).await.unwrap();
    let set = |update| async {
        service
            .apply_state_command(StateCommand::SetAppSetting { update })
            .await
            .unwrap()
    };
    let add = |endpoint: String| AppSettingUpdate::AddCustomEndpoint {
        chain_id: CHAIN,
        api: EndpointApi::Lightwalletd,
        endpoint,
        capabilities: vec![
            EndpointCapability::History,
            EndpointCapability::Verification,
        ],
    };
    let unreachable = "http://127.0.0.1:1".to_string();
    let mut syncing = lightwalletd(expiry);
    syncing.tip -= 1;
    let proving = serve(lightwalletd(expiry)).await;
    let polled = || async {
        for tracker in service.status_trackers.write().await.values_mut() {
            tracker.next_check_at_unix = 0.0;
        }
        service.poll_pending_transactions(CHAIN).await.unwrap();
        let record = service.transaction(id.clone()).await.unwrap().unwrap();
        (record.status, record.failure_reason)
    };
    for other in [unreachable, serve(syncing).await] {
        set(add(other.clone())).await;
        // Added last, so asked first.
        set(add(proving.clone())).await;
        assert_eq!(polled().await, (Status::Pending, None));
        for endpoint in [other, proving.clone()] {
            set(AppSettingUpdate::RemoveCustomEndpoint {
                chain_id: CHAIN,
                endpoint,
            })
            .await;
        }
    }
    set(add(serve(lightwalletd(expiry)).await)).await;
    set(add(proving)).await;
    assert_eq!(
        polled().await,
        (Status::Failed, Some(TransactionFailure::Expired))
    );
}
