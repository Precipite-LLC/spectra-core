//! VeChainThor transfers of VET, VTHO and another VIP-180 token built,
//! signed and broadcast against a mock node, and every refusal before
//! signing.
use super::*;
use crate::send::stages::SubmissionOutcome;
use crate::service::send_stage_support::{Secret, Wallet, node_at, refusal};
use serde_json::{Value, json};
use std::sync::Mutex;

const PHRASE: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
/// `m/44'/818'/0'/0/0` and `/1` of the phrase (`vechain-vectors.json`).
const SENDER: &str = "0xe5d846748409df0b23d5bd47ceb14afc1cbbbcb3";
const RECIPIENT: &str = "0xDb62FE39887b1b3b80a05e16596150CcDB12199e";
const ENERGY: &str = "0x0000000000000000000000000000456e65726779";
const B3TR: &str = "0x5ef79995fe8a89e0812330e4378eb2660cede699";
const VTHO: u128 = 1_000_000_000_000_000_000;
const BEST_ID: &str = "0x019457919ffa9de1528c77d107e94b18c9a110db1af40a0f4fda62238bd249d5";

/// What the mock node holds, which a test moves between stages.
struct Ledger {
    genesis: &'static str,
    best: u64,
    /// How far the best block's timestamp is from the device's clock, in
    /// seconds.
    best_offset: i64,
    base_fee: Option<u128>,
    /// The tip `/fees/priority` suggests.
    tip: u128,
    vet: u128,
    vtho: u128,
    b3tr: u128,
    /// Gas a token transfer adds for a recipient that does not exist yet
    /// (any but the sender and `RECIPIENT`), whose balance it creates.
    new_recipient_gas: u64,
    /// The id the node answers a submission with.
    accepted: Option<String>,
    submitted: Vec<String>,
    /// The newest finalized block's number.
    finalized: u64,
    /// Whether the node, asked on the chain up to that block, has it.
    has_finalized: bool,
    /// The send's receipt there: whether its clause ran.
    receipt: Option<bool>,
}

impl Default for Ledger {
    fn default() -> Self {
        Self {
            genesis: "0x00000000851caf3cfdb6e899cf5958bfb1ac3413d346d43539627e6be7ec1b4a",
            best: 26_498_961,
            best_offset: 0,
            base_fee: Some(10_000_000_000_000),
            tip: 500_000_000_000,
            vet: 2_000 * VTHO,
            vtho: 3 * VTHO,
            b3tr: 50,
            new_recipient_gas: 0,
            accepted: None,
            submitted: Vec::new(),
            finalized: 0,
            has_finalized: true,
            receipt: None,
        }
    }
}

fn word(value: u128) -> String {
    format!("0x{value:064x}")
}

fn call(data: String, gas: u64, vm_error: &str) -> Value {
    json!({"data": data, "events": [], "transfers": [], "gasUsed": gas,
           "reverted": !vm_error.is_empty(), "vmError": vm_error})
}

/// One clause run by the node: a balance or decimals read, a token
/// transfer, or VET to an address with no code.
fn run(ledger: &Ledger, clause: &Value, caller: Option<&str>) -> Value {
    let to = clause["to"].as_str().unwrap().to_ascii_lowercase();
    let data = clause["data"].as_str().unwrap();
    let held = match to.as_str() {
        ENERGY => ledger.vtho,
        B3TR => ledger.b3tr,
        _ => 0,
    };
    if data.starts_with("0x70a08231") {
        assert!(data.ends_with(&SENDER[2..]));
        return call(word(held), 870, "");
    }
    if data == "0x313ce567" {
        return call(word(if to == B3TR { 0 } else { 18 }), 302, "");
    }
    assert_eq!(
        caller,
        Some(SENDER),
        "a transfer is simulated from its sender"
    );
    if let Some(arguments) = data.strip_prefix("0xa9059cbb") {
        assert_eq!(clause["value"], "0x0");
        let amount = u128::from_str_radix(&arguments[64..], 16).unwrap();
        let recipient = format!("0x{}", &arguments[24..64]);
        let created = recipient != SENDER && recipient != RECIPIENT.to_ascii_lowercase();
        return if amount > held {
            call("0x".into(), 0, "execution reverted")
        } else if created {
            call(word(1), 28_326 + ledger.new_recipient_gas, "")
        } else {
            call(word(1), 28_326, "")
        };
    }
    assert_eq!(data, "0x");
    let value = crate::api::thor_rest::quantity(clause["value"].as_str().unwrap()).unwrap();
    if value > ledger.vet {
        call("0x".into(), 0, "insufficient balance for transfer")
    } else {
        call("0x".into(), 0, "")
    }
}

