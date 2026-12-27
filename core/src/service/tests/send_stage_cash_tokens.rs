//! A CashToken's send from a wallet of one key, against a loopback
//! Blockbook and, under `/bcmr`, a token registry.
use super::*;
use crate::derivation::utxo_address::cash_token_address;
use crate::registry::TokenStandard;
use crate::registry::cash_token::{CashNft, fungible_totals, locking_script};
use crate::service::send_stage_support::{Secret, Wallet, funding, refusal};
use serde_json::{Value, json};
use std::sync::Mutex;
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

const CHAIN: Chain = Chain::BitcoinCash;
const KEY: &str = "0101010101010101010101010101010101010101010101010101010101010101";
/// The first address of BIP-39's test phrase at m/44'/145'/0'/0/0.
const RECIPIENT: &str = "bitcoincash:qqyx49mu0kkn9ftfj6hje6g2wfer34yfnq5tahq3q6";
const CATEGORY: [u8; 32] = [0xa1; 32];
const OTHER: [u8; 32] = [0xb2; 32];

/// The wallet's outputs, what was submitted, and the places the registry
/// gives the token.
#[derive(Default)]
struct Chainstate {
    /// Serial, value and the token the output carries, each output the first
    /// of a transaction of its own.
    outputs: Vec<(u8, u64, Option<CashToken>)>,
    submitted: Vec<String>,
}

fn token(category: [u8; 32], amount: u64) -> Option<CashToken> {
    CashToken::fungible(category, amount)
}

/// 1,000 and 500 of the token in outputs of their own; 10,000 beside an
/// NFT; another category; and coin.
fn held() -> Vec<(u8, u64, Option<CashToken>)> {
    let beside_nft = CashToken {
        nft: Some(CashNft {
            capability: 2,
            commitment: vec![7],
        }),
        ..token(CATEGORY, 10_000).unwrap()
    };
    vec![
        (1, 1_000, token(CATEGORY, 500)),
        (2, 800, token(CATEGORY, 1_000)),
        (3, 5_000, Some(beside_nft)),
        (4, 5_000, token(OTHER, 9_999)),
        (5, 100_000, None),
    ]
}

/// An output's transaction: its id and its bytes.
fn transaction(serial: u8, value: u64, token: &Option<CashToken>) -> (String, String) {
    let script = own_script();
    let field = match token {
        Some(token) => token.before(&script),
        None => script,
    };
    funding(serial, 0, field, value)
}

fn own_script() -> Vec<u8> {
    use bitcoin::hashes::Hash as _;
    let key: [u8; 32] = hex::FromHex::from_hex(KEY).unwrap();
    let key = bitcoin::secp256k1::SecretKey::from_slice(&key).unwrap();
    let public = key.public_key(&bitcoin::secp256k1::Secp256k1::new());
    let hash = bitcoin::hashes::hash160::Hash::hash(&public.serialize());
    crate::derivation::utxo_address::ParsedUtxoAddress::P2pkh(hash.to_byte_array()).script_pubkey()
}

