//! A rune's quote beside its build: both plan one transaction, so the quote
//! states what the build pays, and a build that costs more is refused.
use super::*;
use crate::service::send_stage_support::{Secret, Wallet, etching_answer, refusal};
use serde_json::{Value, json};
use std::sync::Mutex;
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

const KEY: &str = "0101010101010101010101010101010101010101010101010101010101010101";
/// BIP-173's example address; Fractal Bitcoin's are written alike.
const RECIPIENT: &str = "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4";
const RUNE: &str = "840000:3";

/// What the indexers list for the wallet's one address, each output in the
/// block they have indexed, and the network's fee rate in sat/vB.
struct Chainstate {
    /// Outputs of coin alone: serial and value.
    plain: Vec<(u64, u64)>,
    rate: f64,
    /// How much less than its transaction the Ordinals indexer says the
    /// output holding the rune pays.
    understated: u64,
}

/// The output holding 12 of the rune, divisible to 2 places, and the least
/// coin.
const CARRIER: (u64, u64, u64) = (0xaa, 546, 1_200);

/// The wallet's output of `value`, the first of transaction `serial`: that
/// transaction's id and its bytes.
fn funding(serial: u64, value: u64) -> (String, String) {
    use bitcoin::hashes::Hash as _;
    let key: [u8; 32] = hex::FromHex::from_hex(KEY).unwrap();
    let key = bitcoin::secp256k1::SecretKey::from_slice(&key).unwrap();
    let secp = bitcoin::secp256k1::Secp256k1::new();
    let hash = bitcoin::hashes::hash160::Hash::hash(&key.public_key(&secp).serialize());
    let script = [&[0x00, 0x14][..], hash.as_byte_array()].concat();
    crate::service::send_stage_support::funding(serial as u8, 0, script, value)
}

fn outpoint(serial: u64, value: u64) -> String {
    funding(serial, value).0
}

/// Esplora, and under `/ordinals` the Ordinals indexer.
fn answer(chain: Chain, state: &Chainstate, request: &Request) -> ResponseTemplate {
    let path = request.url.path().to_string();
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    let (_, identity) = chain.identity_block().unwrap();
    let text = |text: String| ResponseTemplate::new(200).set_body_string(text);
    let body = |body: Value| ResponseTemplate::new(200).set_body_json(body);
    let data = |data: Value| body(json!({"code": 0, "msg": "ok", "data": data}));
    let rune = |amount: u64| {
        json!({"rune": "SPECTRATEST", "runeid": RUNE, "spacedRune": "SPECTRA•TEST",
            "amount": amount.to_string(), "symbol": "T", "divisibility": 2})
    };
    let (carrier, value, held) = CARRIER;
    if let ["ordinals", "v1", "indexer", rest @ ..] = parts.as_slice() {
        if let Some(height) = crate::api::unisat_open_api::indexed_height_answer(rest, 1) {
            return body(height);
        }
        return match rest {
            ["height", _, "block"] => data(json!({"id": identity})),
            ["runes", RUNE, "info"] => data(rune(0)),
            ["address", _, "runes", "balance-list"] => {
                data(json!({"start": 0, "total": 1, "detail": [rune(held)]}))
            }
            ["address", _, "brc20", "summary"] => {
                data(json!({"start": 0, "total": 0, "detail": []}))
            }
            ["address", _, "inscription-utxo-data"] => {
                data(json!({"cursor": 0, "total": 0, "utxo": []}))
            }
            ["address", address, "available-utxo-data"] => {
                body(crate::api::unisat_open_api::available_answer(
                    chain,
                    address,
                    &state
                        .plain
                        .iter()
                        .map(|(serial, value)| (outpoint(*serial, *value), 0, *value))
                        .collect::<Vec<_>>(),
                ))
            }
            ["address", address, "runes", RUNE, "utxo"] => {
                let script = crate::send::account_utxo::source_script(chain, address).unwrap();
                data(json!({"start": 0, "total": 1, "utxo": [{
                    "txid": outpoint(carrier, value), "vout": 0, "satoshi": value - state.understated,
                    "scriptPk": hex::encode(script), "address": address, "height": 1,
                    "confirmations": 6, "isSpent": false, "inscriptions": [],
                    "runes": [rune(held)],
                }]}))
            }
            other => panic!("unexpected Ordinals read {other:?}"),
        };
    }
    if let Some(etching) = etching_answer(chain, 2, &parts) {
        return etching;
    }
    match parts.as_slice() {
        ["block-height", _] => text(identity),
        ["fee-estimates"] => body(json!({"1": state.rate, "6": state.rate, "144": state.rate})),
        ["address", _, "utxo"] => body(json!(
            std::iter::once((carrier, value))
                .chain(state.plain.iter().copied())
                .map(
                    |(serial, value)| json!({"txid": outpoint(serial, value), "vout": 0,
                    "value": value, "status": {"confirmed": true, "block_height": 1}})
                )
                .collect::<Vec<_>>()
        )),
        ["tx", txid, "hex"] => std::iter::once((carrier, value))
            .chain(state.plain.iter().copied())
            .map(|(serial, value)| funding(serial, value))
            .find(|(id, _)| id == txid)
            .map_or(ResponseTemplate::new(404), |(_, raw)| text(raw)),
        // What the quote asks about the recipient: an unused address.
        ["address", _, "txs"] => body(json!([])),
        ["address", _] => {
            let none = json!({"funded_txo_sum": 0, "spent_txo_sum": 0, "tx_count": 0});
            body(json!({"chain_stats": none, "mempool_stats": none}))
        }
        other => panic!("unexpected Esplora read {other:?}"),
    }
}