async fn thor(ledger: Arc<Mutex<Ledger>>) -> wiremock::MockServer {
    node_at(move |url, body| {
        let mut ledger = ledger.lock().unwrap();
        Some(match url.path() {
            "/blocks/0" => json!({"number": 0, "id": ledger.genesis}),
            "/blocks/best" => {
                let id = format!("0x{:08x}{}", ledger.best, &BEST_ID[10..]);
                let mut block = json!({"number": ledger.best, "id": id, "isTrunk": true,
                    "timestamp": crate::wallet_db::now_secs() + ledger.best_offset});
                if let Some(fee) = ledger.base_fee {
                    block["baseFeePerGas"] = json!(format!("0x{fee:x}"));
                }
                block
            }
            "/blocks/finalized" => {
                let id = format!("0x{:08x}{}", ledger.finalized, "fa".repeat(28));
                json!({"number": ledger.finalized, "id": id, "timestamp": 1_530_316_800})
            }
            path if path.ends_with("/receipt") => {
                // The status read, on the best chain, never finds the send.
                let Some(head) = url.query() else {
                    return Some(Value::Null);
                };
                assert_eq!(
                    head,
                    format!("head=0x{:08x}{}", ledger.finalized, "fa".repeat(28))
                );
                if !ledger.has_finalized {
                    return None;
                }
                match ledger.receipt {
                    None => Value::Null,
                    Some(ran) => json!({"reverted": !ran, "meta":
                        {"txID": path.split('/').nth(2).unwrap(), "blockNumber": ledger.best + 7}}),
                }
            }
            "/fees/priority" => json!({"maxPriorityFeePerGas": format!("0x{:x}", ledger.tip)}),
            "/accounts/*" | "/accounts/%2A" => {
                let caller = body["caller"].as_str();
                Value::Array(
                    body["clauses"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|clause| run(&ledger, clause, caller))
                        .collect(),
                )
            }
            "/transactions" => {
                ledger
                    .submitted
                    .push(body["raw"].as_str().unwrap().to_string());
                json!({"id": ledger.accepted.clone().unwrap()})
            }
            path if path == format!("/accounts/{SENDER}") => json!({
                "balance": format!("0x{:x}", ledger.vet),
                "energy": format!("0x{:x}", ledger.vtho),
                "hasCode": false,
            }),
            other => panic!("unexpected request {other}"),
        })
    })
    .await
}

async fn imported(ledger: &Arc<Mutex<Ledger>>) -> (Wallet, wiremock::MockServer) {
    let server = thor(Arc::clone(ledger)).await;
    let wallet = Wallet::import(Chain::Vechain, &server.uri(), Secret::Phrase(PHRASE)).await;
    assert_eq!(wallet.address, SENDER);
    (wallet, server)
}

fn prepared(stored: &StoredSend) -> &crate::send::vechain::PreparedVechainTransfer {
    match &stored.prepared {
        PreparedPayload::Vechain(prepared) => prepared,
        _ => panic!("not a VeChainThor transfer"),
    }
}

