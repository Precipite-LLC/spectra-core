//! A Cardano transaction lives a fixed span past the tip, is signed only
//! over the inputs it was reviewed with, and is broadcast only to a node on
//! its own network.
use super::*;
use crate::send::stages::SendStage;
use crate::service::send_stage_support::{Secret, Wallet, node_at, refusal};
use serde_json::{Value, json};
use std::sync::Mutex;
use wiremock::{
    Mock, ResponseTemplate,
    matchers::{method, path},
};

fn vector() -> Value {
    serde_json::from_str(include_str!(
        "../../../tests/fixtures/cardano-emurgo-witness.json"
    ))
    .unwrap()
}

/// What the Koios node says: its network's magic, the tip's slot, whether
/// the wallet's 1.17 ADA output has since gained a native asset, and the
/// reference script beside which it holds 50 ADA and a token more, if any.
struct Koios {
    magic: &'static str,
    tip: u64,
    changed: bool,
    reference_script: Option<Value>,
}

const MAINNET: &str = "764824073";
const SUBMITTED: &str = "/submittx";

async fn koios(live: Arc<Mutex<Koios>>) -> wiremock::MockServer {
    let server = node_at(move |url, body| {
        let live = live.lock().unwrap();
        let asset = json!({"policy_id": "a".repeat(56), "asset_name": "01", "quantity": "1"});
        Some(match url.path() {
            "/epoch_params" => json!([{"epoch_no": 660, "min_fee_a": 44, "min_fee_b": 155381,
                "min_fee_ref_script_cost_per_byte": 15,
                "coins_per_utxo_size": "4310", "max_tx_size": 16384, "max_val_size": 5000,
                "key_deposit": "2000000"}]),
            "/genesis" => json!([{"networkmagic": live.magic, "networkid": "Mainnet"}]),
            "/tip" => json!([{"abs_slot": live.tip, "block_height": live.tip / 20}]),
            // The account has used no address but the wallet's own.
            "/account_addresses" => json!([]),
            // No address has been used, and no asset is described or
            // programmable.
            "/address_info" | "/address_txs" | "/asset_info" | "/asset_utxos" => json!([]),
            "/address_utxos" => {
                let mut outputs = json!([
                    {"address": body["_addresses"][0], "tx_hash": "11".repeat(32), "tx_index": 0,
                        "value": "2000000", "is_spent": false, "asset_list": [asset]},
                    {"address": body["_addresses"][0], "tx_hash": "00".repeat(32), "tx_index": 0,
                        "value": "1170000", "is_spent": false,
                        "reference_script": null,
                        "asset_list": if live.changed { json!([asset]) } else { json!([]) }},
                ]);
                if let Some(script) = &live.reference_script {
                    outputs.as_array_mut().unwrap().push(json!({
                        "address": body["_addresses"][0], "tx_hash": "22".repeat(32), "tx_index": 0,
                        "value": "50000000", "is_spent": false, "asset_list": [asset],
                        "reference_script": script,
                    }));
                }
                crate::api::koios::listed(url, outputs)
            }
            other => panic!("unexpected Koios request {other}"),
        })
    })
    .await;
    // Koios accepts a submission with 202 and the transaction's id.
    Mock::given(method("POST"))
        .and(path(SUBMITTED))
        .respond_with(ResponseTemplate::new(202).set_body_json(json!("ab".repeat(32))))
        .with_priority(1)
        .mount(&server)
        .await;
    server
}

async fn wallet(tip: u64) -> (Wallet, wiremock::MockServer, Arc<Mutex<Koios>>) {
    let live = Arc::new(Mutex::new(Koios {
        magic: MAINNET,
        tip,
        changed: false,
        reference_script: None,
    }));
    let server = koios(live.clone()).await;
    let wallet = Wallet::import(
        Chain::Cardano,
        &server.uri(),
        Secret::Phrase(vector()["mnemonic"].as_str().unwrap()),
    )
    .await;
    (wallet, server, live)
}