/// A wallet of one key whose every read `state` answers.
async fn wallet(chain: Chain, state: &Arc<Mutex<Chainstate>>) -> (Wallet, MockServer) {
    let server = MockServer::start().await;
    let reads = state.clone();
    Mock::given(any())
        .respond_with(move |request: &Request| answer(chain, &reads.lock().unwrap(), request))
        .mount(&server)
        .await;
    let wallet = Wallet::import(chain, &server.uri(), Secret::Key(KEY)).await;
    (wallet, server)
}

/// One plain output, at 3 sat/vB.
fn one_coin() -> Chainstate {
    Chainstate {
        plain: vec![(1, 100_000)],
        rate: 3.0,
        understated: 0,
    }
}

/// A rune's quote states its network fee and the least output that carries
/// it, at the rate the build is given and over the coins it takes. A build
/// the wallet's coins have made dearer since is refused; one at the quote is
/// built, its review stating the fee, and the output with the transfer's
/// terms, though the network's rate has risen.
#[tokio::test]
async fn a_rune_send_dearer_than_its_quote_is_refused() {
    for chain in [Chain::Bitcoin, Chain::FractalBitcoin] {
        let state = Arc::new(Mutex::new(one_coin()));
        let (wallet, _server) = wallet(chain, &state).await;
        let holding = wallet.hold_token("Rune", RUNE, 2, "12").await;
        wallet.service.hold_coin(&wallet.id, "0.001").await;
        let request = wallet
            .service
            .quoted_request(&wallet.id, &holding, "7.5", RECIPIENT)
            .await
            .unwrap();
        assert_eq!(request.fee_sat, None);
        assert_eq!(request.fee_rate_svb.as_deref(), Some("3"));
        let quoted = request.fee_amount.clone().unwrap();

        // The one coin that paid the fee is gone, and ten small ones pay it.
        state.lock().unwrap().plain = (1..=10).map(|serial| (serial, 700)).collect();
        let refused = refusal(wallet.build(request.clone()).await);
        assert!(
            refused.contains("Network fee changed"),
            "{chain}: {refused}"
        );
        assert!(wallet.built_nothing().await, "{chain}");

        *state.lock().unwrap() = Chainstate {
            rate: 30.0,
            ..one_coin()
        };
        let review = wallet.build(request).await.unwrap().review;
        let fee = review.network_fee.unwrap().amount;
        let carried = review.transfer_terms.unwrap().carried_native.unwrap();
        assert_eq!(
            crate::amount::decimal::add(&fee, &carried),
            Some(quoted),
            "{chain}"
        );
    }
}

/// The output holding a rune is the Ordinals indexer's to list, and one it
/// lists for less than the output's transaction pays is not spent: the
/// difference would go to the fee.
#[tokio::test]
async fn a_rune_output_the_ordinals_indexer_understates_is_refused() {
    let state = Arc::new(Mutex::new(Chainstate {
        understated: 100,
        ..one_coin()
    }));
    let (wallet, _server) = wallet(Chain::Bitcoin, &state).await;
    wallet.hold_token("Rune", RUNE, 2, "12").await;
    let request = wallet.token_request(RECIPIENT, "7.5", RUNE, 2);
    let refused = refusal(wallet.build(request.clone()).await);
    assert!(
        refused.contains("states another amount or address for coin"),
        "{refused}"
    );
    assert!(wallet.built_nothing().await);
    state.lock().unwrap().understated = 0;
    wallet.build(request).await.unwrap();
}

/// A Bitcoin payment is held to its quote too: one the wallet's coins have
/// made dearer is refused, and one at the quote is built though the network's
/// rate has risen. At a rate the person picks, which the quote did not price,
/// it is built at that rate.
#[tokio::test]
async fn a_bitcoin_payment_dearer_than_its_quote_is_refused() {
    let state = Arc::new(Mutex::new(one_coin()));
    let (wallet, _server) = wallet(Chain::Bitcoin, &state).await;
    let holding = wallet.service.hold_coin(&wallet.id, "0.001").await;
    let request = wallet
        .service
        .quoted_request(&wallet.id, &holding, "0.0002", RECIPIENT)
        .await
        .unwrap();
    let quoted = request.fee_amount.clone().unwrap();

    state.lock().unwrap().plain = (1..=10).map(|serial| (serial, 5_000)).collect();
    let refused = refusal(wallet.build(request.clone()).await);
    assert!(refused.contains("Network fee changed"), "{refused}");
    assert!(wallet.built_nothing().await);

    *state.lock().unwrap() = Chainstate {
        rate: 30.0,
        ..one_coin()
    };
    let built = wallet.build(request.clone()).await.unwrap();
    assert_eq!(built.review.network_fee.unwrap().amount, quoted);

    let mut faster = request;
    crate::send::SendOptions {
        fee_rate: Some("30".into()),
        ..Default::default()
    }
    .apply(&mut faster)
    .unwrap();
    let built = wallet.build(faster).await.unwrap();
    let fee = built.review.network_fee.map(|fee| fee.amount).unwrap();
    assert!(crate::amount::decimal::to_f64(&fee) > crate::amount::decimal::to_f64(&quoted));
}