/// Sign and broadcast `built`, the node accepting it under the id it was
/// signed with, exactly once.
async fn sign_and_broadcast(
    wallet: &Wallet,
    ledger: &Arc<Mutex<Ledger>>,
    built: &crate::send::stages::SendArtifact,
) -> String {
    let signed = wallet.sign(built).await.unwrap();
    let id = signed.transaction_hash.clone().unwrap();
    assert!(id.starts_with("0x") && id.len() == 66);
    ledger.lock().unwrap().accepted = Some(id.clone());
    let broadcast = wallet.broadcast(&signed).await.unwrap();
    assert_eq!(broadcast.transaction_hash.as_deref(), Some(id.as_str()));
    assert!(
        broadcast
            .attempts
            .iter()
            .any(|attempt| attempt.outcome == SubmissionOutcome::Accepted)
    );
    let submitted = ledger.lock().unwrap().submitted.clone();
    assert_eq!(submitted.len(), 1);
    assert!(submitted[0].starts_with("0x51"));
    id
}

#[tokio::test]
async fn a_vet_transfer_is_priced_in_vtho_signed_and_accepted() {
    let ledger = Arc::new(Mutex::new(Ledger::default()));
    let (wallet, _server) = imported(&ledger).await;
    let built = wallet
        .build(wallet.request(RECIPIENT, "1234.5"))
        .await
        .unwrap();
    let stored = wallet
        .service
        .load_send_artifact(built.id.clone())
        .await
        .unwrap();
    let transfer = prepared(&stored);
    assert_eq!(transfer.chain_tag, 0x4a);
    assert_eq!(transfer.recipient, RECIPIENT.to_ascii_lowercase());
    assert_eq!(transfer.token, None);
    assert_eq!(transfer.amount, 1_234_500_000_000_000_000_000);
    // VET to an address with no code runs nothing: its intrinsic gas.
    assert_eq!(transfer.gas, 21_000);
    assert_eq!(transfer.max_priority_fee_per_gas, 500_000_000_000);
    assert_eq!(transfer.max_fee_per_gas, 20_500_000_000_000);
    assert_eq!(hex::encode(transfer.block_ref), &BEST_ID[2..18]);
    assert_eq!(transfer.expiration, 60);
    // 21,000 gas at the fee cap signed: twice the base fee, and the tip.
    assert_eq!(stored.request.fee_amount.as_deref(), Some("0.4305"));
    assert_eq!(
        built.signing_payload_hex,
        hex::encode(transfer.unsigned().unwrap())
    );
    sign_and_broadcast(&wallet, &ledger, &built).await;
}

/// A transfer's block reference is the best block a node states, held to the
/// device's clock by that block's timestamp and to the ten seconds between
/// blocks by its number, and to the lower of two servers'. At signing, a node
/// short of it by more than a minute's blocks refuses it.
#[tokio::test]
async fn a_block_the_network_has_not_reached_does_not_date_a_transfer() {
    let ledger = Arc::new(Mutex::new(Ledger::default()));
    let (wallet, _server) = imported(&ledger).await;
    let best = ledger.lock().unwrap().best;
    let build = || wallet.build(wallet.request(RECIPIENT, "1"));
    for offset in [62, -62] {
        ledger.lock().unwrap().best_offset = offset;
        assert!(refusal(build().await).contains("network time; check the clock"));
    }
    ledger.lock().unwrap().best_offset = 0;
    let slots = (crate::wallet_db::now_secs() - 1_530_316_800) as u64 / 10;
    ledger.lock().unwrap().best = slots + 10;
    assert_eq!(
        refusal(build().await),
        "VeChainThor node states a block the network cannot have reached"
    );
    assert!(wallet.built_nothing().await);

    let other = Arc::new(Mutex::new(Ledger::default()));
    let server = thor(Arc::clone(&other)).await;
    wallet.add_endpoint("thor-rest", &server.uri()).await;
    for (one, two) in [(best, best + 500), (best + 500, best)] {
        ledger.lock().unwrap().best = one;
        other.lock().unwrap().best = two;
        let built = build().await.unwrap();
        let PreparedPayload::Vechain(transfer) = wallet.service.prepared_payload(&built).await
        else {
            panic!("not a VeChainThor transfer");
        };
        assert_eq!(transfer.first_block(), best);
    }

    ledger.lock().unwrap().best = best;
    other.lock().unwrap().best = best;
    let built = build().await.unwrap();
    other.lock().unwrap().best = best - 7;
    assert_eq!(
        refusal(wallet.sign(&built).await),
        "VeChainThor transaction is valid only from a block the network has not reached; build and review again"
    );
    other.lock().unwrap().best = best - 6;
    wallet.sign(&built).await.unwrap();
}