fn recipient() -> String {
    vector()["address"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn a_cardano_transaction_lives_7200_slots_past_the_tip() {
    let (wallet, _server, _) = wallet(1_000).await;
    let built = wallet
        .build(wallet.request(&recipient(), "1"))
        .await
        .unwrap();
    let prepared = wallet.service.prepared_json(&built).await;
    assert_eq!(prepared["Cardano"]["ttl"], 8_200);
}

/// An output whose reference script Koios's answer does not measure is never
/// selected, since Conway charges its spend for the script's bytes: a send the
/// others fund leaves it, and one they do not says how much ADA, or that the
/// token, is in it. An NFT's or a token's output beside it is spent as ever.
#[tokio::test]
async fn an_output_with_an_unmeasured_reference_script_is_held_back_and_named() {
    let (wallet, _server, live) = wallet(1_000).await;
    live.lock().unwrap().reference_script =
        Some(json!({"hash": "ab".repeat(28), "size": null, "type": "timelock"}));
    let built = wallet
        .build(wallet.request(&recipient(), "1"))
        .await
        .unwrap();
    let prepared = wallet.service.prepared_json(&built).await;
    let inputs = prepared["Cardano"]["inputs"].as_array().unwrap();
    assert!(!inputs.is_empty());
    assert!(
        inputs
            .iter()
            .all(|input| input["tx_hash"] != "22".repeat(32)),
        "{inputs:?}"
    );
    let error = wallet
        .build(wallet.request(&recipient(), "5"))
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Not enough ADA can be sent: 50 ADA is in outputs that carry a reference script, which Spectra does not spend."
    );
    let token = format!("{}.01", "a".repeat(56));
    let mut request = wallet.request(&recipient(), "3");
    request.contract_address = Some(token.clone());
    let error = wallet.build(request).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "Not enough of this token can be sent: some is in an output that carries a reference script, which Spectra does not spend."
    );
}

/// One it does measure, a native script as Koios gives it, funds a send the
/// other outputs cannot, and signs.
#[tokio::test]
async fn an_output_with_a_measured_reference_script_is_spent() {
    let (wallet, _server, live) = wallet(1_000).await;
    live.lock().unwrap().reference_script = Some(json!({
        "hash": "02f68378e37af4545d027d0a9fa5581ac682897a3fc1f6d8f936ed2b",
        "type": "timelock", "size": null, "bytes": null,
        "value": {"type": "sig",
            "keyHash": "89d555c7a028bc560ea44e52a81c866088566f3a99c9989a5a183940"},
    }));
    let built = wallet
        .build(wallet.request(&recipient(), "5"))
        .await
        .unwrap();
    let prepared = wallet.service.prepared_json(&built).await;
    let inputs = prepared["Cardano"]["inputs"].as_array().unwrap();
    assert!(
        inputs
            .iter()
            .any(|input| input["tx_hash"] == "22".repeat(32) && input["script_size"] == 32),
        "{inputs:?}"
    );
    wallet.sign(&built).await.unwrap();
}

/// A quote prices the transaction the build makes of the recipient, amount
/// and memo entered: its fee, and the minimum ADA a token's own output
/// carries. The review then states the fee, and a transaction paying more
/// than was quoted is refused.
#[tokio::test]
async fn a_cardano_send_is_quoted_as_built_and_refused_above_its_quote() {
    use crate::registry::PaymentMemoKind;
    use crate::send::payment_memo::PaymentMemo;
    let units = |text: &str| crate::amount::decimal::to_units(text, 6).unwrap();
    // A slot of five bytes, as every current one is.
    let (wallet, _server, _) = wallet(100_000_000).await;
    let token = format!("{}.01", "a".repeat(56));
    let token_key = wallet
        .hold_token("Cardano Native Token", &token, 0, "1")
        .await;
    let mut state = wallet.service.stored_wallet(&wallet.id).await.unwrap();
    let mut coin = Chain::Cardano.native_holding_template();
    coin.amount = "3.17".into();
    let coin_key = coin.deployment_id();
    state.holdings.push(coin);
    wallet.service.upsert_wallet(state).await.unwrap();
    let memo = Some(PaymentMemo {
        kind: PaymentMemoKind::MemoText,
        value: "Invoice 1234".into(),
    });
    for (holding, amount, token) in [
        (&coin_key, "1", None),
        (&token_key, "1", Some(token.as_str())),
    ] {
        let input = crate::service::send_review::SendReviewInput {
            wallet_id: wallet.id.clone(),
            holding_key: holding.clone(),
            amount: amount.into(),
            destination: recipient(),
            overrides: None,
            memo: memo.clone(),
            expires_at: None,
            references: Vec::new(),
            options: None,
        };
        let review = wallet
            .service
            .review_owned_send(input.clone())
            .await
            .unwrap();
        let quoted = review.request.fee_amount.clone().unwrap();
        let built = wallet.service.build_owned_send(input).await.unwrap();
        let prepared = &wallet.service.prepared_json(&built).await["Cardano"];
        let fee = u128::from(prepared["fee"].as_u64().unwrap());
        let carried = match token {
            Some(_) => u128::from(prepared["outputs"][0]["lovelace"].as_u64().unwrap()),
            None => 0,
        };
        assert_eq!(units(&quoted), fee + carried);
        assert_eq!(units(&built.review.network_fee.unwrap().amount), fee);
        let mut request = review.request;
        request.fee_amount = Some(crate::amount::decimal::from_units(fee + carried - 1, 6));
        let error = refusal(wallet.build(request).await);
        assert!(error.contains("Network fee changed"), "{error}");
    }
    // With no recipient the longest is priced, and the maximum is lower.
    let quote = |to: String| {
        wallet.service.preview_owned_send(
            wallet.id.clone(),
            coin_key.clone(),
            "1".into(),
            to,
            None,
            None,
            None,
        )
    };
    let maximum = |quote: Option<crate::service::owned_send::OwnedSendPreview>| {
        units(&quote.unwrap().preview.max_sendable)
    };
    assert!(
        maximum(quote(recipient()).await.unwrap()) > maximum(quote(String::new()).await.unwrap())
    );
}