fn answer(state: &mut Chainstate, request: &Request) -> ResponseTemplate {
    let path = request.url.path().to_string();
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    let own = |address: &str| {
        crate::send::account_utxo::source_script(CHAIN, address).unwrap() == own_script()
    };
    let body = match parts.as_slice() {
        ["bcmr", "api", "registries", category, "latest"] => {
            json!({"identities": {"id": {"2026-01-01T00:00:00.000Z":
                {"name": "Test", "token": {"category": category, "symbol": "TEST", "decimals": 2}}}}})
        }
        ["api", "v2", "block-index", _] => {
            json!({"blockHash": CHAIN.identity_block().unwrap().1})
        }
        ["api", "v2"] => {
            json!({"blockbook": {"bestHeight": 900_000}, "backend": {"blocks": 900_000}})
        }
        ["api", "v2", "utxo", address] if own(address) => json!(
            state
                .outputs
                .iter()
                .map(|(serial, value, token)| json!({
                    "txid": transaction(*serial, *value, token).0, "vout": 0,
                    "value": value.to_string(), "confirmations": 10, "height": 899_991,
                }))
                .collect::<Vec<_>>()
        ),
        ["api", "v2", "utxo", _] => json!([]),
        ["api", "v2", "address", address] => {
            let total: u64 = state.outputs.iter().map(|output| output.1).sum();
            let balance = if own(address) { total } else { 0 };
            json!({"page": 1, "totalPages": 1, "transactions": [],
                "balance": balance.to_string(), "unconfirmedBalance": "0", "txs": 0,
                "unconfirmedTxs": 0})
        }
        ["api", "v2", "tx", txid] => {
            let found = state
                .outputs
                .iter()
                .map(|(serial, value, token)| transaction(*serial, *value, token))
                .find(|(id, _)| id == txid);
            match found {
                Some((txid, raw)) => json!({"txid": txid, "hex": raw, "confirmations": 10,
                    "blockHeight": 899_991}),
                None => return ResponseTemplate::new(404),
            }
        }
        ["api", "v2", "sendtx", ..] => {
            let raw = String::from_utf8(request.body.clone()).unwrap();
            let sent: bitcoin::Transaction =
                bitcoin::consensus::encode::deserialize_hex(&raw).unwrap();
            state.submitted.push(raw);
            json!({"result": sent.compute_txid().to_string()})
        }
        _ => return ResponseTemplate::new(404),
    };
    ResponseTemplate::new(200).set_body_json(body)
}

async fn wallet(state: &Arc<Mutex<Chainstate>>) -> (Wallet, MockServer) {
    let server = MockServer::start().await;
    let reads = state.clone();
    Mock::given(any())
        .respond_with(move |request: &Request| answer(&mut reads.lock().unwrap(), request))
        .mount(&server)
        .await;
    let wallet = Wallet::import(CHAIN, &server.uri(), Secret::Key(KEY)).await;
    (wallet, server)
}

fn category() -> String {
    crate::registry::cash_token::category_identifier(&CATEGORY)
}

fn token_address() -> String {
    cash_token_address(CHAIN, RECIPIENT).unwrap()
}

/// The fungible tokens `fields` hold of the test's category.
fn holds<'a>(fields: impl IntoIterator<Item = &'a [u8]>) -> u64 {
    let totals = fungible_totals(fields).unwrap();
    assert!(totals.keys().all(|category| *category == CATEGORY));
    totals.get(&CATEGORY).copied().unwrap_or(0)
}

/// What a wallet holds of each category: the fungible tokens in outputs that
/// hold no NFT, which is what it can send. The registry divides them.
#[tokio::test]
async fn a_wallets_cash_tokens_are_what_it_can_send() {
    let state = Arc::new(Mutex::new(Chainstate {
        outputs: held(),
        ..Default::default()
    }));
    let (wallet, _server) = wallet(&state).await;
    let listed = wallet
        .service
        .wallet_held_tokens(wallet.id.clone())
        .await
        .unwrap();
    let mut listed: Vec<_> = listed
        .into_iter()
        .map(|token| (token.contract, token.standard, token.balance))
        .collect();
    listed.sort();
    let standard = Some(TokenStandard::CashToken);
    assert_eq!(
        listed,
        [
            (category(), standard, "15".to_string()),
            (
                crate::registry::cash_token::category_identifier(&OTHER),
                standard,
                "99.99".to_string()
            ),
        ]
    );
}