/// One server's block dates no transfer where the network's other gives none,
/// here for having stopped; where the other is on another network, it is the
/// only one there is.
#[tokio::test]
async fn one_server_dates_a_transfer_only_where_there_is_no_other() {
    let build = |genesis: &'static str| async move {
        let (wallet, _server) = imported(&Arc::new(Mutex::new(Ledger::default()))).await;
        let other = Ledger {
            genesis,
            best_offset: -62,
            ..Default::default()
        };
        let server = thor(Arc::new(Mutex::new(other))).await;
        wallet.add_endpoint("thor-rest", &server.uri()).await;
        wallet.build(wallet.request(RECIPIENT, "1")).await
    };
    let network = |chain: Chain| chain.thor_network().unwrap().genesis_id;
    let refused = refusal(build(network(Chain::Vechain)).await);
    assert!(
        refused.contains("Only one of the network's servers answered"),
        "{refused}"
    );
    build(network(Chain::VechainTestnet)).await.unwrap();
}

/// VTHO has 18 places, so a fee past about 18.4 of it does not fit a `u64`,
/// which no VeChainThor rule holds it to: a transfer reviewed at one is
/// built, and one that costs more than its review is refused there too.
#[tokio::test]
async fn a_fee_past_a_u64_of_vtho_is_held_to_its_review() {
    let ledger = Arc::new(Mutex::new(Ledger {
        // 21,000 gas at twice this and the tip: 21 VTHO.
        base_fee: Some(499_750_000_000_000),
        vtho: 100 * VTHO,
        ..Default::default()
    }));
    let (wallet, _server) = imported(&ledger).await;
    let mut request = wallet.request(RECIPIENT, "1");
    request.fee_amount = Some("20.9".into());
    let refused = refusal(wallet.build(request.clone()).await);
    assert!(refused.contains("Network fee changed"), "{refused}");
    assert!(wallet.built_nothing().await);
    request.fee_amount = Some("21".into());
    let built = wallet.build(request).await.unwrap();
    assert_eq!(built.review.network_fee.unwrap().amount, "21");
}

#[tokio::test]
async fn vtho_and_another_vip180_token_are_sent_with_a_transfer_clause() {
    let ledger = Arc::new(Mutex::new(Ledger::default()));
    let (wallet, _server) = imported(&ledger).await;
    let built = wallet
        .build(wallet.token_request(RECIPIENT, "1.5", ENERGY, 18))
        .await
        .unwrap();
    let stored = wallet
        .service
        .load_send_artifact(built.id.clone())
        .await
        .unwrap();
    let transfer = prepared(&stored);
    assert_eq!(transfer.token.as_deref(), Some(ENERGY));
    assert_eq!(transfer.amount, 1_500_000_000_000_000_000);
    let (to, value, data) = transfer.clause().unwrap();
    assert_eq!((to.as_str(), value), (ENERGY, 0));
    // Intrinsic gas, the simulation's 28,326 and the 15,000 margin.
    assert_eq!(
        transfer.gas,
        crate::send::vechain::intrinsic_gas(&data) + 28_326 + 15_000
    );
    sign_and_broadcast(&wallet, &ledger, &built).await;

    // A token Spectra's catalog does not list, at its own decimals.
    let ledger = Arc::new(Mutex::new(Ledger::default()));
    let (wallet, _server) = imported(&ledger).await;
    let built = wallet
        .build(wallet.token_request(RECIPIENT, "50", B3TR, 0))
        .await
        .unwrap();
    let stored = wallet
        .service
        .load_send_artifact(built.id.clone())
        .await
        .unwrap();
    assert_eq!(prepared(&stored).token.as_deref(), Some(B3TR));
    assert_eq!(prepared(&stored).amount, 50);
    assert_eq!(
        stored.request.token_standard,
        Some(crate::registry::TokenStandard::Vip180)
    );
    sign_and_broadcast(&wallet, &ledger, &built).await;
}