/// A memo is sent as the transaction's CIP-20 message, the review showing
/// it as typed; one past 256 bytes is refused before anything is built.
#[tokio::test]
async fn a_cardano_memo_is_signed_as_a_cip20_message() {
    use crate::registry::PaymentMemoKind;
    use crate::send::payment_memo::PaymentMemo;
    let (wallet, _server, _) = wallet(0).await;
    let memo = |value: &str| {
        Some(PaymentMemo {
            kind: PaymentMemoKind::MemoText,
            value: value.into(),
        })
    };
    let mut request = wallet.request(&recipient(), "1");
    request.memo = memo("Invoice 1234");
    let built = wallet.build(request).await.unwrap();
    let prepared = wallet.service.prepared_json(&built).await;
    assert_eq!(prepared["Cardano"]["message"], json!(["Invoice 1234"]));
    let signed = wallet.sign(&built).await.unwrap();
    assert_eq!(signed.memo, memo("Invoice 1234"));
    // {674: {"msg": ["Invoice 1234"]}} closes the transaction.
    assert!(
        signed
            .signed_payload
            .as_deref()
            .unwrap()
            .ends_with("a11902a2a1636d7367816c496e766f6963652031323334"),
    );
    let mut long = wallet.request(&recipient(), "1");
    long.memo = memo(&"a".repeat(257));
    let error = refusal(wallet.build(long).await);
    assert!(error.contains("1 to 256 bytes"), "{error}");
}

/// An input spent, or holding something other than it did, since the
/// review is a different transaction.
#[tokio::test]
async fn a_cardano_input_changed_since_review_refuses_signing() {
    let (wallet, _server, live) = wallet(0).await;
    let built = wallet
        .build(wallet.request(&recipient(), "1"))
        .await
        .unwrap();
    live.lock().unwrap().changed = true;
    let error = refusal(wallet.sign(&built).await);
    assert!(error.contains("Cardano input changed"), "{error}");
    let stored = wallet.stored(&built).await;
    assert_eq!(stored.stage, SendStage::Prepared);
    assert!(stored.signed_payload.is_none());
}

#[tokio::test]
async fn a_signed_cardano_transaction_is_broadcast_only_to_a_node_on_its_network() {
    let (wallet, server, live) = wallet(0).await;
    let built = wallet
        .build(wallet.request(&recipient(), "1"))
        .await
        .unwrap();
    let signed = wallet.sign(&built).await.unwrap();
    let submissions = || async {
        server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|request| request.url.path() == SUBMITTED)
            .map(|request| hex::encode(request.body))
            .collect::<Vec<_>>()
    };
    // Each broadcast as a process of its own, which asks the node its
    // network before it submits.
    live.lock().unwrap().magic = "1";
    wallet.service.network_checks.forget();
    let error = refusal(wallet.broadcast(&signed).await);
    assert!(error.contains("wrong network"), "{error}");
    assert!(submissions().await.is_empty());
    live.lock().unwrap().magic = MAINNET;
    wallet.service.network_checks.forget();
    wallet.broadcast(&signed).await.unwrap();
    assert_eq!(
        submissions().await,
        [signed.signed_payload.as_deref().unwrap()]
    );
}