/// A send of 12.00: it takes the larger holding, then the smaller, and pays
/// the recipient 1,200 and the wallet the other 300. The outputs of the NFT
/// and of the other category are left alone. The build costs what was
/// quoted, the least output beside the network fee, and is broadcast as
/// signed.
#[tokio::test]
async fn a_cash_token_send_pays_out_all_that_its_inputs_held() {
    let state = Arc::new(Mutex::new(Chainstate {
        outputs: held(),
        ..Default::default()
    }));
    let (wallet, _server) = wallet(&state).await;
    let holding = wallet.hold_token("CashToken", &category(), 2, "15").await;
    wallet.service.hold_coin(&wallet.id, "0.001").await;
    let request = wallet
        .service
        .quoted_request(&wallet.id, &holding, "12", &token_address())
        .await
        .unwrap();
    assert_eq!(request.fee_sat, None);
    let quoted = request.fee_amount.clone().unwrap();
    let artifact = wallet.build(request).await.unwrap();
    let fee = artifact.review.network_fee.clone().unwrap().amount;
    let terms = artifact.review.transfer_terms.clone().unwrap();
    let carried = terms.carried_native.unwrap();
    assert_eq!(crate::amount::decimal::add(&fee, &carried), Some(quoted));

    let PreparedPayload::AccountTransfer(transfer) =
        wallet.service.prepared_payload(&artifact).await
    else {
        panic!("not an account transfer")
    };
    let spent: Vec<_> = transfer
        .inputs
        .iter()
        .map(|input| input.utxo.txid.to_string())
        .collect();
    let id = |index: usize| {
        let (serial, value, token) = &held()[index];
        transaction(*serial, *value, token).0
    };
    assert_eq!(spent, [id(1), id(0), id(4)]);
    let own = own_script();
    let to = crate::send::account_utxo::recipient_script(CHAIN, RECIPIENT).unwrap();
    let paid: Vec<_> = transfer
        .outputs
        .iter()
        .map(|(field, _)| (locking_script(field).unwrap().to_vec(), holds([&field[..]])))
        .collect();
    assert_eq!(paid, [(to, 1_200), (own.clone(), 300), (own, 0)]);
    // Each output that carries tokens holds the least the network relays,
    // three times what spending its bytes costs.
    for (field, value) in &transfer.outputs[..2] {
        assert_eq!(*value, 3 * (8 + 1 + field.len() as u64 + 148));
    }

    let signed = wallet.sign(&artifact).await.unwrap();
    wallet.broadcast(&signed).await.unwrap();
    let submitted = state.lock().unwrap().submitted.clone();
    let [raw] = submitted.as_slice() else {
        panic!("{submitted:?}")
    };
    let sent: bitcoin::Transaction = bitcoin::consensus::encode::deserialize_hex(raw).unwrap();
    assert_eq!(
        holds(
            sent.output
                .iter()
                .map(|output| output.script_pubkey.as_bytes())
        ),
        1_500
    );
    // At the network's 1 sat/B or more.
    assert!(transfer.fee >= sent.total_size() as u64);
}

/// All of a token leaves no token change, and here no coin worth an output;
/// one smallest unit takes the larger output alone, whose rest comes back.
#[tokio::test]
async fn a_cash_token_send_spends_no_more_outputs_than_it_needs() {
    let state = Arc::new(Mutex::new(Chainstate {
        outputs: held(),
        ..Default::default()
    }));
    let (wallet, _server) = wallet(&state).await;
    wallet.hold_token("CashToken", &category(), 2, "15").await;
    for (amount, paid) in [("15", vec![1_500]), ("0.01", vec![1, 999, 0])] {
        let request = wallet.token_request(&token_address(), amount, &category(), 2);
        let artifact = wallet.build(request).await.unwrap();
        let PreparedPayload::AccountTransfer(transfer) =
            wallet.service.prepared_payload(&artifact).await
        else {
            panic!("not an account transfer")
        };
        let amounts: Vec<_> = transfer
            .outputs
            .iter()
            .map(|(field, _)| holds([&field[..]]))
            .collect();
        assert_eq!(amounts, paid, "{amount}");
    }
}