#[tokio::test]
async fn what_the_network_would_refuse_is_refused_before_signing() {
    let ledger = Arc::new(Mutex::new(Ledger::default()));
    let (wallet, _server) = imported(&ledger).await;

    // More VET than the account holds: the simulation fails.
    assert!(
        refusal(wallet.build(wallet.request(RECIPIENT, "2000.1")).await)
            .contains("insufficient balance")
    );
    // More of a token than it holds.
    assert!(
        wallet
            .build(wallet.token_request(RECIPIENT, "51", B3TR, 0))
            .await
            .is_err()
    );
    // VTHO for the amount and the fee together.
    assert!(
        refusal(
            wallet
                .build(wallet.token_request(RECIPIENT, "2.9", ENERGY, 18))
                .await
        )
        .contains("amount plus the network fee")
    );
    // Decimals that are not the token's own.
    assert!(
        wallet
            .build(wallet.token_request(RECIPIENT, "1", ENERGY, 6))
            .await
            .is_err()
    );
    // A memo, which VeChainThor transfers do not carry.
    let mut memo = wallet.request(RECIPIENT, "1");
    memo.memo = Some(crate::send::payment_memo::PaymentMemo {
        kind: crate::registry::PaymentMemoKind::MemoText,
        value: "deposit".into(),
    });
    assert!(wallet.build(memo).await.is_err());
    // A recipient with a checksum letter in the wrong case.
    assert!(
        wallet
            .build(wallet.request(&RECIPIENT.replacen('D', "d", 1), "1"))
            .await
            .is_err()
    );

    // VET is there; the VTHO its gas can cost is not: enough at today's
    // base fee, not at the cap signed.
    ledger.lock().unwrap().vtho = VTHO * 43 / 100;
    assert!(
        refusal(wallet.build(wallet.request(RECIPIENT, "1")).await)
            .contains("Insufficient VTHO for the VeChainThor network fee")
    );
    assert!(wallet.built_nothing().await);

    // The VTHO is spent between review and signing.
    ledger.lock().unwrap().vtho = 3 * VTHO;
    let built = wallet.build(wallet.request(RECIPIENT, "1")).await.unwrap();
    ledger.lock().unwrap().vtho = 0;
    assert!(refusal(wallet.sign(&built).await).contains("VTHO"));
    ledger.lock().unwrap().vtho = 3 * VTHO;

    // The chain passes the transaction's expiration before signing.
    ledger.lock().unwrap().best += 60;
    assert!(refusal(wallet.sign(&built).await).contains("expired"));
}

#[tokio::test]
async fn another_network_or_a_block_without_a_base_fee_is_refused() {
    let ledger = Arc::new(Mutex::new(Ledger {
        // VeChainThor's testnet.
        genesis: "0x000000000b2bce3c70bc649a02749e8687721b09ed2e15997f466536b20bb127",
        ..Ledger::default()
    }));
    let (wallet, _server) = imported(&ledger).await;
    wallet.service.network_checks.forget();
    assert!(refusal(wallet.build(wallet.request(RECIPIENT, "1")).await).contains("genesis"));

    let ledger = Arc::new(Mutex::new(Ledger {
        base_fee: None,
        ..Ledger::default()
    }));
    let (wallet, _server) = imported(&ledger).await;
    assert!(refusal(wallet.build(wallet.request(RECIPIENT, "1")).await).contains("base fee"));
    assert!(wallet.built_nothing().await);
}