/// A wallet spends from every address of its account it has used, each
/// input witnessed by its own address's key, and never reads an address
/// that only names its stake key.
#[tokio::test]
async fn a_cardano_wallet_spends_from_its_accounts_other_addresses() {
    let vectors: Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/cardano-account.json")).unwrap();
    let phrase = vectors["phrase"].as_str().unwrap().to_string();
    let account = &vectors["accounts"][0];
    let at = |role: u64, index: u64| {
        account["addresses"]
            .as_array()
            .unwrap()
            .iter()
            .find(|address| address["role"] == role && address["index"] == index)
            .unwrap()["address"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let (own, change) = (at(0, 0), at(1, 3));
    let stake = account["stake_address"].clone();
    let franken = vectors["franken"].clone();
    let asked = Arc::new(Mutex::new(Vec::<Value>::new()));
    let listed = asked.clone();
    let (own_row, change_row, used) = (
        own.clone(),
        change.clone(),
        json!([{
        "stake_address": stake, "addresses": [own, change, franken]}]),
    );
    let server = node_at(move |url, body| {
        Some(match url.path() {
            "/epoch_params" => json!([{"epoch_no": 660, "min_fee_a": 44, "min_fee_b": 155381,
                "min_fee_ref_script_cost_per_byte": 15,
                "coins_per_utxo_size": "4310", "max_tx_size": 16384, "max_val_size": 5000,
                "key_deposit": "2000000"}]),
            "/genesis" => json!([{"networkmagic": MAINNET, "networkid": "Mainnet"}]),
            "/tip" => json!([{"abs_slot": 0}]),
            "/account_addresses" => used.clone(),
            "/address_utxos" => {
                listed.lock().unwrap().push(body["_addresses"].clone());
                crate::api::koios::listed(
                    url,
                    json!([
                        {"address": own_row, "tx_hash": "11".repeat(32), "tx_index": 0,
                            "value": "1170000", "is_spent": false, "asset_list": []},
                        {"address": change_row, "tx_hash": "22".repeat(32), "tx_index": 1,
                            "value": "3000000", "is_spent": false, "asset_list": []},
                    ]),
                )
            }
            other => panic!("unexpected Koios request {other}"),
        })
    })
    .await;
    let wallet = Wallet::import(Chain::Cardano, &server.uri(), Secret::Phrase(&phrase)).await;
    assert_eq!(wallet.address, own);
    let built = wallet
        .build(wallet.request(&recipient(), "3.5"))
        .await
        .unwrap();
    let signed = wallet.sign(&built).await.unwrap();
    for addresses in asked.lock().unwrap().iter() {
        assert_eq!(*addresses, json!([own, change]));
    }
    // Both inputs spent, each address's key witnessing.
    let raw = hex::decode(signed.signed_payload.as_deref().unwrap()).unwrap();
    let transaction: ciborium::Value = ciborium::from_reader(raw.as_slice()).unwrap();
    let field = |value: &ciborium::Value, key: u64| {
        value
            .as_map()
            .unwrap()
            .iter()
            .find(|(k, _)| k.as_integer() == Some(key.into()))
            .map(|(_, v)| v.clone())
            .unwrap()
    };
    let untag = |value: ciborium::Value| match value {
        ciborium::Value::Tag(258, inner) => *inner,
        other => other,
    };
    let parts = transaction.as_array().unwrap();
    assert_eq!(untag(field(&parts[0], 0)).as_array().unwrap().len(), 2);
    let witnesses: Vec<Vec<u8>> = untag(field(&parts[1], 0))
        .as_array()
        .unwrap()
        .iter()
        .map(|witness| witness.as_array().unwrap()[0].as_bytes().unwrap().clone())
        .collect();
    let key_hash = |address: &str| {
        crate::derivation::cardano::decode_cardano_addr_bytes(address).unwrap()[1..29].to_vec()
    };
    let mut hashes: Vec<Vec<u8>> = witnesses
        .iter()
        .map(|key| {
            crate::derivation::cardano::verification_key_hash(key.as_slice().try_into().unwrap())
                .to_vec()
        })
        .collect();
    hashes.sort();
    let mut expected = [key_hash(&own), key_hash(&change)];
    expected.sort();
    assert_eq!(hashes, expected);
}

/// A transaction no status read finds closes as failed for its expiry once
/// the tip is Cardano's stability window past its `ttl` and a node holds an
/// input of it unspent. Not before, not while its inputs are spent or
/// unknown to the node, not by an answer of a server short of that tip, and
/// not when the node, asked after, finds the transaction: then it takes its
/// outcome.
#[tokio::test]
async fn a_transaction_closes_as_expired_only_on_the_whole_proof() {
    use crate::store::persistence_models::TransactionFailure;
    use crate::store::wallet_domain::TransactionStatus as Status;
    for found in [false, true] {
        let (wallet, server, live) = wallet(1_000).await;
        let built = wallet
            .build(wallet.request(&recipient(), "1"))
            .await
            .unwrap();
        let signed = wallet.sign(&built).await.unwrap();
        let hash = signed.transaction_hash.clone().unwrap();
        // Whether each output asked for is spent (`None`: not known), and
        // whether the node finds the transaction once a first read has not.
        let spent = Arc::new(Mutex::new(Some(true)));
        let asked = spent.clone();
        Mock::given(path("/utxo_info"))
            .respond_with(move |request: &wiremock::Request| {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                let rows: Vec<Value> = body["_utxo_refs"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|reference| {
                        let (hash, index) = reference.as_str()?.split_once('#')?;
                        let spent = (*asked.lock().unwrap())?;
                        Some(json!({"address": "addr", "tx_hash": hash,
                            "tx_index": index.parse::<u64>().ok()?, "value": "1170000",
                            "is_spent": spent, "asset_list": [], "block_height": 7}))
                    })
                    .collect();
                ResponseTemplate::new(200).set_body_json(rows)
            })
            .with_priority(1)
            .mount(&server)
            .await;
        let reads = Arc::new(Mutex::new(0));
        let (counted, landed) = (reads.clone(), hash.clone());
        Mock::given(path("/tx_info"))
            .respond_with(move |_: &wiremock::Request| {
                let mut reads = counted.lock().unwrap();
                *reads += 1;
                ResponseTemplate::new(200).set_body_json(if found && *reads > 1 {
                    json!([{"tx_hash": landed, "block_height": 77, "plutus_contracts": []}])
                } else {
                    json!([])
                })
            })
            .with_priority(1)
            .mount(&server)
            .await;
        // The height of the server that looks transactions up, which has
        // every one but this.
        let height = Arc::new(Mutex::new(0));
        let (read, unknown) = (height.clone(), hash.clone());
        Mock::given(path("/tx_status"))
            .respond_with(move |request: &wiremock::Request| {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                let since = *read.lock().unwrap() - 7;
                let rows: Vec<Value> = body["_tx_hashes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|hash| {
                        let known = hash.as_str() != Some(unknown.as_str());
                        json!({"tx_hash": hash, "num_confirmations": known.then_some(since)})
                    })
                    .collect();
                ResponseTemplate::new(200).set_body_json(rows)
            })
            .with_priority(1)
            .mount(&server)
            .await;
        wallet.broadcast(&signed).await.unwrap();
        *reads.lock().unwrap() = 0;
        let service = &wallet.service;
        let poll = || async {
            for tracker in service.status_trackers.write().await.values_mut() {
                tracker.next_check_at_unix = 0.0;
            }
            service
                .poll_pending_transactions(Chain::Cardano)
                .await
                .unwrap()
        };
        let record = || async {
            service
                .transaction(built.id.clone())
                .await
                .unwrap()
                .unwrap()
        };
        // Built at slot 1,000, so its `ttl` is 8,200.
        let settled: u64 = 8_200 + 129_600;
        if !found {
            for (tip, state, at) in [
                (settled - 1, Some(false), settled / 20),
                (settled, Some(true), settled / 20),
                (settled, None, settled / 20),
                (settled, Some(false), settled / 20 - 1),
            ] {
                live.lock().unwrap().tip = tip;
                *spent.lock().unwrap() = state;
                *height.lock().unwrap() = at;
                assert!(poll().await.is_empty(), "{tip} {state:?} {at}");
                assert_eq!(record().await.status, Status::Pending);
            }
        }
        live.lock().unwrap().tip = settled;
        *height.lock().unwrap() = settled / 20;
        *spent.lock().unwrap() = Some(found);
        assert_eq!(poll().await.len(), 1);
        let closed = record().await;
        if found {
            assert_eq!(closed.status, Status::Confirmed);
            assert_eq!(closed.receipt_block_number, Some(77));
        } else {
            assert_eq!(closed.status, Status::Failed);
            assert_eq!(closed.failure_reason, Some(TransactionFailure::Expired));
        }
    }
}