/// Refused, with nothing built: a recipient whose address does not say it
/// takes CashTokens, more than the outputs without an NFT hold, a memo, and
/// other recipients. What the refusal asks for is an address in the
/// token-aware form.
#[tokio::test]
async fn a_cash_token_send_that_could_lose_tokens_is_refused() {
    let state = Arc::new(Mutex::new(Chainstate {
        outputs: held(),
        ..Default::default()
    }));
    let (wallet, _server) = wallet(&state).await;
    let holding = wallet.hold_token("CashToken", &category(), 2, "115").await;
    wallet.service.hold_coin(&wallet.id, "0.001").await;
    let plain = RECIPIENT;
    let base58 = crate::derivation::utxo_address::script_address(
        CHAIN,
        &crate::send::account_utxo::recipient_script(CHAIN, plain).unwrap(),
    )
    .unwrap();
    for address in [plain, &base58] {
        let request = wallet.token_request(address, "1", &category(), 2);
        let refused = refusal(wallet.build(request).await);
        assert!(
            refused.contains("is not an address for CashTokens"),
            "{refused}"
        );
        let quoted = wallet
            .service
            .quoted_request(&wallet.id, &holding, "1", address)
            .await;
        let refused = refusal(quoted);
        assert!(
            refused.contains("is not an address for CashTokens"),
            "{refused}"
        );
    }
    let request = wallet.token_request(&token_address(), "15.01", &category(), 2);
    let refused = refusal(wallet.build(request).await);
    assert!(refused.contains("Insufficient funds"), "{refused}");
    let mut noted = wallet.token_request(&token_address(), "1", &category(), 2);
    noted.memo = Some(crate::send::payment_memo::PaymentMemo {
        kind: crate::registry::PaymentMemoKind::MemoText,
        value: "note".into(),
    });
    assert!(wallet.build(noted).await.is_err());
    assert!(wallet.built_nothing().await);
}

/// A payment of the coin is paid from the coin alone, at any address, a
/// token-aware one too; where the token outputs' coin would be needed it is
/// refused.
#[tokio::test]
async fn a_coin_payment_leaves_the_token_outputs_alone() {
    let state = Arc::new(Mutex::new(Chainstate {
        outputs: held(),
        ..Default::default()
    }));
    let (wallet, _server) = wallet(&state).await;
    for address in [RECIPIENT.to_string(), token_address()] {
        let artifact = wallet
            .build(wallet.request(&address, "0.0009"))
            .await
            .unwrap();
        let PreparedPayload::AccountTransfer(transfer) =
            wallet.service.prepared_payload(&artifact).await
        else {
            panic!("not an account transfer")
        };
        assert_eq!(transfer.inputs.len(), 1);
        assert_eq!(transfer.inputs[0].utxo.value, 100_000);
    }
    let refused = refusal(wallet.build(wallet.request(RECIPIENT, "0.00105")).await);
    assert!(refused.contains("Insufficient funds"), "{refused}");
}

/// Something that can write the store cannot turn a signed-for payment into
/// one that destroys the rest of the tokens.
#[tokio::test]
async fn a_stored_send_with_its_token_change_taken_out_is_not_signed() {
    let state = Arc::new(Mutex::new(Chainstate {
        outputs: held(),
        ..Default::default()
    }));
    let (wallet, _server) = wallet(&state).await;
    wallet.hold_token("CashToken", &category(), 2, "15").await;
    let request = wallet.token_request(&token_address(), "12", &category(), 2);
    let artifact = wallet.build(request).await.unwrap();
    wallet.rewrite(&artifact, |stored| {
        let outputs = find_outputs(stored).expect("the prepared outputs");
        outputs.remove(1);
    });
    assert!(wallet.sign(&artifact).await.is_err());
}

fn find_outputs(value: &mut Value) -> Option<&mut Vec<Value>> {
    match value {
        Value::Object(fields) => {
            if fields.get("outputs").is_some_and(Value::is_array) && fields.contains_key("inputs") {
                return fields.get_mut("outputs").and_then(Value::as_array_mut);
            }
            fields.values_mut().find_map(find_outputs)
        }
        _ => None,
    }
}