/// A transaction pays its tip in full and is signed for up to twice the
/// base fee: a node's base fee above 10^15 wei a gas, or a tip above the
/// base fee, is refused when a transfer is built and when it is quoted.
#[tokio::test]
async fn a_base_fee_or_tip_above_its_ceiling_is_refused() {
    const CEILING: u128 = 1_000_000_000_000_000;
    let ledger = Arc::new(Mutex::new(Ledger {
        vtho: 1_000 * VTHO,
        ..Ledger::default()
    }));
    let (wallet, _server) = imported(&ledger).await;
    let quote = || {
        wallet
            .service
            .preview_vechain_send(Chain::Vechain, SENDER, RECIPIENT, None, 1)
    };

    // At the ceilings, the transfer is priced at them.
    ledger.lock().unwrap().base_fee = Some(CEILING);
    ledger.lock().unwrap().tip = CEILING;
    let built = wallet.build(wallet.request(RECIPIENT, "1")).await.unwrap();
    let stored = wallet
        .service
        .load_send_artifact(built.id.clone())
        .await
        .unwrap();
    assert_eq!(prepared(&stored).max_priority_fee_per_gas, CEILING);
    assert_eq!(prepared(&stored).max_fee_per_gas, 3 * CEILING);
    assert_eq!(quote().await.unwrap().estimated_network_fee, "63");

    // A wei a gas past either.
    ledger.lock().unwrap().base_fee = Some(CEILING + 1);
    assert!(
        refusal(wallet.build(wallet.request(RECIPIENT, "1")).await)
            .contains("above the 1000000000000000 Spectra pays at most")
    );
    assert!(refusal(quote().await).contains("Spectra pays at most"));
    ledger.lock().unwrap().base_fee = Some(10_000_000_000_000);
    ledger.lock().unwrap().tip = 10_000_000_000_001;
    assert!(
        refusal(wallet.build(wallet.request(RECIPIENT, "1")).await).contains("above the base fee")
    );
    assert!(refusal(quote().await).contains("above the base fee"));
}

/// VTHO's quoted maximum builds: to the recipient named, and with none
/// named (the sender itself standing in) to any recipient, one whose
/// balance the transfer creates included. An amount's non-zero bytes cost
/// more intrinsic gas than its zero ones, so a maximum priced on the amount
/// asked for, or on a transfer to the sender itself, was refused as
/// insufficient.
#[tokio::test]
async fn the_quoted_vtho_maximum_builds() {
    const NEW: &str = "0x1111111111111111111111111111111111111111";
    let ledger = Arc::new(Mutex::new(Ledger {
        new_recipient_gas: 15_000,
        ..Ledger::default()
    }));
    let (wallet, _server) = imported(&ledger).await;
    for (destination, recipients) in [(RECIPIENT, vec![RECIPIENT]), (SENDER, vec![RECIPIENT, NEW])]
    {
        let quote = wallet
            .service
            .preview_vechain_send(
                Chain::Vechain,
                SENDER,
                destination,
                Some((ENERGY, 18)),
                VTHO,
            )
            .await
            .unwrap();
        for to in recipients {
            let built = wallet
                .build(wallet.token_request(to, &quote.max_sendable, ENERGY, 18))
                .await
                .unwrap_or_else(|error| panic!("{destination} {to}: {error}"));
            let stored = wallet
                .service
                .load_send_artifact(built.id.clone())
                .await
                .unwrap();
            let fee =
                crate::amount::decimal::to_units(stored.request.fee_amount.as_ref().unwrap(), 18)
                    .unwrap();
            assert!(
                prepared(&stored).amount + fee <= 3 * VTHO,
                "{destination} {to}"
            );
        }
    }
}

/// A quote states the cap the build signs, so a build within it goes ahead,
/// and one a risen base fee puts above it is refused.
#[tokio::test]
async fn a_transfer_that_can_cost_more_than_was_quoted_is_refused() {
    let ledger = Arc::new(Mutex::new(Ledger::default()));
    let (wallet, _server) = imported(&ledger).await;
    let quoted = wallet
        .service
        .preview_vechain_send(Chain::Vechain, SENDER, RECIPIENT, Some((ENERGY, 18)), VTHO)
        .await
        .unwrap()
        .estimated_network_fee;
    let mut request = wallet.token_request(RECIPIENT, "1", ENERGY, 18);
    request.fee_amount = Some(quoted.clone());
    let built = wallet.build(request.clone()).await.unwrap();
    let stored = wallet.service.load_send_artifact(built.id).await.unwrap();
    assert_eq!(stored.request.fee_amount, Some(quoted));
    *ledger.lock().unwrap().base_fee.as_mut().unwrap() += 1;
    let error = refusal(wallet.build(request).await);
    assert!(error.contains("Network fee changed"), "{error}");
}

#[tokio::test]
async fn a_quote_prices_vet_and_vtho_in_vtho() {
    let ledger = Arc::new(Mutex::new(Ledger::default()));
    let (wallet, _server) = imported(&ledger).await;
    let vet = wallet
        .service
        .preview_vechain_send(Chain::Vechain, SENDER, RECIPIENT, None, 1)
        .await
        .unwrap();
    assert_eq!(vet.estimated_network_fee, "0.4305");
    // The fee is VTHO's, so all the VET can go.
    assert_eq!(vet.spendable_balance, "2000");
    assert_eq!(vet.max_sendable, "2000");
    let vtho = wallet
        .service
        .preview_vechain_send(Chain::Vechain, SENDER, RECIPIENT, Some((ENERGY, 18)), 1)
        .await
        .unwrap();
    assert_eq!(vtho.spendable_balance, "3");
    // The fee is the amount's; the maximum leaves the fee of an amount as
    // wide as the balance, eight bytes, with none of them zero.
    let per_gas = 20_500_000_000_000u128;
    let fee_with = |amount: u128| {
        let data = crate::send::evm::encode_erc20_transfer(&RECIPIENT.to_ascii_lowercase(), amount)
            .unwrap();
        u128::from(crate::send::vechain::intrinsic_gas(&data) + 28_326 + 15_000) * per_gas
    };
    assert_eq!(
        crate::amount::decimal::to_units(&vtho.estimated_network_fee, 18),
        Some(fee_with(1))
    );
    assert_eq!(
        crate::amount::decimal::to_units(&vtho.max_sendable, 18),
        Some(3 * VTHO - fee_with(u128::from(u64::MAX)))
    );
    // A token whose transfer the balance cannot run is priced as a typical
    // one.
    ledger.lock().unwrap().vtho = 0;
    let empty = wallet
        .service
        .preview_vechain_send(Chain::Vechain, SENDER, RECIPIENT, Some((ENERGY, 18)), VTHO)
        .await
        .unwrap();
    assert_eq!(empty.max_sendable, "0");
    assert!(!crate::amount::decimal::is_zero(
        &empty.estimated_network_fee
    ));
}

/// In a store moved to another device no stored send is authentic. A transfer
/// that never landed closes there by its row all the same, as the id its
/// record holds vouches for it, and not by a row whose last block was moved
/// up. Neither is broadcast from there.
#[tokio::test]
async fn a_moved_store_closes_only_a_transfer_its_id_vouches_for() {
    use crate::store::persistence_models::TransactionFailure;
    use crate::store::wallet_domain::TransactionStatus as Status;
    for altered in [true, false] {
        let ledger = Arc::new(Mutex::new(Ledger::default()));
        let (wallet, _server) = imported(&ledger).await;
        let built = wallet.build(wallet.request(RECIPIENT, "1")).await.unwrap();
        sign_and_broadcast(&wallet, &ledger, &built).await;
        wallet.move_to_another_device();
        // Built on block 26,498,961, for the 60 blocks after it.
        let last = 26_498_961 + 60;
        if altered {
            wallet.rewrite(&built, |payload| {
                let mut stored: StoredSend = serde_json::from_value(payload.take()).unwrap();
                let PreparedPayload::Vechain(prepared) = &mut stored.prepared else {
                    panic!("not a VeChainThor transfer");
                };
                prepared.expiration -= 1;
                stored.view.review_digest = stored.digest().unwrap();
                stored.validate().unwrap();
                *payload = serde_json::to_value(&stored).unwrap();
            });
        }
        {
            let mut ledger = ledger.lock().unwrap();
            ledger.finalized = if altered { last - 1 } else { last };
            (ledger.has_finalized, ledger.receipt) = (true, None);
        }
        let service = &wallet.service;
        service.status_trackers.write().await.clear();
        service
            .poll_pending_transactions(Chain::Vechain)
            .await
            .unwrap();
        let record = service.transaction(built.id.clone()).await;
        let record = record.unwrap().unwrap();
        assert_eq!(
            (record.status, record.failure_reason),
            if altered {
                (Status::Pending, None)
            } else {
                (Status::Failed, Some(TransactionFailure::Expired))
            }
        );
        assert!(refusal(wallet.broadcast(&built).await).contains("altered"));
    }
}

/// A transfer no status read finds closes as failed for its expiration once
/// a node has finalized the last block that can include it and does not
/// hold it on the chain up to that block. Not a block before, not when the
/// node does not have that block, and not when it finds the transfer: then
/// it takes its outcome.
#[tokio::test]
async fn a_transfer_closes_as_expired_only_on_the_whole_proof() {
    use crate::store::persistence_models::TransactionFailure;
    use crate::store::wallet_domain::TransactionStatus as Status;
    for found in [None, Some(true), Some(false)] {
        let ledger = Arc::new(Mutex::new(Ledger::default()));
        let (wallet, _server) = imported(&ledger).await;
        let built = wallet.build(wallet.request(RECIPIENT, "1")).await.unwrap();
        sign_and_broadcast(&wallet, &ledger, &built).await;
        let service = &wallet.service;
        let poll = || async {
            for tracker in service.status_trackers.write().await.values_mut() {
                tracker.next_check_at_unix = 0.0;
            }
            service
                .poll_pending_transactions(Chain::Vechain)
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
        // Built on block 26,498,961, for the 60 blocks after it.
        let last = 26_498_961 + 60;
        if found.is_none() {
            for (finalized, has_finalized) in [(last - 1, true), (last, false)] {
                {
                    let mut ledger = ledger.lock().unwrap();
                    (ledger.finalized, ledger.has_finalized) = (finalized, has_finalized);
                }
                assert!(poll().await.is_empty(), "{finalized} {has_finalized}");
                assert_eq!(record().await.status, Status::Pending);
            }
        }
        {
            let mut ledger = ledger.lock().unwrap();
            (ledger.finalized, ledger.has_finalized, ledger.receipt) = (last, true, found);
        }
        assert_eq!(poll().await.len(), 1);
        let closed = record().await;
        match found {
            None => {
                assert_eq!(closed.status, Status::Failed);
                assert_eq!(closed.failure_reason, Some(TransactionFailure::Expired));
            }
            Some(ran) => {
                assert_eq!(closed.status, Status::executed(ran));
                assert_ne!(closed.failure_reason, Some(TransactionFailure::Expired));
            }
        }
    }
}
