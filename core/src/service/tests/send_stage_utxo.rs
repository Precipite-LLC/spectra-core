//! Account input selection and each network's fee rule.
//!
//! An account transfer as the service builds and signs it, against each
//! account network's own indexer: the outputs it spends come from every
//! address the account holds, each signed for by that address's key, and an
//! output gone since the review is not signed for. Zcash's transfer is bound
//! to its network upgrade and expiry height as well.

use super::*;
use crate::api::endpoint::EndpointApi;
use crate::secrets::backends::InMemorySecretStore;
use crate::secrets::wallet::store_seed_phrase;
use crate::send::SendExecutionRequest;
use crate::send::account_utxo::AccountProtocol;
use crate::send::stages::{SendStage, SubmissionOutcome};
use crate::service::address_discovery::UtxoDerivation;
use crate::store::state::WalletState;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Mutex;
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

fn input(index: u8, value: u64, script: &[u8]) -> UtxoPreparedInput {
    UtxoPreparedInput {
        source: UtxoSendSource {
            address: format!("a{index}"),
            derivation_path: None,
            script_pubkey: script.to_vec(),
        },
        utxo: crate::api::utxo::UtxoInput::fixture(
            &hex::encode([index; 32]),
            u32::from(index),
            value,
            script.to_vec(),
        ),
        height: None,
    }
}

const P2PKH: [u8; 25] = {
    let mut script = [0u8; 25];
    script[0] = 0x76;
    script[1] = 0xa9;
    script[2] = 0x14;
    script[23] = 0x88;
    script[24] = 0xac;
    script
};

/// A rate is multiplied as the decimal written and rounded up once: 1.1
/// over 110 vB is 121, which a binary float rounds to 122.
#[test]
fn a_fee_rate_is_priced_exactly_and_rounded_up() {
    assert_eq!(fee_for_vsize("1.1", 110).unwrap(), 121);
    assert_eq!(fee_for_vsize("1.001", 141).unwrap(), 142);
    assert_eq!(fee_for_vsize("0.0000000000000000001", 141).unwrap(), 1);
    assert_eq!(fee_for_vsize("18446744073709551615", 1).unwrap(), u64::MAX);
    for rate in ["0", "-1", "NaN", "1e3", "18446744073709551616"] {
        assert!(fee_for_vsize(rate, 2).is_err(), "{rate}");
    }
}

/// The largest outputs are spent first, only as many as the amount and
/// their fee need; change below the dust floor joins the fee; a reviewed fee
/// below what the inputs now take is refused, and too little is refused.
#[test]
fn selection_spends_the_largest_outputs_it_needs() {
    let policy = FeePolicy::PerKilobyte(1_000);
    let candidates = vec![
        input(1, 5_000, &P2PKH),
        input(2, 50_000, &P2PKH),
        input(3, 20_000, &P2PKH),
    ];
    let selection = select(
        Vec::new(),
        candidates.clone(),
        &[(P2PKH.to_vec(), 60_000)],
        &policy,
        &P2PKH,
        546,
        None,
    )
    .unwrap();
    assert_eq!(
        selection
            .inputs
            .iter()
            .map(|input| input.utxo.value)
            .collect::<Vec<_>>(),
        [50_000, 20_000]
    );
    // Two inputs and two outputs fit one kilobyte.
    assert_eq!((selection.fee, selection.change), (1_000, 9_000));
    // 70,000 - 69,000 - 1,000 leaves nothing; 69,500 leaves 500, dust.
    let exact = select(
        Vec::new(),
        candidates.clone(),
        &[(P2PKH.to_vec(), 69_000)],
        &policy,
        &P2PKH,
        546,
        None,
    )
    .unwrap();
    assert_eq!((exact.fee, exact.change), (1_000, 0));
    let dust = select(
        Vec::new(),
        candidates.clone(),
        &[(P2PKH.to_vec(), 68_500)],
        &policy,
        &P2PKH,
        546,
        None,
    )
    .unwrap();
    assert_eq!((dust.fee, dust.change), (1_500, 0));
    assert!(
        select(
            Vec::new(),
            candidates.clone(),
            &[(P2PKH.to_vec(), 74_500)],
            &policy,
            &P2PKH,
            546,
            None
        )
        .is_err()
    );
    // A reviewed fee: at least the policy's, and paid as reviewed.
    let fixed = select(
        Vec::new(),
        candidates.clone(),
        &[(P2PKH.to_vec(), 60_000)],
        &policy,
        &P2PKH,
        546,
        Some(2_000),
    )
    .unwrap();
    assert_eq!((fixed.fee, fixed.change), (2_000, 8_000));
    assert!(
        select(
            Vec::new(),
            candidates,
            &[(P2PKH.to_vec(), 60_000)],
            &policy,
            &P2PKH,
            546,
            Some(999)
        )
        .is_err()
    );
}

/// Whatever sets a spend's fee, a rate, a reviewed fee or a parent's
/// package, it is refused above 10,000 a virtual byte over the size it was
/// priced at; change too small to stand that joins it is not counted.
#[test]
fn no_fee_passes_the_ceiling_rate() {
    let candidates = vec![input(1, 10_000_000, &P2PKH)];
    let pick = |policy: &FeePolicy, amount: u64, fee: Option<u64>| {
        select(
            Vec::new(),
            candidates.clone(),
            &[(P2PKH.to_vec(), amount)],
            policy,
            &P2PKH,
            546,
            fee,
        )
    };
    // One input, a payment and change: 10 + 148 + 68 bytes.
    let legacy = FeePolicy::PerKilobyte(1_000);
    assert_eq!(
        pick(&legacy, 1_000_000, Some(2_260_000)).unwrap().fee,
        2_260_000
    );
    let refused = pick(&legacy, 1_000_000, Some(2_260_001)).err().unwrap();
    assert!(
        refused.to_string().contains("Invalid fee rate"),
        "{refused}"
    );
    // A child whose package rate of 100 sat/vB puts 13,000 on its own.
    let package = FeePolicy::Package {
        rate: "100".into(),
        parent_vsize: 30_000,
        parent_fee: 0,
        floor: 1,
    };
    let refused = pick(&package, 1_000_000, None).err().unwrap();
    assert!(
        refused.to_string().contains("Invalid fee rate"),
        "{refused}"
    );
    // At the ceiling rate, 500 left after a change output's fee builds no
    // change output: the transaction without one is priced at the ceiling,
    // and the 500 and the change output's fee join it uncounted.
    let rate = FeePolicy::Rate(MAX_FEE_RATE.to_string());
    let size = rate
        .size(&Shape {
            inputs: vec![P2PKH.as_slice()],
            outputs: vec![25, 25],
        })
        .unwrap();
    let folded = pick(&rate, 10_000_000 - size * MAX_FEE_RATE - 500, None).unwrap();
    assert_eq!((folded.fee, folded.change), (size * MAX_FEE_RATE + 500, 0));
}

const P2WPKH: [u8; 22] = {
    let mut script = [7u8; 22];
    script[0] = 0x00;
    script[1] = 0x14;
    script
};

const P2TR: [u8; 34] = {
    let mut script = [7u8; 34];
    script[0] = 0x51;
    script[1] = 0x20;
    script
};

/// A spend whose change does not stand is priced as the transaction built,
/// without a change output: it does not pay a P2WPKH change output's 31 vB
/// or a Taproot one's 43. What is left after its fee joins that fee, up to
/// one short of the dust threshold and the change output's fee together;
/// from there it is change.
#[test]
fn a_changeless_spend_pays_for_no_change_output() {
    let policy = FeePolicy::Rate("10".into());
    for (script, change_vsize) in [(P2WPKH.as_slice(), 31), (P2TR.as_slice(), 43)] {
        let size = |outputs: usize| {
            policy
                .size(&Shape {
                    inputs: vec![script],
                    outputs: vec![script.len(); outputs],
                })
                .unwrap()
        };
        assert_eq!(size(2) - size(1), change_vsize);
        let (bare, with_change) = (10 * size(1), 10 * size(2));
        // A spend of one 100,000 coin leaving `left` for the fee and change.
        let pick = |left: u64| {
            select(
                Vec::new(),
                vec![input(1, 100_000, script)],
                &[(script.to_vec(), 100_000 - left)],
                &policy,
                script,
                546,
                None,
            )
            .map(|selection| (selection.fee, selection.change))
        };
        assert_eq!(pick(bare).unwrap(), (bare, 0));
        assert!(pick(bare - 1).is_err());
        assert_eq!(pick(with_change - 1).unwrap(), (with_change - 1, 0));
        assert_eq!(pick(with_change + 545).unwrap(), (with_change + 545, 0));
        assert_eq!(pick(with_change + 546).unwrap(), (with_change, 546));
    }
}

/// A reviewed fee pays for the transaction built: one paying the
/// transaction without change builds it, less than the dust threshold left
/// beside it joining it; one short of that, or of the change output that
/// what is left would need, is refused.
#[test]
fn a_reviewed_fee_pays_for_the_transaction_built() {
    let policy = FeePolicy::Rate("10".into());
    let size = |outputs: usize| {
        policy
            .size(&Shape {
                inputs: vec![P2WPKH.as_slice()],
                outputs: vec![22; outputs],
            })
            .unwrap()
    };
    let (bare, with_change) = (10 * size(1), 10 * size(2));
    let pick = |left: u64, fee: u64| {
        select(
            Vec::new(),
            vec![input(1, 100_000, &P2WPKH)],
            &[(P2WPKH.to_vec(), 100_000 - left)],
            &policy,
            &P2WPKH,
            546,
            Some(fee),
        )
        .map(|selection| (selection.fee, selection.change))
    };
    assert_eq!(pick(bare, bare).unwrap(), (bare, 0));
    assert_eq!(pick(bare + 545, bare).unwrap(), (bare + 545, 0));
    assert_eq!(
        pick(with_change + 546, with_change).unwrap(),
        (with_change, 546)
    );
    for (left, fee) in [(bare, bare - 1), (bare + 546, bare)] {
        let refused = pick(left, fee).err().unwrap().to_string();
        assert!(
            refused.contains("Network fee changed"),
            "{left} {fee}: {refused}"
        );
    }
}

/// Each network's fee follows its size: Bitcoin's rate times the virtual
/// size, the legacy networks' fee per started kilobyte, ZIP-317's logical
/// actions and Decred's ten atoms a byte, at least the network's static fee.
#[test]
fn fees_follow_each_networks_rule() {
    let shape = |inputs: usize| Shape {
        inputs: vec![P2PKH.as_slice(); inputs],
        outputs: vec![25, 25],
    };
    let size = |policy: &FeePolicy, inputs| policy.size(&shape(inputs)).unwrap();
    let fee = |policy: &FeePolicy, inputs| policy.fee(&shape(inputs)).unwrap();
    let rate = FeePolicy::Rate("2.5".into());
    assert_eq!(fee(&rate, 1), (size(&rate, 1) * 5).div_ceil(2));
    let legacy = FeePolicy::PerKilobyte(1_000_000);
    assert_eq!(size(&legacy, 1), 10 + 148 + 68);
    assert_eq!(fee(&legacy, 1), 1_000_000);
    assert_eq!(
        fee(&legacy, 7),
        2_000_000,
        "1,114 bytes start a second kilobyte"
    );
    assert_eq!(fee(&FeePolicy::Zip317, 1), 10_000);
    assert_eq!(fee(&FeePolicy::Zip317, 3), 15_000);
    let decred = FeePolicy::Decred(2_000);
    assert_eq!(fee(&decred, 1), (16 + 166 + 72) * 10);
    assert_eq!(
        FeePolicy::Decred(1_000_000).fee(&shape(1)).unwrap(),
        1_000_000
    );
}

/// A Kaspa fee is the 100 sompi a gram rusty-kaspa relays at (`100_000` a
/// kilogram, `mining/src/mempool/config.rs` at 2607c462) over the compute
/// mass kaspa-wasm's calculator counts for the spend, signed by one Schnorr
/// key an input (`account-utxo-transactions.json`).
#[test]
fn kaspa_fees_cover_the_mass_kaspa_wasm_counts() {
    let fixtures: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/account-utxo-transactions.json"
    ))
    .unwrap();
    let masses = fixtures["kaspa_masses"].as_array().unwrap();
    let coin = [0x20; 34];
    for case in masses {
        let inputs = case["inputs"].as_u64().unwrap() as usize;
        let shape = Shape {
            inputs: vec![coin.as_slice(); inputs],
            outputs: case["outputs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|script| script.as_str().unwrap().len() / 2)
                .collect(),
        };
        let fee = FeePolicy::Kaspa(1_000).fee(&shape).unwrap();
        assert_eq!(fee, case["mass"].as_u64().unwrap() * 100, "{case}");
    }
}

/// What a network is paid without an indexer's rate is relayed: the
/// registry's fee, or its lowest rate, is at least the node's default minimum
/// relay fee over the signed size, and the smallest output at least the
/// node's dust limit for a P2PKH one, both read from the node's source.
#[tokio::test]
async fn registry_fees_and_dust_meet_each_nodes_relay_policy() {
    // A dust rate per kilobyte over the 182 bytes that create a P2PKH output
    // and spend it (`GetDustThreshold`).
    let dust = |per_kilobyte: u64| per_kilobyte * (34 + 148) / 1_000;
    // (network, minimum relay fee per kilobyte, smallest P2PKH output): the
    // nodes' DEFAULT_MIN_RELAY_TX_FEE and DUST_RELAY_TX_FEE.
    let nodes = [
        // dashpay/dash src/policy/policy.h at b4bb84a2.
        (Chain::Dash, 1_000, dust(3_000)),
        // bitcoin-cash-node/bitcoin-cash-node src/validation.h and
        // src/policy/policy.h at 07576013; its policy.cpp triples the rate.
        (Chain::BitcoinCash, 1_000, dust(3 * 1_000)),
        // bitcoin-sv/bitcoin-sv src/validation.h, and the one satoshi of
        // src/primitives/transaction.h, at 6504a3af.
        (Chain::BitcoinSV, 250, 1),
        // BTCGPU/BTCGPU src/validation.h and src/policy/policy.h at 1b85f095.
        (Chain::BitcoinGold, 1_000, dust(3_000)),
        // Bitcoin-ABC/bitcoin-abc src/policy/policy.h at 9dd46a82.
        (Chain::Ecash, 1_000, dust(3_000)),
        // dogecoin/dogecoin src/validation.h, a tenth of
        // RECOMMENDED_MIN_TX_FEE, and DEFAULT_DUST_LIMIT in
        // src/policy/policy.h, at 13ab626e.
        (Chain::Dogecoin, 100_000, 1_000_000),
        // qtumproject/qtum src/policy/policy.h at 493ab77f.
        (Chain::Qtum, 400_000, dust(400_000)),
        // DigiByte-Core/digibyte src/policy/policy.h at c5449487.
        (Chain::Digibyte, 100_000, dust(30_000)),
        // fractal-bitcoin/fractald src/policy/policy.h at 8c22167f.
        (Chain::FractalBitcoin, 100, dust(3_000)),
        // decred/dcrd internal/mempool/policy.go at fb1f4b70:
        // DefaultMinRelayTxFee, and in `isDust` three times it over a
        // 36-byte output and the 165 bytes that spend it.
        (Chain::Decred, 10_000, 3 * (36 + 165) * 10),
    ];
    let service = WalletService::new(Vec::new()).unwrap();
    for (chain, relay, smallest) in nodes {
        let lowest = chain.min_fee_rate().map(|rate| rate.to_string());
        let policy = service
            .account_fee_policy(chain, lowest.as_deref())
            .await
            .unwrap();
        for inputs in [1usize, 2, 7, 100] {
            let count = inputs as u64;
            // P2PKH coins to two P2PKH outputs. Decred's size is dcrwallet's
            // EstimateSerializeSize (decred/dcrwallet
            // wallet/txsizes/size.go at 54b85b33).
            let size = if chain == Chain::Decred {
                15 + 166 * count + 2 * 36
            } else {
                10 + 148 * count + 2 * 34
            };
            let fee = policy
                .fee(&Shape {
                    inputs: vec![P2PKH.as_slice(); inputs],
                    outputs: vec![25, 25],
                })
                .unwrap();
            assert!(fee * 1_000 >= relay * size, "{chain}: {fee} for {size}");
        }
        assert!(change_dust(chain, &P2PKH).unwrap() >= smallest, "{chain}");
    }
}

/// A Kaspa spend is relayed only within KIP-9's storage mass limit, which
/// charges an output small beside the coins it spends: more inputs are
/// taken while their change is too small to stand, and a spend no
/// selection fits is refused rather than signed.
#[test]
fn kaspa_selection_keeps_within_the_storage_mass_limit() {
    // Pay-to-pubkey Schnorr: a push of 32 bytes and OP_CHECKSIG.
    let p2pk = [[0x20].as_slice(), &[7; 32], &[0xac]].concat();
    let policy = FeePolicy::Kaspa(1_000);
    let kas = 100_000_000;
    let fits = |selection: &Selection, amount: u64| {
        let values: Vec<u64> = selection.inputs.iter().map(|i| i.utxo.value).collect();
        let outputs: Vec<u64> = std::iter::once(amount)
            .chain((selection.change > 0).then_some(selection.change))
            .collect();
        crate::send::kaspa::storage_mass(&values, &outputs).unwrap()
            <= crate::send::kaspa::MAXIMUM_STANDARD_MASS
    };
    // One coin pays 10 KAS and returns about 90 as change.
    let candidates = vec![input(1, 100 * kas, &p2pk), input(2, kas, &p2pk)];
    let plain = select(
        Vec::new(),
        candidates.clone(),
        &[(p2pk.to_vec(), 10 * kas)],
        &policy,
        &p2pk,
        1_000,
        None,
    )
    .unwrap();
    assert_eq!(plain.inputs.len(), 1);
    assert!(fits(&plain, 10 * kas));
    // 99.995 KAS from the large coin leaves change of about 0.005 KAS,
    // which storage mass refuses; the second coin raises it past one KAS.
    let amount = 100 * kas - 500_000;
    let widened = select(
        Vec::new(),
        candidates.clone(),
        &[(p2pk.to_vec(), amount)],
        &policy,
        &p2pk,
        1_000,
        None,
    )
    .unwrap();
    assert_eq!(widened.inputs.len(), 2);
    assert!(widened.change > kas);
    assert!(fits(&widened, amount));
    // 0.05 KAS beside a 100 KAS coin can never be relayed.
    let refused = select(
        Vec::new(),
        candidates,
        &[(p2pk.to_vec(), 5_000_000)],
        &policy,
        &p2pk,
        1_000,
        None,
    )
    .err()
    .unwrap();
    assert!(refused.to_string().contains("storage mass"), "{refused}");
    // Elsewhere the limit does not apply.
    assert!(FeePolicy::PerKilobyte(1_000).admits(&[100 * kas], &[1_000]));
}

const SEED: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

/// What an account network's indexer holds and reports.
#[derive(Default)]
struct Ledger {
    /// Each address's confirmed outputs: (txid, vout, value).
    outputs: HashMap<String, Vec<(String, u32, u64)>>,
    /// Zcash: the tip, and a consensus branch the indexer claims in place
    /// of the network's own.
    height: u32,
    claimed_branch: Option<u32>,
    /// What a submission is answered with, and every one received.
    accepted_hash: String,
    submitted: Vec<String>,
    /// Whether Esplora refuses every submission, as a node does one whose
    /// fee is under its floor.
    refuses: bool,
    /// The raw transactions behind the outputs, which a send reads each
    /// output it spends from: txid to hex and confirmations; Kaspa's to
    /// kaspa-rest's JSON.
    transactions: HashMap<String, (String, u64)>,
    /// A block hash the indexer names in place of the network's identity
    /// block: another network's indexer.
    claimed_identity: Option<String>,
    /// Outputs the Ordinals indexer leaves out of the available ones: they
    /// carry an inscription or a rune.
    inscribed: HashSet<(String, u32)>,
    /// Inscriptions the Ordinals indexer knows: id, number and the output
    /// holding it, which it leaves out of the available ones too.
    inscriptions: Vec<(String, i64, (String, u32))>,
    /// The runes the Ordinals indexer lists in an output: each rune's id
    /// and amount. Every rune is "RUNE•<id>", divisible to 2 places.
    runes: HashMap<(String, u32), Vec<(String, u128)>>,
    /// The places the rune `840000:3` was etched with, where not those 2.
    etched: Option<u64>,
    /// The BRC-20 balances it lists for an address: ticker and overall,
    /// in units of 18 places.
    brc20: Vec<(String, String, u128)>,
    /// Whether the Ordinals indexer has yet to index the block holding every
    /// output, block 1.
    lagging: bool,
    /// The one output it lists in block 2, above the block 1 it has indexed.
    unindexed: Option<(String, u32)>,
    /// How many of an address's available outputs it pages, where it counts
    /// more than it lists.
    listed: Option<usize>,
    /// Transactions of one output each that Esplora lists spending another
    /// output: txid, the outpoint spent, fee, weight and whether confirmed.
    spenders: Vec<(String, (String, u32), u64, u64, bool)>,
    /// Transactions the indexer no longer knows, as once a replacement
    /// evicted them. Esplora answers each read of one "Transaction not
    /// found", but its status, which it answers unconfirmed.
    gone: HashSet<String>,
}

impl Ledger {
    /// The outputs of the address a path names, whatever form of it the
    /// client sends (Bitcoin Cash's CashAddr for a legacy address).
    fn held(&self, chain: Chain, address: &str) -> Vec<(String, u32, u64)> {
        self.outputs
            .iter()
            .find(|(held, _)| {
                crate::service::send_stage_support::same_utxo_address(chain, held, address)
            })
            .map(|(_, outputs)| outputs.clone())
            .unwrap_or_default()
    }
}

/// The answer `chain`'s default indexer gives to `request`: JSON, but for
/// a block hash Esplora writes as text, and Chronik's protobuf.
fn indexer_response(chain: Chain, ledger: &mut Ledger, request: &Request) -> ResponseTemplate {
    let path = request.url.path().to_string();
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    if let ["ordinals", "v1", "indexer", "height", height, "block"] = parts.as_slice() {
        let (identity, hash) = chain.identity_block().unwrap();
        assert_eq!(height.parse::<u64>().unwrap(), identity, "{chain}");
        return ResponseTemplate::new(200).set_body_json(json!({"code": 0, "msg": "ok", "data": {
            "id": ledger.claimed_identity.clone().unwrap_or(hash), "height": identity,
        }}));
    }
    if let ["ordinals", "v1", "indexer", rest @ ..] = parts.as_slice()
        && let Some(body) = ordinals_answer(chain, ledger, rest, request)
    {
        return ResponseTemplate::new(200).set_body_json(body);
    }
    if let Some(etching) = crate::service::send_stage_support::etching_answer(
        chain,
        ledger.etched.unwrap_or(2),
        &parts,
    ) {
        return etching;
    }
    if let ["tx", txid, rest @ ..] = parts.as_slice()
        && ledger.gone.contains(*txid)
    {
        return match rest {
            ["status"] => ResponseTemplate::new(200).set_body_json(json!({"confirmed": false})),
            _ => ResponseTemplate::new(404).set_body_string("Transaction not found"),
        };
    }
    match (chain.default_api().unwrap(), parts.as_slice()) {
        (EndpointApi::Esplora, ["block-height", height]) => {
            let (identity, hash) = chain.identity_block().unwrap();
            assert_eq!(height.parse::<u64>().unwrap(), identity, "{chain}");
            ResponseTemplate::new(200)
                .set_body_string(ledger.claimed_identity.clone().unwrap_or(hash))
        }
        (EndpointApi::Esplora, ["tx"]) => {
            ledger
                .submitted
                .push(String::from_utf8(request.body.clone()).unwrap());
            if ledger.refuses {
                return ResponseTemplate::new(400).set_body_string(
                    r#"sendrawtransaction RPC error: {"code":-26,"message":"min relay fee not met, 282 < 1410"}"#,
                );
            }
            ResponseTemplate::new(200).set_body_string(ledger.accepted_hash.clone())
        }
        (EndpointApi::Chronik, ["block", height]) => {
            let (identity, hash) = chain.identity_block().unwrap();
            assert_eq!(height.parse::<u64>().unwrap(), identity, "{chain}");
            ResponseTemplate::new(200).set_body_bytes(crate::api::chronik::block_answer(
                identity as i32,
                &ledger.claimed_identity.clone().unwrap_or(hash),
            ))
        }
        (EndpointApi::Chronik, ["broadcast-tx"]) => {
            let (raw, answer) = crate::api::chronik::accept_broadcast(&request.body);
            ledger.submitted.push(hex::encode(raw));
            ResponseTemplate::new(200).set_body_bytes(answer)
        }
        (EndpointApi::Chronik, ["script", "p2pkh", hash, "utxos"]) => {
            let script = crate::derivation::utxo_address::ParsedUtxoAddress::P2pkh(
                hex::decode(hash).unwrap().try_into().unwrap(),
            )
            .script_pubkey();
            let outputs: Vec<_> = ledger
                .outputs
                .iter()
                .find(|(address, _)| {
                    crate::send::account_utxo::source_script(chain, address).unwrap() == script
                })
                .map(|(_, outputs)| outputs.clone())
                .unwrap_or_default()
                .into_iter()
                .map(|(txid, vout, value)| (txid, vout, value as i64, 1))
                .collect();
            ResponseTemplate::new(200)
                .set_body_bytes(crate::api::chronik::script_utxos_answer(script, &outputs))
        }
        (EndpointApi::Blockbook, ["api", "v2", "tx", txid]) if ledger.gone.contains(*txid) => {
            ResponseTemplate::new(400)
                .set_body_json(json!({"error": format!("Transaction '{txid}' not found")}))
        }
        (EndpointApi::Blockbook, ["api", "v2", "tx", txid]) => {
            let (hex, confirmations) = match ledger.transactions.get(*txid) {
                Some((hex, confirmations)) => (Some(hex), *confirmations),
                None => (None, 6),
            };
            // Blockbook's height of a transaction in the mempool is -1.
            let height = if confirmations > 0 { 1 } else { -1 };
            ResponseTemplate::new(200).set_body_json(json!({
                "txid": txid, "hex": hex, "confirmations": confirmations, "blockHeight": height,
            }))
        }
        (EndpointApi::Blockcypher, ["txs", "push"]) => {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            ledger.submitted.push(body["tx"].as_str().unwrap().into());
            ResponseTemplate::new(201).set_body_json(json!({"tx": {"hash": ledger.accepted_hash}}))
        }
        (EndpointApi::Whatsonchain, ["tx", "raw"]) => {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            ledger
                .submitted
                .push(body["txhex"].as_str().unwrap().into());
            ResponseTemplate::new(200).set_body_json(json!(ledger.accepted_hash))
        }
        (EndpointApi::Whatsonchain, ["tx", txid, "hex"]) => match ledger.transactions.get(*txid) {
            Some((hex, _)) => ResponseTemplate::new(200).set_body_string(hex.clone()),
            None => ResponseTemplate::new(404),
        },
        (EndpointApi::Chronik, ["raw-tx", txid]) => match ledger.transactions.get(*txid) {
            Some((raw, _)) => ResponseTemplate::new(200).set_body_bytes(
                crate::api::chronik::raw_tx_answer(hex::decode(raw).unwrap()),
            ),
            None => ResponseTemplate::new(404),
        },
        (EndpointApi::Whatsonchain, ["tx", "hash", txid]) => {
            if ledger.gone.contains(*txid) || !ledger.transactions.contains_key(*txid) {
                return ResponseTemplate::new(404);
            }
            ResponseTemplate::new(200).set_body_json(json!({"txid": txid}))
        }
        (EndpointApi::Chronik, ["tx", txid]) => {
            ResponseTemplate::new(200).set_body_bytes(crate::api::chronik::pending_tx_answer(txid))
        }
        (EndpointApi::Esplora, ["tx", txid, "hex"]) => match ledger.transactions.get(*txid) {
            Some((hex, _)) => ResponseTemplate::new(200).set_body_string(hex.clone()),
            None => ResponseTemplate::new(404).set_body_string("Transaction not found"),
        },
        (EndpointApi::Blockcypher, ["txs", txid]) if *txid != "push" => {
            let (hex, confirmations) = &ledger.transactions[*txid];
            let height = if *confirmations > 0 { 1 } else { -1 };
            ResponseTemplate::new(200).set_body_json(json!({
                "hash": txid, "hex": hex, "confirmations": confirmations, "block_height": height,
            }))
        }
        (EndpointApi::Insight, ["rawtx", txid]) => {
            let (hex, _) = &ledger.transactions[*txid];
            ResponseTemplate::new(200).set_body_json(json!({"rawtx": hex}))
        }
        (EndpointApi::Insight, ["tx", "send"]) => {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            ledger
                .submitted
                .push(body["rawtx"].as_str().unwrap().into());
            ResponseTemplate::new(200).set_body_json(json!({"txid": ledger.accepted_hash}))
        }
        (EndpointApi::Insight, ["tx", txid]) => {
            ResponseTemplate::new(200).set_body_json(json!({"txid": txid, "blockheight": 0}))
        }
        (EndpointApi::KaspaRest, ["transactions"]) => {
            ledger
                .submitted
                .push(String::from_utf8(request.body.clone()).unwrap());
            ResponseTemplate::new(200).set_body_json(json!({"transactionId": ledger.accepted_hash}))
        }
        // kaspa-rest lists the transactions of blocks alone.
        (EndpointApi::KaspaRest, ["transactions", txid]) => match ledger.transactions.get(*txid) {
            Some((served, _)) => ResponseTemplate::new(200)
                .set_body_json(serde_json::from_str::<Value>(served).unwrap()),
            None => {
                ResponseTemplate::new(404).set_body_json(json!({"detail": "Transaction not found"}))
            }
        },
        _ => ResponseTemplate::new(200).set_body_json(indexer_answer(chain, ledger, request)),
    }
}

/// The Ordinals indexer's answer to `parts` (after `/v1/indexer`) of
/// `request`, from the ledger: the outputs of an address that carry
/// nothing, those holding inscriptions, a page at a time, where an
/// inscription sits and the runes of an output.
fn ordinals_answer(
    chain: Chain,
    ledger: &Ledger,
    parts: &[&str],
    request: &Request,
) -> Option<Value> {
    let held_by = |outpoint: &(String, u32)| {
        ledger.outputs.iter().find_map(|(address, outputs)| {
            outputs
                .iter()
                .find(|(txid, vout, _)| (txid, vout) == (&outpoint.0, &outpoint.1))
                .map(|(_, _, value)| (address.clone(), *value))
        })
    };
    let inscriptions_of = |outpoint: &(String, u32)| -> Vec<Value> {
        ledger
            .inscriptions
            .iter()
            .filter(|(_, _, at)| at == outpoint)
            .map(|(id, number, _)| json!({"inscriptionId": id, "inscriptionNumber": number, "offset": 0}))
            .collect()
    };
    let output = |outpoint: &(String, u32), address: &str, value: u64| {
        let script = hex::encode(crate::send::account_utxo::source_script(chain, address).unwrap());
        json!({
            "txid": outpoint.0, "vout": outpoint.1, "satoshi": value, "scriptPk": script,
            "address": address,
            "height": if ledger.unindexed.as_ref() == Some(outpoint) { 2 } else { 1 },
            "confirmations": 6, "isSpent": false, "inscriptions": inscriptions_of(outpoint),
        })
    };
    let answer = |data: Value| json!({"code": 0, "msg": "ok", "data": data});
    if let Some(height) =
        crate::api::unisat_open_api::indexed_height_answer(parts, u64::from(!ledger.lagging))
    {
        return Some(height);
    }
    Some(match parts {
        ["address", address, "available-utxo-data"] => {
            let mut plain = ledger.held(chain, address);
            plain.retain(|(txid, vout, _)| {
                let outpoint = (txid.clone(), *vout);
                !ledger.inscribed.contains(&outpoint)
                    && !ledger.runes.contains_key(&outpoint)
                    && inscriptions_of(&outpoint).is_empty()
            });
            let total = plain.len();
            if let Some(listed) = ledger.listed {
                let (_, cursor) = request.url.query_pairs().find(|(key, _)| key == "cursor")?;
                plain.truncate(listed);
                plain.drain(..plain.len().min(cursor.parse().ok()?));
            }
            let mut body = crate::api::unisat_open_api::available_answer(chain, address, &plain);
            body["data"]["total"] = json!(total);
            body
        }
        ["address", address, "inscription-utxo-data"] => {
            let utxo: Vec<Value> = ledger
                .held(chain, address)
                .into_iter()
                .map(|(txid, vout, value)| ((txid, vout), value))
                .filter(|(outpoint, _)| !inscriptions_of(outpoint).is_empty())
                .map(|(outpoint, value)| output(&outpoint, address, value))
                .collect();
            let asked = |name: &str| -> Option<usize> {
                let (_, value) = request.url.query_pairs().find(|(key, _)| key == name)?;
                value.parse().ok()
            };
            let (cursor, size) = (asked("cursor")?, asked("size")?);
            let page: Vec<&Value> = utxo.iter().skip(cursor).take(size).collect();
            answer(json!({"cursor": cursor, "total": utxo.len(), "utxo": page}))
        }
        ["inscription", "info", id] => {
            let (id, number, at) = ledger.inscriptions.iter().find(|(held, ..)| held == id)?;
            answer(match held_by(at) {
                Some((address, value)) => json!({
                    "inscriptionId": id, "inscriptionNumber": number,
                    "utxo": output(at, &address, value),
                }),
                None => Value::Null,
            })
        }
        ["utxo", txid, vout] => {
            let outpoint = (txid.to_string(), vout.parse().unwrap());
            let unconfirmed = ledger
                .transactions
                .get(*txid)
                .is_some_and(|(_, confirmations)| *confirmations == 0);
            let listed = inscriptions_of(&outpoint);
            let count = listed.len() + usize::from(ledger.inscribed.contains(&outpoint));
            // One no address holds is spent.
            let held = held_by(&outpoint);
            let (value, script) = held
                .as_ref()
                .map_or((1, String::new()), |(address, value)| {
                    let script = crate::send::account_utxo::source_script(chain, address);
                    (*value, script.map(hex::encode).unwrap_or_default())
                });
            answer(json!({
                "txid": txid, "vout": outpoint.1, "satoshi": value, "scriptPk": script,
                // UniSat's height of an unconfirmed output.
                "height": if unconfirmed {
                    4_194_303
                } else if ledger.unindexed.as_ref() == Some(&outpoint) {
                    2
                } else {
                    1
                },
                "isSpent": held.is_none(), "inscriptionsCount": count, "inscriptions": listed,
            }))
        }
        ["runes", "utxo", txid, vout, "balance"] => answer(json!(
            ledger
                .runes
                .get(&(txid.to_string(), vout.parse().unwrap()))
                .map(|held| runes_of(held))
                .unwrap_or_default()
        )),
        ["address", address, "runes", "balance-list"] => {
            let mut sums: std::collections::BTreeMap<String, u128> = Default::default();
            for (txid, vout, _) in ledger.held(chain, address) {
                for (id, amount) in ledger.runes.get(&(txid, vout)).into_iter().flatten() {
                    *sums.entry(id.clone()).or_default() += amount;
                }
            }
            let detail = runes_of(&sums.into_iter().collect::<Vec<_>>());
            answer(json!({"start": 0, "total": detail.len(), "detail": detail}))
        }
        ["address", address, "runes", rune, "utxo"] => {
            let utxo: Vec<Value> = ledger
                .held(chain, address)
                .into_iter()
                .filter_map(|(txid, vout, value)| {
                    let held = ledger.runes.get(&(txid.clone(), vout))?;
                    held.iter().any(|(id, _)| id == rune).then(|| {
                        let mut listed = output(&(txid, vout), address, value);
                        listed["runes"] = json!(runes_of(held));
                        listed
                    })
                })
                .collect();
            answer(json!({"start": 0, "total": utxo.len(), "utxo": utxo}))
        }
        ["runes", rune, "info"] => answer(json!(runes_of(&[(rune.to_string(), 0)]).remove(0))),
        ["address", address, "brc20", "summary"] => {
            let detail: Vec<Value> = ledger
                .brc20
                .iter()
                .filter(|(holder, ..)| holder == address)
                .map(|(_, ticker, overall)| {
                    // UniSat states an amount in whole tokens.
                    let held = crate::amount::decimal::from_units(*overall, 18);
                    json!({
                        "ticker": ticker, "overallBalance": held,
                        "transferableBalance": "0", "availableBalance": held,
                        "decimal": 18,
                    })
                })
                .collect();
            answer(json!({"start": 0, "total": detail.len(), "detail": detail}))
        }
        ["brc20", ticker, "info"] => answer(json!({"ticker": ticker, "decimal": 18})),
        _ => return None,
    })
}

/// Runes as the Ordinals indexer lists them.
fn runes_of(held: &[(String, u128)]) -> Vec<Value> {
    held.iter()
        .map(|(id, amount)| {
            json!({"rune": format!("RUNE{id}"), "runeid": id, "spacedRune": format!("RUNE•{id}"),
                "amount": amount.to_string(), "symbol": "R", "divisibility": 2})
        })
        .collect()
}

/// The JSON answer `chain`'s default indexer gives to `request`.
fn indexer_answer(chain: Chain, ledger: &mut Ledger, request: &Request) -> Value {
    let path = request.url.path().to_string();
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    let query = request.url.query().unwrap_or_default();
    match (chain.default_api().unwrap(), parts.as_slice()) {
        (EndpointApi::Blockbook, ["api", "v2", "block-index", "0"]) => {
            json!({"blockHash": match chain.mainnet_counterpart() {
                Chain::Zcash => chain.zcash_genesis().unwrap().to_string(),
                _ => ledger
                    .claimed_identity
                    .clone()
                    .unwrap_or_else(|| chain.identity_block().unwrap().1),
            }})
        }
        (EndpointApi::Blockbook, ["api", "v2"]) => {
            let height = ledger.height;
            let branch = |height| {
                let branch = chain.zcash_consensus_branch(height).unwrap();
                format!("{:08x}", ledger.claimed_branch.unwrap_or(branch))
            };
            let mut status = json!({
                "blockbook": {"coin": chain.chain_display_name(),
                    "decimals": chain.native_decimals(), "bestHeight": height},
                "backend": {"blocks": height, "chain": "livenet"},
            });
            if chain.mainnet_counterpart() == Chain::Zcash {
                status["backend"]["consensus"] =
                    json!({"chaintip": branch(height), "nextblock": branch(height + 1)});
            }
            status
        }
        (EndpointApi::Blockbook, ["api", "v2", "utxo", address]) => json!(
            ledger
                .held(chain, address)
                .iter()
                .map(|(txid, vout, value)| {
                    let confirmations = ledger.transactions.get(txid).map_or(6, |(_, c)| *c);
                    json!({
                        "txid": txid, "vout": vout, "value": value.to_string(),
                        "confirmations": confirmations,
                        "height": u64::from(ledger.height) + 1 - confirmations,
                    })
                })
                .collect::<Vec<_>>()
        ),
        // A review reads its destination's balance and history, which is none.
        (EndpointApi::Blockbook, ["api", "v2", "address", address]) => {
            let held: u64 = ledger.held(chain, address).iter().map(|o| o.2).sum();
            json!({"page": 1, "totalPages": 1, "transactions": [], "balance": held.to_string()})
        }
        (EndpointApi::Blockbook, ["api", "v2", "sendtx", ..]) => {
            ledger
                .submitted
                .push(String::from_utf8(request.body.clone()).unwrap());
            json!({"result": ledger.accepted_hash})
        }
        (EndpointApi::Esplora, ["fee-estimates"]) => {
            json!({"1": 3.0, "6": 2.0, "144": 1.0})
        }
        (EndpointApi::Esplora, ["address", _, "txs"]) => json!([]),
        (EndpointApi::Esplora, ["address", address]) => {
            let held: u64 = ledger.held(chain, address).iter().map(|o| o.2).sum();
            json!({
                "chain_stats": {"funded_txo_sum": held, "spent_txo_sum": 0, "tx_count": 0},
                "mempool_stats": {"funded_txo_sum": 0, "spent_txo_sum": 0, "tx_count": 0},
            })
        }
        (EndpointApi::Esplora, ["address", address, "utxo"]) => json!(
            ledger
                .held(chain, address)
                .iter()
                .map(|(txid, vout, value)| {
                    let confirmed = ledger.transactions.get(txid).is_none_or(|(_, c)| *c > 0);
                    json!({
                        "txid": txid, "vout": vout, "value": value,
                        "status": if confirmed {
                            json!({"confirmed": true, "block_height": 1})
                        } else {
                            json!({"confirmed": false})
                        },
                    })
                })
                .collect::<Vec<_>>()
        ),
        (EndpointApi::Esplora, ["tx", txid, "status"]) => {
            if ledger.transactions.get(*txid).is_none_or(|(_, c)| *c > 0) {
                json!({"confirmed": true, "block_height": 1})
            } else {
                json!({"confirmed": false})
            }
        }
        (EndpointApi::Esplora, ["tx", txid, "outspends"]) => {
            let outputs = match ledger.transactions.get(*txid) {
                Some((raw, _)) => {
                    bitcoin::consensus::encode::deserialize_hex::<bitcoin::Transaction>(raw)
                        .unwrap()
                        .output
                        .len()
                }
                None => 1,
            };
            json!(
                (0..outputs)
                    .map(|vout| {
                        ledger
                            .spenders
                            .iter()
                            .find(|(_, spent, ..)| {
                                (spent.0.as_str(), spent.1 as usize) == (*txid, vout)
                            })
                            .map_or(json!({"spent": false}), |(spender, .., confirmed)| {
                                json!({"spent": true, "txid": spender, "vin": 0,
                                    "status": {"confirmed": confirmed}})
                            })
                    })
                    .collect::<Vec<_>>()
            )
        }
        (EndpointApi::Esplora, ["tx", txid]) => {
            let (spender, _, fee, weight, confirmed) = ledger
                .spenders
                .iter()
                .find(|(spender, ..)| spender == txid)
                .unwrap_or_else(|| panic!("no spender {txid}"));
            json!({"txid": spender, "fee": fee, "weight": weight, "vout": [{"value": 1}],
                "status": {"confirmed": confirmed}})
        }
        (EndpointApi::Whatsonchain, ["address", address, "unspent"]) => json!(
            ledger
                .held(chain, address)
                .iter()
                .map(|(txid, vout, value)| json!({
                    "tx_hash": txid, "tx_pos": vout, "value": value, "height": 1,
                }))
                .collect::<Vec<_>>()
        ),
        (EndpointApi::Whatsonchain, ["address", address, "unspent", "all"]) => json!({
            "result": ledger
                .held(chain, address)
                .iter()
                .map(|(txid, vout, value)| json!({
                    "tx_hash": txid, "tx_pos": vout, "value": value, "height": 1,
                    "isSpentInMempoolTx": false,
                }))
                .collect::<Vec<_>>(),
            "nextPageToken": null,
        }),
        (EndpointApi::Blockcypher, ["addrs", address]) if query.contains("unspentOnly") => {
            json!({"txrefs": ledger.held(chain, address).iter().map(|(txid, vout, value)| json!({
                "tx_hash": txid, "tx_output_n": vout, "value": value,
                "block_height": 1, "confirmations": 6,
            })).collect::<Vec<_>>()})
        }
        (EndpointApi::Insight, ["addr", address, "utxo"]) => json!(
            ledger
                .held(chain, address)
                .iter()
                .map(|(txid, vout, value)| json!({
                    "txid": txid, "vout": vout, "satoshis": value, "confirmations": 6,
                }))
                .collect::<Vec<_>>()
        ),
        (EndpointApi::KaspaRest, ["addresses", address, "utxos"]) => {
            // As api.kaspa.org answers (2026-11-26): no script version, it
            // being protobuf's default 0.
            let script = crate::send::account_utxo::source_script(chain, address).unwrap();
            json!(
                ledger
                    .held(chain, address)
                    .iter()
                    .map(|(txid, vout, value)| json!({
                        "address": address,
                        "outpoint": {"transactionId": txid, "index": vout},
                        "utxoEntry": {"amount": value.to_string(),
                            "scriptPublicKey": {"scriptPublicKey": hex::encode(&script)},
                            "blockDaaScore": "1", "isCoinbase": false},
                    }))
                    .collect::<Vec<_>>()
            )
        }
        (api, _) => panic!("unexpected {} read {path}?{query}", api.as_str()),
    }
}

/// An account wallet on `chain` with its phrase, its own address the
/// account's first, and receive 7 and change 3 handed out; and its indexer.
struct Account {
    chain: Chain,
    service: Arc<WalletService>,
    server: MockServer,
    ledger: Arc<Mutex<Ledger>>,
    context: UtxoDerivation,
    root: String,
    /// (address, path) of receive 7 and change 3.
    receive: (String, Option<String>),
    change: (String, Option<String>),
    _database: crate::test_support::TempPath,
}

impl Account {
    async fn new(chain: Chain) -> Self {
        let path = crate::derivation::path::default_path_from_catalog(chain).unwrap();
        Self::on_path(chain, path).await
    }

    /// The account at `path`, whose purpose decides the script its
    /// addresses pay.
    async fn on_path(chain: Chain, path: String) -> Self {
        let ledger = Arc::new(Mutex::new(Ledger {
            height: 3_620_000,
            accepted_hash: "00".repeat(32),
            ..Default::default()
        }));
        let reads = ledger.clone();
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(move |request: &Request| {
                indexer_response(chain, &mut reads.lock().unwrap(), request)
            })
            .mount(&server)
            .await;
        let service = WalletService::serving(vec![ChainEndpoints {
            capabilities: EndpointCapability::ALL.to_vec(),
            chain_id: chain,
            endpoints: vec![server.uri()],
        }])
        .unwrap();
        let database = crate::test_support::temp_path("account-send.sqlite");
        service.opened(database.string()).await.unwrap();
        let secrets = Arc::new(InMemorySecretStore::new());
        store_seed_phrase(&*secrets, "w", SEED, &Default::default(), None).unwrap();
        service.set_secret_store(secrets);
        let context = UtxoDerivation::new(chain, SEED, path.clone()).unwrap();
        let root = context.derive(0).unwrap().0;
        let mut wallet = WalletState::single_address(
            "w",
            "Account",
            chain,
            root.clone(),
            Some(path.clone()),
            false,
        );
        wallet.xpub =
            Some(UtxoDerivation::account_xpub(chain, SEED, &path, &Default::default()).unwrap());
        service.upsert_wallet(wallet).await.unwrap();
        let receive = context.derive(7).unwrap();
        let change = context.derive_on_branch(1, 3).unwrap();
        for ((address, path), branch, index) in [
            (&receive, crate::wallet_db::AddressBranch::Receive, 7),
            (&change, crate::wallet_db::AddressBranch::Change, 3),
        ] {
            service
                .register_owned_address(
                    "w".into(),
                    chain,
                    address.clone(),
                    path.clone(),
                    Some(branch),
                    Some(index),
                )
                .await
                .unwrap();
        }
        Self {
            chain,
            service,
            server,
            ledger,
            context,
            root,
            receive,
            change,
            _database: database,
        }
    }

    /// One output of `value` at `address`, output 1 of its transaction,
    /// which the indexer serves.
    fn fund(&self, address: &str, serial: u64, value: u64) {
        let script = crate::send::account_utxo::source_script(self.chain, address).unwrap();
        let output = if self.chain.mainnet_counterpart() == Chain::Decred {
            self.decred_transaction(serial, script, value)
        } else if self.chain.mainnet_counterpart() == Chain::Kaspa {
            self.kaspa_transaction(serial, script, value)
        } else {
            self.transaction(serial, (P2PKH.to_vec(), 1), (script, value), 6)
        };
        self.ledger
            .lock()
            .unwrap()
            .outputs
            .insert(address.into(), vec![output]);
    }

    /// An output of `value` at `address`, output `vout` of a transaction the
    /// indexer serves, which lists it nowhere yet.
    fn coin(&self, address: &str, serial: u8, vout: u32, value: u64) -> (String, u32, u64) {
        let script = crate::send::account_utxo::source_script(self.chain, address).unwrap();
        let (txid, raw) = crate::service::send_stage_support::funding(serial, vout, script, value);
        let mut ledger = self.ledger.lock().unwrap();
        ledger.transactions.insert(txid.clone(), (raw, 6));
        (txid, vout, value)
    }

    /// A Kaspa transaction whose second output pays `script` `value`, that
    /// the indexer serves as kaspa-rest does; the outpoint of that output.
    fn kaspa_transaction(&self, serial: u64, script: Vec<u8>, value: u64) -> (String, u32, u64) {
        use crate::api::kaspa_rest::{KaspaIdBody, KaspaIdOutput};
        let spent = hex::encode([serial as u8; 32]);
        let outputs = [(P2PKH.to_vec(), 1), (script, value)];
        let output = |(script, amount): &(Vec<u8>, u64)| KaspaIdOutput {
            amount: *amount,
            script_version: 0,
            script: script.clone(),
            covenant: None,
        };
        let body = KaspaIdBody {
            version: 0,
            inputs: vec![(spent.parse().unwrap(), 0)],
            outputs: outputs.iter().map(output).collect(),
            subnetwork: [0; 20],
            payload: Vec::new(),
        };
        let txid = hex::encode(body.id(|_| 0));
        let listed: Vec<Value> = outputs
            .iter()
            .enumerate()
            .map(|(index, (script, amount))| {
                json!({"index": index, "amount": amount, "script_public_key": hex::encode(script)})
            })
            .collect();
        let served = json!({
            "transaction_id": txid, "version": 0, "payload": null,
            "subnetwork_id": "00".repeat(20), "outputs": listed,
            "inputs": [{"index": 0, "previous_outpoint_hash": spent, "previous_outpoint_index": "0"}],
        });
        self.ledger
            .lock()
            .unwrap()
            .transactions
            .insert(txid.clone(), (served.to_string(), 6));
        (txid, 1, value)
    }

    /// A transaction of two outputs, `first` and `second` (script, value),
    /// with `confirmations`, that the indexer serves; the outpoint of its
    /// second output.
    fn transaction(
        &self,
        serial: u64,
        first: (Vec<u8>, u64),
        second: (Vec<u8>, u64),
        confirmations: u64,
    ) -> (String, u32, u64) {
        use bitcoin::hashes::Hash as _;
        let value = second.1;
        let tx = bitcoin::Transaction {
            // An earlier version of Peercoin's holds a timestamp.
            version: match self.chain.mainnet_counterpart() {
                Chain::Peercoin => bitcoin::transaction::Version(3),
                _ => bitcoin::transaction::Version::TWO,
            },
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn {
                previous_output: bitcoin::OutPoint {
                    txid: bitcoin::Txid::from_byte_array([serial as u8; 32]),
                    vout: 0,
                },
                ..Default::default()
            }],
            output: [first, second]
                .into_iter()
                .map(|(script, value)| bitcoin::TxOut {
                    value: bitcoin::Amount::from_sat(value),
                    script_pubkey: bitcoin::ScriptBuf::from_bytes(script),
                })
                .collect(),
        };
        let txid = tx.compute_txid().to_string();
        self.ledger.lock().unwrap().transactions.insert(
            txid.clone(),
            (
                bitcoin::consensus::encode::serialize_hex(&tx),
                confirmations,
            ),
        );
        (txid, 1, value)
    }

    /// A transaction spending `spent`, outputs of transactions the indexer
    /// serves, paying all but `fee` in one output and weighing `weight`
    /// units (a multiple of four, past its unpadded size), its first
    /// input's script padding it: served unconfirmed, and listed as
    /// spending the first of `spent`, the indexer stating that fee and
    /// weight. Its id.
    fn spender(&self, spent: &[(String, u32)], fee: u64, weight: u64) -> String {
        let mut ledger = self.ledger.lock().unwrap();
        let value: u64 = spent
            .iter()
            .map(|(txid, vout)| {
                bitcoin::consensus::encode::deserialize_hex::<bitcoin::Transaction>(
                    &ledger.transactions[txid].0,
                )
                .unwrap()
                .output[*vout as usize]
                    .value
                    .to_sat()
            })
            .sum();
        let mut tx = bitcoin::Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: spent
                .iter()
                .map(|(txid, vout)| bitcoin::TxIn {
                    previous_output: bitcoin::OutPoint {
                        txid: txid.parse().unwrap(),
                        vout: *vout,
                    },
                    ..Default::default()
                })
                .collect(),
            output: vec![bitcoin::TxOut {
                value: bitcoin::Amount::from_sat(value - fee),
                script_pubkey: bitcoin::ScriptBuf::from_bytes(P2PKH.to_vec()),
            }],
        };
        let bare = tx.total_size() as u64;
        let padding = (weight / 4 - bare) as usize;
        let padding = if padding <= 252 { padding } else { padding - 2 };
        tx.input[0].script_sig = bitcoin::ScriptBuf::from_bytes(vec![0x51; padding]);
        assert_eq!(tx.weight().to_wu(), weight);
        let txid = tx.compute_txid().to_string();
        ledger.transactions.insert(
            txid.clone(),
            (bitcoin::consensus::encode::serialize_hex(&tx), 0),
        );
        ledger
            .spenders
            .push((txid.clone(), spent[0].clone(), fee, weight, false));
        txid
    }

    /// A Decred transaction whose second output pays `script` `value`, in
    /// its full serialization, that the indexer serves; the outpoint of
    /// that output. Its id is BLAKE-256 of its prefix.
    fn decred_transaction(&self, serial: u64, script: Vec<u8>, value: u64) -> (String, u32, u64) {
        let compact = |n: usize| bitcoin::consensus::serialize(&bitcoin::VarInt(n as u64));
        let mut prefix = Vec::new();
        prefix.extend(compact(1));
        prefix.extend([serial as u8; 32]);
        prefix.extend(0u32.to_le_bytes());
        prefix.push(0);
        prefix.extend(u32::MAX.to_le_bytes());
        prefix.extend(compact(2));
        for (script, value) in [(P2PKH.to_vec(), 1u64), (script, value)] {
            prefix.extend(value.to_le_bytes());
            prefix.extend(0u16.to_le_bytes());
            prefix.extend(compact(script.len()));
            prefix.extend(script);
        }
        prefix.extend([0; 8]);
        let mut id = crate::derivation::decred::blake256(
            &[&((1u32 << 16) | 1).to_le_bytes()[..], &prefix].concat(),
        );
        id.reverse();
        let mut raw = 1u32.to_le_bytes().to_vec();
        raw.extend(prefix);
        raw.extend(compact(1));
        raw.extend([0; 16]);
        raw.extend(compact(0));
        let txid = hex::encode(id);
        self.ledger
            .lock()
            .unwrap()
            .transactions
            .insert(txid.clone(), (hex::encode(raw), 6));
        (txid, 1, value)
    }

    fn request(&self, chain: Chain, units: u64) -> SendExecutionRequest {
        SendExecutionRequest {
            token_standard: None,
            chain_id: chain,
            wallet_id: "w".into(),
            to_address: self.context.derive(9).unwrap().0,
            amount_str: crate::amount::decimal::from_units(
                u128::from(units),
                u32::from(chain.native_decimals()),
            ),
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
            expires_at: None,
            references: Vec::new(),
        }
    }
}

/// Every account network but Litecoin and Peercoin, whose transfers have
/// stages of their own; with the amounts' scale (Dogecoin's static fee and
/// Qtum's fee rate are a hundred times the others', and Kaspa's storage
/// mass refuses outputs of less than about a tenth of a kaspa beside the
/// coins they spend).
fn account_networks() -> impl Iterator<Item = (Chain, u64)> {
    Chain::all()
        .filter(|chain| {
            chain.uses_account_utxo()
                && !matches!(
                    chain.mainnet_counterpart(),
                    Chain::Litecoin | Chain::Peercoin
                )
        })
        .map(|chain| {
            let scale = match chain.mainnet_counterpart() {
                // Qtum's minimum fee rate is 400 sat/vB.
                Chain::Dogecoin | Chain::Qtum => 100,
                Chain::Kaspa => 1_000,
                _ => 1,
            };
            (chain, scale)
        })
}

/// A send spends the largest outputs it needs from any of the account's
/// addresses, each input carrying the source whose key signs it, and
/// returns its change to the wallet's own address.
#[tokio::test]
async fn an_account_transfer_spends_outputs_from_each_address_with_its_own_key() {
    for (chain, scale) in account_networks() {
        let account = Account::new(chain).await;
        account.fund(&account.root, 1, 100_000 * scale);
        account.fund(&account.receive.0, 2, 300_000 * scale);
        account.fund(&account.change.0, 3, 500_000 * scale);
        let built = account
            .service
            .build_send(account.request(chain, 600_000 * scale))
            .await
            .unwrap();
        let PreparedPayload::AccountTransfer(prepared) = account
            .service
            .load_send_artifact(built.id.clone())
            .await
            .unwrap()
            .prepared
        else {
            panic!("{chain}: not an account transfer")
        };
        let sources: Vec<_> = prepared
            .inputs
            .iter()
            .map(|input| {
                (
                    input.source.address.clone(),
                    input.source.derivation_path.clone(),
                    input.utxo.value,
                )
            })
            .collect();
        assert_eq!(
            sources,
            [
                (
                    account.change.0.clone(),
                    account.change.1.clone(),
                    500_000 * scale
                ),
                (
                    account.receive.0.clone(),
                    account.receive.1.clone(),
                    300_000 * scale
                ),
            ],
            "{chain}"
        );
        assert!(prepared.fee > 0, "{chain}");
        assert_eq!(
            prepared.outputs,
            [
                (
                    crate::send::account_utxo::recipient_script(
                        chain,
                        &account.context.derive(9).unwrap().0
                    )
                    .unwrap(),
                    600_000 * scale
                ),
                (
                    crate::send::account_utxo::source_script(chain, &account.root).unwrap(),
                    200_000 * scale - prepared.fee
                ),
            ],
            "{chain}"
        );
        let signed = account
            .service
            .sign_send(built.id, built.review_digest, None, None)
            .await
            .unwrap();
        assert_eq!(signed.stage, SendStage::Signed, "{chain}");
        assert!(signed.signed_payload.is_some(), "{chain}");
    }
}

/// An output spent since the review is not signed for.
#[tokio::test]
async fn an_output_spent_after_review_is_refused_at_signing() {
    for (chain, scale) in account_networks() {
        let account = Account::new(chain).await;
        account.fund(&account.root, 1, 100_000 * scale);
        account.fund(&account.change.0, 3, 500_000 * scale);
        let built = account
            .service
            .build_send(account.request(chain, 100_000 * scale))
            .await
            .unwrap();
        account
            .ledger
            .lock()
            .unwrap()
            .outputs
            .remove(&account.change.0);
        let refused = account
            .service
            .sign_send(built.id.clone(), built.review_digest, None, None)
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("Input changed or was spent"),
            "{chain}: {refused}"
        );
        assert_eq!(
            account.service.inspect_send(built.id).await.unwrap().stage,
            SendStage::Prepared,
            "{chain}"
        );
    }
}

/// An output the indexer lists for less than its transaction pays is
/// refused, and nothing is stored to sign: the difference would go unseen to
/// the fee where a signature commits no amount, or only its own input's
/// (two signings, each with another input understated, join into one valid
/// transaction). Zcash's signatures commit every amount.
#[tokio::test]
async fn an_understated_input_is_refused_unless_signatures_commit_every_amount() {
    for (chain, scale) in account_networks() {
        let account = Account::new(chain).await;
        account.fund(&account.root, 1, 1_000_000 * scale);
        account
            .ledger
            .lock()
            .unwrap()
            .outputs
            .get_mut(&account.root)
            .unwrap()[0]
            .2 /= 10;
        let built = account
            .service
            .build_send(account.request(chain, 50_000 * scale))
            .await;
        if chain.mainnet_counterpart() == Chain::Zcash {
            assert!(built.is_ok(), "{chain}: {built:?}");
            continue;
        }
        let refused = built.unwrap_err().to_string();
        let script = crate::send::account_utxo::source_script(chain, &account.root).unwrap();
        let reason = if chain.reads_outputs_from_transactions(&script) {
            "does not pay"
        } else {
            "states another amount or address for coin"
        };
        assert!(refused.contains(reason), "{chain}: {refused}");
        assert!(
            account.service.list_sends().await.unwrap().is_empty(),
            "{chain}"
        );
    }
}

/// kaspa-rest leaves out a transaction's lock time and its inputs'
/// sequences, so a coin whose transaction has unusual ones cannot be shown
/// to be of the amount listed. It is spent alone, its one signature
/// committing the whole of what is spent, and beside no other coin: a spend
/// takes the others in its place, and one that only the two together would
/// pay is refused with what one transaction can send.
#[tokio::test]
async fn a_kaspa_coin_no_transaction_proves_is_spent_alone() {
    let chain = Chain::Kaspa;
    let account = Account::new(chain).await;
    account.fund(&account.root, 1, 500_000_000);
    account.fund(&account.receive.0, 2, 300_000_000);
    let script = crate::send::account_utxo::source_script(chain, &account.root).unwrap();
    let another = account.kaspa_transaction(3, script, 400_000_000);
    {
        let mut ledger = account.ledger.lock().unwrap();
        ledger.outputs.get_mut(&account.root).unwrap().push(another);
        let (txid, ..) = ledger.held(chain, &account.root)[0].clone();
        // A payload the id does not commit to stands for a lock time the
        // server does not state.
        let mut served: Value = serde_json::from_str(&ledger.transactions[&txid].0).unwrap();
        served["payload"] = json!("00");
        ledger.transactions.insert(txid, (served.to_string(), 6));
    }
    let refused = account
        .service
        .build_send(account.request(chain, 900_000_000))
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("only sent by itself"), "{refused}");
    assert!(refused.contains("6.99"), "{refused}");
    assert!(account.service.list_sends().await.unwrap().is_empty());
    for (amount, spent) in [
        (450_000_000, vec![500_000_000]),
        (600_000_000, vec![400_000_000, 300_000_000]),
    ] {
        let quoted = account
            .service
            .preview_account_send(
                chain,
                "w",
                &crate::amount::decimal::from_units(u128::from(amount), 8),
                "",
                None,
            )
            .await
            .unwrap();
        let built = account
            .service
            .build_send(account.request(chain, amount))
            .await
            .unwrap();
        let prepared = prepared_transfer(&account, &built.id).await;
        let values: Vec<u64> = prepared.inputs.iter().map(|i| i.utxo.value).collect();
        assert_eq!(values, spent, "{amount}");
        assert_eq!(
            quoted.estimated_network_fee,
            crate::amount::decimal::from_units(u128::from(prepared.fee), 8),
            "{amount}"
        );
        account.service.discard_send(built.id).await.unwrap();
    }
}

/// An amount the network would not relay is refused before it is built, on
/// every account network as on its multisig accounts. Kaspa's storage mass
/// refuses one this small beside the coin it spends as well.
#[tokio::test]
async fn an_amount_below_the_dust_threshold_is_refused() {
    for (chain, scale) in account_networks() {
        let account = Account::new(chain).await;
        account.fund(&account.root, 1, 1_000_000 * scale);
        let recipient = account.context.derive(9).unwrap().0;
        let script = crate::send::account_utxo::source_script(chain, &recipient).unwrap();
        let dust = crate::service::send_stage::utxo::change_dust(chain, &script).unwrap();
        let refused = account
            .service
            .build_send(account.request(chain, dust - 1))
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("dust threshold"),
            "{chain}: {refused}"
        );
        let at_dust = account
            .service
            .build_send(account.request(chain, dust))
            .await;
        if chain.mainnet_counterpart() == Chain::Kaspa {
            let refused = at_dust.unwrap_err().to_string();
            assert!(refused.contains("storage mass"), "{chain}: {refused}");
        } else {
            at_dust.unwrap();
        }
    }
}

/// Where outputs carry inscriptions and runes, a send spends only the
/// outputs the Ordinals indexer lists as carrying nothing else, and with no
/// Ordinals indexer it is not built at all.
#[tokio::test]
async fn an_output_carrying_an_inscription_or_a_rune_is_never_spent() {
    for chain in Chain::all().filter(|chain| chain.carries_ordinals()) {
        let account = Account::new(chain).await;
        account.fund(&account.root, 1, 100_000);
        account.fund(&account.receive.0, 2, 900_000);
        {
            let mut ledger = account.ledger.lock().unwrap();
            let (txid, vout, _) = ledger.held(chain, &account.receive.0)[0].clone();
            ledger.inscribed.insert((txid, vout));
        }
        let refused = account
            .service
            .build_send(account.request(chain, 200_000))
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("Insufficient funds"),
            "{chain}: {refused}"
        );
        let built = account
            .service
            .build_send(account.request(chain, 50_000))
            .await
            .unwrap();
        let PreparedPayload::AccountTransfer(prepared) = account
            .service
            .load_send_artifact(built.id)
            .await
            .unwrap()
            .prepared
        else {
            panic!("{chain}: not an account transfer")
        };
        let spent: Vec<_> = prepared
            .inputs
            .iter()
            .map(|input| input.source.address.as_str())
            .collect();
        assert_eq!(spent, [account.root.as_str()], "{chain}");

        let mut capabilities = EndpointCapability::ALL.to_vec();
        capabilities.retain(|capability| *capability != EndpointCapability::Ordinals);
        account
            .service
            .serve(vec![ChainEndpoints {
                capabilities,
                chain_id: chain,
                endpoints: vec![account.server.uri()],
            }])
            .await
            .unwrap();
        let refused = account
            .service
            .build_send(account.request(chain, 50_000))
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("No Ordinals indexer"),
            "{chain}: {refused}"
        );
    }
}

/// Coins past what the Ordinals indexer pages of an address are named in a
/// quote that does without them, and read alone, in the quote and the build
/// both, for an amount that takes them.
#[tokio::test]
async fn coins_the_ordinals_indexer_does_not_list_are_read_alone_once_needed() {
    use crate::send::preview_types::SendFeeTerms;
    let chain = Chain::Bitcoin;
    let account = Account::new(chain).await;
    let outputs = [(1, 300_000), (2, 200_000)]
        .map(|(n, value)| account.coin(&account.root, n, 0, value))
        .to_vec();
    {
        let mut ledger = account.ledger.lock().unwrap();
        ledger.outputs.insert(account.root.clone(), outputs);
        ledger.listed = Some(1);
    }
    let quote = async |amount: &str| {
        account
            .service
            .preview_account_send(chain, "w", amount, "", None)
            .await
            .unwrap()
    };
    let unlisted = |terms: SendFeeTerms| match terms {
        SendFeeTerms::Utxo {
            unlisted_balance, ..
        } => unlisted_balance,
        terms => panic!("{terms:?}"),
    };
    let short = quote("0.001").await;
    assert_eq!(short.spendable_balance, "0.003");
    assert_eq!(unlisted(short.terms).as_deref(), Some("0.002"));
    let enough = quote("0.004").await;
    assert_eq!(enough.spendable_balance, "0.005");
    assert_eq!(unlisted(enough.terms), None);
    for (amount, spent) in [(100_000, vec![300_000]), (400_000, vec![300_000, 200_000])] {
        let built = account
            .service
            .build_send(account.request(chain, amount))
            .await
            .unwrap();
        let prepared = prepared_transfer(&account, &built.id).await;
        let values: Vec<u64> = prepared.inputs.iter().map(|i| i.utxo.value).collect();
        assert_eq!(values, spent);
    }

    account.ledger.lock().unwrap().listed = None;
    let whole = quote("0.001").await;
    assert_eq!(whole.spendable_balance, "0.005");
    assert_eq!(unlisted(whole.terms), None);
}

/// Of the coins the Ordinals indexer does not list, one that carries an
/// inscription, one in a block it has not indexed and one the user froze are
/// passed over for the next, and a refusal says what is still unread.
#[tokio::test]
async fn a_coin_the_ordinals_indexer_does_not_list_is_spent_only_if_plain() {
    let chain = Chain::Bitcoin;
    for passed_over in ["inscribed", "unindexed", "frozen"] {
        let account = Account::new(chain).await;
        let outputs = [(1, 300_000), (2, 200_000), (3, 100_000)]
            .map(|(n, value)| account.coin(&account.root, n, 0, value))
            .to_vec();
        let second = (outputs[1].0.clone(), outputs[1].1);
        {
            let mut ledger = account.ledger.lock().unwrap();
            ledger.outputs.insert(account.root.clone(), outputs);
            ledger.listed = Some(1);
            match passed_over {
                "inscribed" => ledger.inscribed = [second.clone()].into(),
                "unindexed" => ledger.unindexed = Some(second.clone()),
                _ => {}
            }
        }
        if passed_over == "frozen" {
            account
                .service
                .set_coin_frozen("w".into(), second.0, second.1, true)
                .await
                .unwrap();
        }
        let refused = account
            .service
            .build_send(account.request(chain, 450_000))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("the other 0.001 BTC"),
            "{passed_over}: {refused}"
        );
        let built = account
            .service
            .build_send(account.request(chain, 350_000))
            .await
            .unwrap();
        let prepared = prepared_transfer(&account, &built.id).await;
        let values: Vec<u64> = prepared.inputs.iter().map(|i| i.utxo.value).collect();
        assert_eq!(values, [300_000, 100_000], "{passed_over}");
    }
}

/// One build reads at most 50 coins alone: an amount that takes more is
/// refused, naming them all, with none read.
#[tokio::test]
async fn a_build_reads_only_so_many_coins_alone() {
    let chain = Chain::Bitcoin;
    let account = Account::new(chain).await;
    let outputs = (1..=61u8)
        .map(|n| account.coin(&account.root, n, 0, 10_000))
        .collect();
    {
        let mut ledger = account.ledger.lock().unwrap();
        ledger.outputs.insert(account.root.clone(), outputs);
        ledger.listed = Some(1);
    }
    let refused = account
        .service
        .build_send(account.request(chain, 550_000))
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("the other 0.006 BTC"), "{refused}");
    account
        .service
        .build_send(account.request(chain, 100_000))
        .await
        .unwrap();
}

/// A coin mined above what the Ordinals indexer has indexed is listed as
/// plain whatever it carries, and is not spent until the indexer has its
/// block.
#[tokio::test]
async fn a_coin_the_ordinals_indexer_has_not_caught_up_with_is_not_spent() {
    for chain in [Chain::Bitcoin, Chain::FractalBitcoin] {
        let account = Account::new(chain).await;
        account.fund(&account.root, 1, 100_000);
        account.ledger.lock().unwrap().lagging = true;
        let quote = account
            .service
            .preview_account_send(chain, "w", "0", "", None)
            .await
            .unwrap();
        assert_eq!(quote.spendable_balance, "0", "{chain}");
        let refused = account
            .service
            .build_send(account.request(chain, 50_000))
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("Insufficient funds"),
            "{chain}: {refused}"
        );
        account.ledger.lock().unwrap().lagging = false;
        account
            .service
            .build_send(account.request(chain, 50_000))
            .await
            .unwrap();
    }
}

/// On Dogecoin and Litecoin, whose inscriptions no indexer lists, an output
/// as small as an inscription's postage is in no send and in no quote; one
/// unit more is an ordinary coin. The most the quote offers is what the
/// build spends.
#[tokio::test]
async fn an_output_as_small_as_an_inscriptions_postage_is_not_spent() {
    for (chain, postage, plain) in [
        (Chain::Dogecoin, 100_000u64, 1_000_000_000u64),
        (Chain::DogecoinTestnet, 999_999, 1_000_000_000),
        (Chain::Litecoin, 10_000, 5_000_000),
        (Chain::LitecoinTestnet, 20_000, 5_000_000),
    ] {
        let account = Account::new(chain).await;
        account.fund(&account.root, 1, plain);
        account.fund(&account.receive.0, 2, postage);
        let limit = chain.inscription_postage_limit().unwrap();
        account.fund(&account.change.0, 3, limit + 1);
        let values: Vec<u64> = account
            .service
            .account_inputs(chain, "w")
            .await
            .unwrap()
            .iter()
            .map(|input| input.utxo.value)
            .collect();
        assert_eq!(values.len(), 2, "{chain}: {values:?}");
        assert!(
            values.contains(&plain) && values.contains(&(limit + 1)),
            "{chain}: {values:?}"
        );
        if chain.mainnet_counterpart() == Chain::Litecoin {
            continue;
        }
        let quote = account
            .service
            .preview_account_send(chain, "w", "0", "", None)
            .await
            .unwrap();
        let most =
            crate::amount::decimal::to_units(&quote.max_sendable, chain.native_decimals().into())
                .unwrap() as u64;
        let build = |amount| account.service.build_send(account.request(chain, amount));
        let built = build(most).await.unwrap();
        let prepared = prepared_transfer(&account, &built.id).await;
        assert!(
            prepared.inputs.iter().all(|input| input.utxo.value > limit),
            "{chain}"
        );
        assert!(build(most + 1).await.is_err(), "{chain}");
    }
}

/// A Bitcoin Cash output whose script is the address's behind a CashToken
/// prefix is not selected, though the indexer lists it at the address as
/// plain coin: its script is read from its transaction.
#[tokio::test]
async fn an_output_carrying_a_cash_token_is_not_spent() {
    let chain = Chain::BitcoinCash;
    let account = Account::new(chain).await;
    account.fund(&account.root, 1, 100_000);
    let script = crate::send::account_utxo::source_script(chain, &account.receive.0).unwrap();
    // PREFIX_TOKEN, the category, HAS_AMOUNT alone and an amount of 1.
    let prefixed = [&[0xef][..], &[0x11; 32], &[0x10, 0x01], &script].concat();
    let token = account.transaction(2, (P2PKH.to_vec(), 1), (prefixed, 900_000), 6);
    account
        .ledger
        .lock()
        .unwrap()
        .outputs
        .insert(account.receive.0.clone(), vec![token]);
    let quote = account
        .service
        .preview_account_send(chain, "w", "0", "", None)
        .await
        .unwrap();
    assert_eq!(quote.spendable_balance, "0.001");
    let refused = account
        .service
        .build_send(account.request(chain, 200_000))
        .await
        .unwrap_err();
    assert!(
        refused.to_string().contains("Insufficient funds"),
        "{refused}"
    );
    let built = account
        .service
        .build_send(account.request(chain, 50_000))
        .await
        .unwrap();
    let prepared = prepared_transfer(&account, &built.id).await;
    assert_eq!(prepared.inputs.len(), 1);
    assert_eq!(prepared.inputs[0].source.address, account.root);
}

/// Bitcoin SV and eCash sign alike, and as Bitcoin Cash's nodes take too, so
/// a spend there of nothing but coins from before they split is valid on
/// each: its review names the others. A list that puts a coin later than its
/// transaction's own block does not hide them. Bitcoin Cash's own signatures
/// are valid nowhere else, and its review names none.
#[tokio::test]
async fn a_spend_of_coins_older_than_a_split_names_the_networks_it_is_valid_on() {
    for (chain, tip, others) in [
        (Chain::BitcoinCash, 556_771, Vec::new()),
        (Chain::BitcoinCash, 3_620_000, Vec::new()),
        (
            Chain::BitcoinSV,
            556_771,
            vec![Chain::BitcoinCash, Chain::Ecash],
        ),
        (
            Chain::Ecash,
            556_771,
            vec![Chain::BitcoinCash, Chain::BitcoinSV],
        ),
    ] {
        let account = Account::new(chain).await;
        // Blockbook lists a coin five blocks under the tip, the lower one's
        // in the last block all three share, and its transaction in block 1;
        // the other indexers here list it in block 1.
        account.ledger.lock().unwrap().height = tip;
        account.fund(&account.root, 1, 100_000);
        let built = account
            .service
            .build_send(account.request(chain, 50_000))
            .await
            .unwrap();
        let named: Vec<_> = built
            .review
            .warnings
            .into_iter()
            .filter_map(|warning| match warning {
                crate::send::stages::ReviewWarning::Replayable { networks } => Some(networks),
                _ => None,
            })
            .flatten()
            .collect();
        assert_eq!(named, others, "{chain} {tip}");
    }
}

/// A Chronik that does not index tokens lists an output carrying an eToken
/// as plain, and lets the send that burns it through: an output a second
/// server lists with a token is not spent.
#[tokio::test]
async fn one_server_of_two_cannot_have_an_etoken_spent() {
    let chain = Chain::Ecash;
    let account = Account::new(chain).await;
    account.fund(&account.root, 1, 1_000_000);
    account
        .service
        .build_send(account.request(chain, 100_000))
        .await
        .unwrap();
    let script = crate::send::account_utxo::source_script(chain, &account.root).unwrap();
    let (txid, vout, value) = account.ledger.lock().unwrap().held(chain, &account.root)[0].clone();
    let honest = Mutex::new(Ledger::default());
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(move |request: &Request| {
            let answer = if request.url.path().ends_with("/utxos") {
                let carrying = [(txid.clone(), vout, value as i64, 1, true)];
                ResponseTemplate::new(200).set_body_bytes(
                    crate::api::chronik::script_utxos_carrying(script.clone(), &carrying),
                )
            } else {
                indexer_response(chain, &mut honest.lock().unwrap(), request)
            };
            // Last to answer, so the list spent from is the other server's.
            answer.set_delay(std::time::Duration::from_millis(100))
        })
        .mount(&server)
        .await;
    let service = WalletService::serving(vec![ChainEndpoints {
        capabilities: EndpointCapability::ALL.to_vec(),
        chain_id: chain,
        endpoints: vec![account.server.uri(), server.uri()],
    }])
    .unwrap();
    service.set_secret_store(account.service.secrets().unwrap());
    service.opened(account._database.string()).await.unwrap();
    let refused = service
        .build_send(account.request(chain, 100_000))
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("Insufficient funds"), "{refused}");
}

/// A coin the user freezes is spent by no send until thawed.
#[tokio::test]
async fn a_frozen_coin_is_not_spent() {
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    account.fund(&account.root, 1, 100_000);
    account.fund(&account.receive.0, 2, 900_000);
    let (txid, vout, _) = account
        .ledger
        .lock()
        .unwrap()
        .held(chain, &account.receive.0)[0]
        .clone();
    account
        .service
        .set_coin_frozen("w".into(), txid.clone(), vout, true)
        .await
        .unwrap();
    let refused = account
        .service
        .build_send(account.request(chain, 200_000))
        .await
        .unwrap_err();
    assert!(
        refused.to_string().contains("Insufficient funds"),
        "{refused}"
    );
    account
        .service
        .set_coin_frozen("w".into(), txid, vout, false)
        .await
        .unwrap();
    account
        .service
        .build_send(account.request(chain, 200_000))
        .await
        .unwrap();
}

/// Sign `built`, sending nothing.
async fn sign_only(
    account: &Account,
    built: crate::send::stages::SendArtifact,
) -> Result<crate::send::stages::SendArtifact, SpectraBridgeError> {
    account
        .service
        .sign_send(built.id, built.review_digest, None, None)
        .await
}

/// The outpoints the stored send `id` spends.
async fn spent_by(account: &Account, id: &str) -> Vec<(Txid, u32)> {
    prepared_transfer(account, id)
        .await
        .inputs
        .iter()
        .map(|input| (input.utxo.txid, input.utxo.vout))
        .collect()
}

/// The coins a signed send spends are left out of the next one, which takes
/// others; naming one, or needing it, is refused by the signed send's id.
/// Discarded, the send is gone: broadcasting it is refused before anything
/// leaves the device, and its coins are spent again.
#[tokio::test]
async fn a_signed_send_keeps_its_coins_from_the_next_until_it_is_discarded() {
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    account.fund(&account.root, 1, 100_000);
    account.fund(&account.receive.0, 2, 900_000);
    let build = |units| account.service.build_send(account.request(chain, units));
    let signed = sign_only(&account, build(500_000).await.unwrap())
        .await
        .unwrap();
    let held = spent_by(&account, &signed.id).await;
    assert_eq!(held.len(), 1);

    let short = build(200_000).await.unwrap_err().to_string();
    assert!(
        short.contains("Insufficient funds") && short.contains(&signed.id),
        "{short}"
    );
    let other = build(50_000).await.unwrap();
    assert!(!spent_by(&account, &other.id).await.contains(&held[0]));
    sign_only(&account, other).await.unwrap();
    let mut chosen = account.request(chain, 200_000);
    chosen.coins = vec![crate::send::CoinOutpoint {
        txid: held[0].0.to_string(),
        vout: held[0].1,
    }];
    let refused = account
        .service
        .build_send(chosen.clone())
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(
        refused,
        format!(
            "The signed transaction {} already spends a chosen coin.",
            signed.id
        )
    );

    account
        .service
        .discard_send(signed.id.clone())
        .await
        .unwrap();
    let gone = account
        .service
        .broadcast_send(signed.id, vec![account.server.uri()])
        .await
        .unwrap_err();
    assert!(gone.to_string().contains("not found"), "{gone}");
    assert!(account.ledger.lock().unwrap().submitted.is_empty());
    let again = account.service.build_send(chosen).await.unwrap();
    sign_only(&account, again).await.unwrap();
}

/// A send that was submitted is discarded only once it has failed and its
/// expiry has passed: until then it may be on the network, whatever the
/// node said. What it spent is free with it.
#[tokio::test]
async fn a_submitted_send_is_discarded_only_once_it_failed_and_expired() {
    use crate::store::wallet_domain::TransactionStatus;
    let chain = Chain::Zcash;
    let account = Account::new(chain).await;
    account.fund(&account.root, 1, 1_000_000);
    let built = account
        .service
        .build_send(account.request(chain, 100_000))
        .await
        .unwrap();
    let signed = sign_only(&account, built).await.unwrap();
    // The node answers with another id: what became of it is not known.
    let sent = account
        .service
        .broadcast_send(signed.id.clone(), vec![account.server.uri()])
        .await
        .unwrap();
    assert_eq!(sent.attempts[0].outcome, SubmissionOutcome::Uncertain);
    let discard = || account.service.discard_send(signed.id.clone());
    let refused = |result: Result<(), SpectraBridgeError>| {
        let refused = result.unwrap_err().to_string();
        assert!(refused.contains("cannot be discarded"), "{refused}");
    };
    refused(discard().await);
    let settle = async |status, height| {
        let mut record = account
            .service
            .history_record(&signed.id)
            .await
            .unwrap()
            .unwrap();
        record.status = status;
        account.service.save_send_record(record).await.unwrap();
        account.ledger.lock().unwrap().height = height;
    };
    settle(TransactionStatus::Pending, 3_620_121).await;
    refused(discard().await);
    settle(TransactionStatus::Failed, 3_620_000).await;
    refused(discard().await);
    assert_eq!(holders(&account), [&*signed.id]);
    settle(TransactionStatus::Failed, 3_620_121).await;
    discard().await.unwrap();
    assert!(holders(&account).is_empty());
    assert!(
        account
            .service
            .history_record(&signed.id)
            .await
            .unwrap()
            .is_some()
    );
}

/// A signed replacement took over the coins of the send it replaces. When it
/// is discarded they go back to that send, which may still confirm, and only
/// the coin it added is free.
#[tokio::test]
async fn a_discarded_replacement_gives_the_coins_back_to_what_it_replaces() {
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    let (original, replacement, added) = a_speed_up_adding_a_coin(&account).await;
    assert_eq!(holders(&account), [&*replacement.id, &*replacement.id]);
    account
        .service
        .discard_send(replacement.id.clone())
        .await
        .unwrap();
    assert_eq!(holders(&account), [&*original.id]);
    // The original is still replaced, spending again what it holds.
    let bumped = account
        .service
        .build_bitcoin_replacement(original.id.clone(), "50".into(), false)
        .await
        .unwrap();
    let bumped = sign_only(&account, bumped).await.unwrap();
    assert!(spent_by(&account, &bumped.id).await.contains(&added));
    assert_eq!(holders(&account), [&*bumped.id, &*bumped.id]);
}

/// A payment whose broadcast left nobody knowing what became of it is not
/// signed again from other coins: both could confirm. Another payment is,
/// and so is the same one once a node has taken the first.
#[tokio::test]
async fn a_payment_is_not_signed_again_while_the_first_is_unresolved() {
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    account.fund(&account.root, 1, 100_000);
    account.fund(&account.receive.0, 2, 90_000);
    account.fund(&account.change.0, 3, 80_000);
    let build = async |units| {
        account
            .service
            .build_send(account.request(chain, units))
            .await
            .unwrap()
    };
    let first = sign_only(&account, build(50_000).await).await.unwrap();
    let endpoints = || vec![account.server.uri()];
    let sent = account
        .service
        .broadcast_send(first.id.clone(), endpoints())
        .await
        .unwrap();
    assert_eq!(sent.attempts[0].outcome, SubmissionOutcome::Uncertain);

    let refused = sign_only(&account, build(50_000).await).await.unwrap_err();
    assert_eq!(
        refused.to_string(),
        format!(
            "Submission not accepted or uncertain; inspect transaction {} before retrying.",
            first.id
        )
    );
    sign_only(&account, build(50_001).await).await.unwrap();

    account.ledger.lock().unwrap().accepted_hash = first.transaction_hash.clone().unwrap();
    account
        .service
        .broadcast_send(first.id, endpoints())
        .await
        .unwrap();
    sign_only(&account, build(50_000).await).await.unwrap();
}

/// A Bitcoin send pays each recipient in order, then its memo in an
/// `OP_RETURN` output, then its change; spends exactly the coins chosen, at
/// the rate asked; and its review states the exact fee and everything that
/// leaves the wallet. A chosen coin that is frozen or not the wallet's is
/// refused, as are these options on another network.
#[tokio::test]
async fn a_bitcoin_send_pays_each_recipient_its_memo_from_the_coins_chosen() {
    use crate::send::stages::{FeeBound, NetworkFee};
    use crate::send::{CoinOutpoint, SendPayment};
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    account.fund(&account.root, 1, 100_000);
    account.fund(&account.receive.0, 2, 900_000);
    let (txid, vout, _) = account.ledger.lock().unwrap().held(chain, &account.root)[0].clone();
    let second = account.context.derive(10).unwrap().0;
    let memo = crate::send::payment_memo::PaymentMemo {
        kind: crate::registry::PaymentMemoKind::MemoText,
        value: "rent".into(),
    };
    let request = || {
        let mut request = account.request(chain, 40_000);
        request.coins = vec![CoinOutpoint {
            txid: txid.clone(),
            vout,
        }];
        request.additional_payments = vec![SendPayment {
            address: second.clone(),
            amount: "0.0003".into(),
            memo: None,
        }];
        request.memo = Some(memo.clone());
        request.fee_rate_svb = Some("3".into());
        request
    };
    let built = account.service.build_send(request()).await.unwrap();
    let PreparedPayload::AccountTransfer(prepared) = account
        .service
        .load_send_artifact(built.id.clone())
        .await
        .unwrap()
        .prepared
    else {
        panic!("not an account transfer")
    };
    let spent: Vec<_> = prepared
        .inputs
        .iter()
        .map(|input| (input.utxo.txid.to_string(), input.utxo.vout))
        .collect();
    assert_eq!(spent, [(txid.clone(), vout)]);
    let script =
        |address: &str| crate::send::account_utxo::recipient_script(chain, address).unwrap();
    let to = account.request(chain, 1).to_address;
    let change = 100_000 - 40_000 - 30_000 - prepared.fee;
    assert_eq!(
        prepared.outputs,
        [
            (script(&to), 40_000),
            (script(&second), 30_000),
            (
                crate::send::bitcoin::op_return_script(chain, &memo).unwrap(),
                0
            ),
            (
                crate::send::account_utxo::source_script(chain, &account.root).unwrap(),
                change
            ),
        ]
    );
    let vsize = crate::send::bitcoin::estimate_vsize(
        prepared
            .inputs
            .iter()
            .map(|input| input.utxo.script_pubkey.as_slice()),
        prepared.outputs.iter().map(|(script, _)| script.len()),
    )
    .unwrap();
    assert_eq!(prepared.fee, vsize * 3);
    let units = |sats: u64| crate::amount::decimal::from_units(u128::from(sats), 8);
    assert_eq!(
        built.review.network_fee,
        Some(NetworkFee {
            amount: units(prepared.fee),
            bound: FeeBound::Exact,
            value: None,
            ceiling: None,
        })
    );
    assert_eq!(built.review.total, Some(units(70_000 + prepared.fee)));
    assert_eq!(built.additional_payments, request().additional_payments);

    account
        .service
        .set_coin_frozen("w".into(), txid.clone(), vout, true)
        .await
        .unwrap();
    let refused = account.service.build_send(request()).await.unwrap_err();
    assert!(refused.to_string().contains("frozen"), "{refused}");
    let mut stranger = request();
    stranger.coins[0].txid = "77".repeat(32);
    let refused = account.service.build_send(stranger).await.unwrap_err();
    assert!(
        refused.to_string().contains("not this wallet's"),
        "{refused}"
    );

    // A rate above Bitcoin Core's own ceiling is refused, typed or not: at
    // 10,001 sat/vB this send would pay more in fee than it sends.
    for (rate, taken) in [("10000", true), ("10001", false), ("1000000", false)] {
        let policy = account.service.account_fee_policy(chain, Some(rate)).await;
        assert_eq!(policy.is_ok(), taken, "{rate}");
    }
    let mut dear = request();
    dear.fee_rate_svb = Some("10001".into());
    let refused = account.service.build_send(dear).await.unwrap_err();
    assert!(
        refused.to_string().contains("Invalid fee rate"),
        "{refused}"
    );

    // A further recipient passes the same address rule as the first:
    // another network's address, or none at all, is refused before anything
    // is built.
    for foreign in ["1BvBMSEYstWetqTFn5Au4m4GFg7xJaNVN2", "not an address"] {
        let mut request = request();
        request.additional_payments[0].address = foreign.into();
        let refused = account.service.build_send(request).await.unwrap_err();
        assert!(
            refused.to_string().contains("Invalid destination"),
            "{foreign}: {refused}"
        );
    }

    let dogecoin = Account::new(Chain::Dogecoin).await;
    dogecoin.fund(&dogecoin.root, 1, 1_000_000_000);
    let mut request = dogecoin.request(Chain::Dogecoin, 100_000_000);
    request.additional_payments = vec![SendPayment {
        address: dogecoin.receive.0.clone(),
        amount: "1".into(),
        memo: None,
    }];
    let refused = dogecoin.service.build_send(request).await.unwrap_err();
    assert!(
        refused.to_string().contains("does not take that option"),
        "{refused}"
    );
}

/// Dogecoin Core charges an output under 0.01 DOGE that much again in fee
/// and relays none under 0.001 DOGE, so smaller change joins the fee.
#[tokio::test]
async fn dogecoin_change_under_its_dust_limit_joins_the_fee() {
    let chain = Chain::Dogecoin;
    let account = Account::new(chain).await;
    account.fund(&account.root, 1, 100_000_000);
    // One input and two outputs fit a kilobyte: a 0.01 DOGE fee, leaving
    // 0.005 DOGE of change.
    let built = account
        .service
        .build_send(account.request(chain, 98_500_000))
        .await
        .unwrap();
    let PreparedPayload::AccountTransfer(prepared) = account
        .service
        .load_send_artifact(built.id)
        .await
        .unwrap()
        .prepared
    else {
        panic!("not an account transfer")
    };
    assert_eq!(prepared.outputs.len(), 1);
    assert_eq!(prepared.fee, 1_500_000);
}

/// A Zcash transfer is bound to the network upgrade and expiry height it was
/// built under: an indexer on another upgrade's branch, or a tip at its
/// expiry, signs nothing, and a signed transfer past its expiry is not sent
/// again.
#[tokio::test]
async fn a_zcash_transfer_is_signed_and_sent_only_on_its_branch_before_its_expiry() {
    let chain = Chain::Zcash;
    let account = Account::new(chain).await;
    account.fund(&account.root, 1, 1_000_000);
    let built = account
        .service
        .build_send(account.request(chain, 100_000))
        .await
        .unwrap();
    let PreparedPayload::AccountTransfer(prepared) = account
        .service
        .load_send_artifact(built.id.clone())
        .await
        .unwrap()
        .prepared
    else {
        panic!("not an account transfer")
    };
    let AccountProtocol::Zcash { expiry_height, .. } = prepared.protocol else {
        panic!("not a Zcash transfer")
    };
    // NU7's 120 blocks past the next one.
    assert_eq!(expiry_height, 3_620_121);
    let sign = || {
        account
            .service
            .sign_send(built.id.clone(), built.review_digest.clone(), None, None)
    };
    // NU5's branch, NU6.2's, and NU6.3's, which NU7 replaced.
    for stale in [0xc2d6_d0b4, 0x5437_f330, 0x37a5_165b] {
        account.ledger.lock().unwrap().claimed_branch = Some(stale);
        let refused = sign().await.unwrap_err();
        assert!(
            refused
                .to_string()
                .contains("Zcash consensus upgrade is unsupported or inconsistent"),
            "{stale:08x}: {refused}"
        );
    }
    account.ledger.lock().unwrap().claimed_branch = None;
    account.ledger.lock().unwrap().height = expiry_height;
    let refused = sign().await.unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("Zcash transaction expired or consensus changed"),
        "{refused}"
    );
    assert_eq!(
        account
            .service
            .inspect_send(built.id.clone())
            .await
            .unwrap()
            .stage,
        SendStage::Prepared
    );

    account.ledger.lock().unwrap().height = 3_620_000;
    let signed = sign().await.unwrap();
    account.ledger.lock().unwrap().accepted_hash = signed.transaction_hash.clone().unwrap();
    let sent = account
        .service
        .broadcast_send(signed.id.clone(), vec![account.server.uri()])
        .await
        .unwrap();
    assert_eq!(sent.attempts[0].outcome, SubmissionOutcome::Accepted);
    account.ledger.lock().unwrap().height = expiry_height;
    let refused = account
        .service
        .broadcast_send(signed.id.clone(), vec![account.server.uri()])
        .await
        .unwrap_err();
    assert!(
        refused.to_string().contains("Signed transaction expired"),
        "{refused}"
    );
    assert_eq!(
        account.ledger.lock().unwrap().submitted,
        [signed.signed_payload.unwrap()]
    );
    assert_eq!(
        account
            .service
            .inspect_send(signed.id)
            .await
            .unwrap()
            .attempts
            .len(),
        1
    );
}

/// A transparent Zcash send spends exactly the coins chosen and pays each
/// recipient in order, then its change, for ZIP-317's conventional fee of
/// what it spends and pays: librustzcash's builder, given the same coins,
/// outputs and expiry under the same upgrade, accepts that fee and makes the
/// same bytes. A fee rate is not a Zcash send's option.
#[tokio::test]
async fn a_zcash_send_pays_each_recipient_from_the_coins_chosen_as_librustzcash_builds_it() {
    use crate::send::stages::{FeeBound, NetworkFee};
    use crate::send::{CoinOutpoint, SendPayment};
    use zcash_primitives::transaction::builder::{BuildConfig, Builder, BundlePadding};
    use zcash_primitives::transaction::fees::zip317::FeeRule;
    use zcash_protocol::consensus::{BlockHeight, Network};
    use zcash_protocol::value::Zatoshis;
    let chain = Chain::Zcash;
    let account = Account::new(chain).await;
    account.fund(&account.root, 1, 1_000_000);
    account.fund(&account.receive.0, 2, 600_000);
    let (txid, vout, _) = account
        .ledger
        .lock()
        .unwrap()
        .held(chain, &account.receive.0)[0]
        .clone();
    let second = account.context.derive(10).unwrap().0;
    let request = || {
        let mut request = account.request(chain, 100_000);
        request.coins = vec![CoinOutpoint {
            txid: txid.clone(),
            vout,
        }];
        request.additional_payments = vec![SendPayment {
            address: second.clone(),
            amount: "0.002".into(),
            memo: None,
        }];
        request
    };
    let built = account.service.build_send(request()).await.unwrap();
    let PreparedPayload::AccountTransfer(prepared) = account
        .service
        .load_send_artifact(built.id.clone())
        .await
        .unwrap()
        .prepared
    else {
        panic!("not an account transfer")
    };
    let spent: Vec<_> = prepared
        .inputs
        .iter()
        .map(|input| (input.utxo.txid.to_string(), input.utxo.vout))
        .collect();
    assert_eq!(spent, [(txid.clone(), vout)]);
    let script =
        |address: &str| crate::send::account_utxo::recipient_script(chain, address).unwrap();
    let to = account.request(chain, 1).to_address;
    // One input and three outputs: three logical actions.
    assert_eq!(prepared.fee, 15_000);
    assert_eq!(
        prepared.outputs,
        [
            (script(&to), 100_000),
            (script(&second), 200_000),
            (script(&account.root), 600_000 - 300_000 - 15_000),
        ]
    );
    assert_eq!(
        built.review.network_fee,
        Some(NetworkFee {
            amount: "0.00015".into(),
            bound: FeeBound::Exact,
            value: None,
            ceiling: None,
        })
    );
    assert_eq!(built.additional_payments, request().additional_payments);
    let AccountProtocol::Zcash { expiry_height, .. } = prepared.protocol else {
        panic!("not a Zcash transfer")
    };
    let signed = account
        .service
        .sign_send(built.id.clone(), built.review_digest.clone(), None, None)
        .await
        .unwrap();

    // librustzcash's builder: V5 under NU7 at the next block, the same
    // expiry, and the coin's key from the same phrase and path.
    let key = crate::derivation::dispatch::derive_for_chain(
        chain,
        SEED,
        account.receive.1.as_deref().unwrap(),
        None,
        None,
        None,
        crate::derivation::types::Wants::PRIVATE_KEY,
    )
    .unwrap()
    .private_key_hex
    .unwrap();
    let key = secp256k1_zcash::SecretKey::from_secret_bytes(
        hex::decode(key).unwrap().try_into().unwrap(),
    )
    .unwrap();
    let mut keys = zcash_transparent::builder::TransparentSigningSet::new();
    let pubkey = keys.add_key(key);
    let mut builder = Builder::new(
        Network::MainNetwork,
        BlockHeight::from_u32(3_620_001),
        BuildConfig::Standard {
            sapling_anchor: None,
            orchard_anchor: None,
            ironwood_anchor: None,
            orchard_padding: BundlePadding::DEFAULT,
            ironwood_padding: BundlePadding::DEFAULT,
        },
    )
    .with_expiry_height(BlockHeight::from_u32(expiry_height));
    builder
        .propose_version::<std::convert::Infallible>(zcash_primitives::transaction::TxVersion::V5)
        .unwrap();
    for input in &prepared.inputs {
        builder
            .add_transparent_p2pkh_input(
                pubkey,
                zcash_transparent::bundle::OutPoint::new(
                    input.utxo.txid.wire_bytes(),
                    input.utxo.vout,
                ),
                zcash_transparent::bundle::TxOut::new(
                    Zatoshis::from_u64(input.utxo.value).unwrap(),
                    zcash_transparent::address::Script(zcash_script::script::Code(
                        input.utxo.script_pubkey.clone(),
                    )),
                ),
            )
            .unwrap();
    }
    for (script, value) in &prepared.outputs {
        let hash: [u8; 20] = script[3..23].try_into().unwrap();
        builder
            .add_transparent_output(
                &zcash_transparent::address::TransparentAddress::PublicKeyHash(hash),
                Zatoshis::from_u64(*value).unwrap(),
            )
            .unwrap();
    }
    // The build balances only at the fee ZIP-317 requires.
    let reference = builder
        .build(
            &keys,
            &[],
            &[],
            crate::wallet_db::zcash::zcash_rng(),
            &crate::send::zcash_shielded::NoSapling,
            &crate::send::zcash_shielded::NoSapling,
            &FeeRule::standard(),
        )
        .unwrap();
    let mut bytes = Vec::new();
    reference.transaction().write(&mut bytes).unwrap();
    assert_eq!(signed.signed_payload.unwrap(), hex::encode(bytes));
    assert_eq!(
        signed.transaction_hash.unwrap(),
        reference.transaction().txid().to_string()
    );

    let mut rated = request();
    rated.fee_rate_svb = Some("3".into());
    let options = crate::send::SendOptions {
        fee_rate: Some("3".into()),
        ..Default::default()
    };
    let refused = options.apply(&mut rated).unwrap_err();
    assert!(
        refused.to_string().contains("does not take that option"),
        "{refused}"
    );
}

/// Qtum, Fractal Bitcoin, eCash and DigiByte: a send is built from the
/// account's outputs, signed, and broadcast through the network's own
/// indexer API (Blockbook, Esplora, Chronik's protobuf), which is first
/// checked to be the network, and the bytes sent are the bytes signed.
#[tokio::test]
async fn each_new_network_builds_signs_and_broadcasts_through_its_indexer() {
    for chain in [
        Chain::Qtum,
        Chain::FractalBitcoin,
        Chain::Ecash,
        Chain::Digibyte,
    ] {
        let scale = if chain == Chain::Qtum { 100 } else { 1 };
        let account = Account::new(chain).await;
        account.fund(&account.root, 1, 100_000 * scale);
        account.fund(&account.change.0, 3, 500_000 * scale);
        let built = account
            .service
            .build_send(account.request(chain, 300_000 * scale))
            .await
            .unwrap();
        let PreparedPayload::AccountTransfer(prepared) = account
            .service
            .load_send_artifact(built.id.clone())
            .await
            .unwrap()
            .prepared
        else {
            panic!("{chain}: not an account transfer")
        };
        assert_eq!(
            prepared.protocol,
            AccountProtocol::for_chain(chain).unwrap(),
            "{chain}"
        );
        // Each network's fee floor: Qtum's 400 sat/vB on one P2PKH input
        // and two outputs (226 bytes), DigiByte's 100 on one P2WPKH input
        // (141 vB), eCash's 1,000 per started kilobyte; Fractal pays the
        // indexer's 2 sat/vB.
        let expected_fee = match chain {
            Chain::Qtum => 226 * 400,
            Chain::Digibyte => 141 * 100,
            Chain::Ecash => 1_000,
            _ => 141 * 2,
        };
        assert_eq!(prepared.fee, expected_fee, "{chain}");
        let signed = account
            .service
            .sign_send(built.id, built.review_digest, None, None)
            .await
            .unwrap();
        let hash = signed.transaction_hash.clone().unwrap();
        account.ledger.lock().unwrap().accepted_hash = hash.clone();
        let sent = account
            .service
            .broadcast_send(signed.id.clone(), vec![account.server.uri()])
            .await
            .unwrap();
        assert_eq!(
            sent.attempts[0].outcome,
            SubmissionOutcome::Accepted,
            "{chain}"
        );
        assert_eq!(
            sent.transaction_hash.as_deref(),
            Some(hash.as_str()),
            "{chain}"
        );
        assert_eq!(
            account.ledger.lock().unwrap().submitted,
            [signed.signed_payload.unwrap()],
            "{chain}"
        );
    }
}

/// Fractal's keys and addresses are Bitcoin's, so its outputs are read
/// only from an indexer naming Fractal's block 1: in a process whose
/// indexer names Bitcoin's, a send is neither built nor, once reviewed,
/// signed. eCash's indexer must name its block 896,800 before it
/// broadcasts.
#[tokio::test]
async fn an_indexer_on_another_network_is_refused_before_signing() {
    let bitcoin_block_one = Chain::Bitcoin.identity_block().unwrap().1;
    let account = Account::new(Chain::FractalBitcoin).await;
    account.fund(&account.root, 1, 500_000);
    account.ledger.lock().unwrap().claimed_identity = Some(bitcoin_block_one.clone());
    account.service.network_checks.forget();
    let refused = account
        .service
        .build_send(account.request(Chain::FractalBitcoin, 100_000))
        .await
        .unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("is not on the Fractal Bitcoin network"),
        "{refused}"
    );
    account.ledger.lock().unwrap().claimed_identity = None;
    account.service.network_checks.forget();
    let built = account
        .service
        .build_send(account.request(Chain::FractalBitcoin, 100_000))
        .await
        .unwrap();
    account.ledger.lock().unwrap().claimed_identity = Some(bitcoin_block_one);
    account.service.network_checks.forget();
    let refused = account
        .service
        .sign_send(built.id.clone(), built.review_digest, None, None)
        .await
        .unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("is not on the Fractal Bitcoin network"),
        "{refused}"
    );
    assert_eq!(
        account.service.inspect_send(built.id).await.unwrap().stage,
        SendStage::Prepared
    );

    // A Bitcoin Cash Chronik (any block there but eCash's) takes no eCash
    // broadcast.
    let account = Account::new(Chain::Ecash).await;
    account.fund(&account.root, 1, 500_000);
    let built = account
        .service
        .build_send(account.request(Chain::Ecash, 100_000))
        .await
        .unwrap();
    let signed = account
        .service
        .sign_send(built.id, built.review_digest, None, None)
        .await
        .unwrap();
    account.ledger.lock().unwrap().claimed_identity = Some("11".repeat(32));
    account.service.network_checks.forget();
    assert!(
        account
            .service
            .broadcast_send(signed.id, vec![account.server.uri()])
            .await
            .is_err()
    );
    assert!(account.ledger.lock().unwrap().submitted.is_empty());
}

/// A Qtum staking reward is spent only once it has 2,000 confirmations, and
/// a coinstake output paying the key itself (P2PK) is never spent by the
/// account's P2PKH signer; an output the indexer lists that its
/// transaction does not pay is refused.
#[tokio::test]
async fn qtum_spends_only_mature_outputs_paying_its_address() {
    let chain = Chain::Qtum;
    let account = Account::new(chain).await;
    let script = crate::send::account_utxo::source_script(chain, &account.root).unwrap();
    let p2pk = [&[0x21][..], &[0x02; 33][..], &[0xac][..]].concat();
    // A coinstake's first output is empty and worthless.
    let coinstake = (Vec::new(), 0);
    let ordinary = account.transaction(1, (P2PKH.to_vec(), 1), (script.clone(), 50_000_000), 6);
    let maturing = account.transaction(2, coinstake.clone(), (script.clone(), 200_000_000), 1_999);
    let to_the_key = account.transaction(3, coinstake.clone(), (p2pk, 300_000_000), 5_000);
    account.ledger.lock().unwrap().outputs.insert(
        account.root.clone(),
        vec![ordinary.clone(), maturing, to_the_key],
    );
    let refused = account
        .service
        .build_send(account.request(chain, 60_000_000))
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("nsufficient"), "{refused}");
    let built = account
        .service
        .build_send(account.request(chain, 20_000_000))
        .await
        .unwrap();
    let PreparedPayload::AccountTransfer(prepared) = account
        .service
        .load_send_artifact(built.id)
        .await
        .unwrap()
        .prepared
    else {
        panic!("not an account transfer")
    };
    assert_eq!(prepared.inputs.len(), 1);
    assert_eq!(prepared.inputs[0].utxo.txid.to_string(), ordinary.0);

    // Matured at 2,000 confirmations, the reward is spent too.
    let matured = account.transaction(4, coinstake, (script.clone(), 200_000_000), 2_000);
    account
        .ledger
        .lock()
        .unwrap()
        .outputs
        .insert(account.root.clone(), vec![ordinary, matured.clone()]);
    let built = account
        .service
        .build_send(account.request(chain, 150_000_000))
        .await
        .unwrap();
    let PreparedPayload::AccountTransfer(prepared) = account
        .service
        .load_send_artifact(built.id)
        .await
        .unwrap()
        .prepared
    else {
        panic!("not an account transfer")
    };
    assert_eq!(prepared.inputs[0].utxo.txid.to_string(), matured.0);

    // The indexer lists an amount its transaction does not pay.
    account
        .ledger
        .lock()
        .unwrap()
        .outputs
        .insert(account.root.clone(), vec![(matured.0, 1, 199_999_999)]);
    assert!(
        account
            .service
            .build_send(account.request(chain, 20_000_000))
            .await
            .is_err()
    );
}

/// Sign and broadcast `built`, the indexer accepting it and serving it
/// unconfirmed, the outputs it spends gone from the addresses' lists.
async fn sign_and_broadcast(
    account: &Account,
    built: crate::send::stages::SendArtifact,
) -> crate::send::stages::SendArtifact {
    let prepared = account
        .service
        .load_send_artifact(built.id.clone())
        .await
        .unwrap()
        .prepared;
    let spent = prepared.spent_coins().expect("coins to spend").inputs;
    let signed = account
        .service
        .sign_send(built.id, built.review_digest, None, None)
        .await
        .unwrap();
    let hash = signed.transaction_hash.clone().unwrap();
    {
        let mut ledger = account.ledger.lock().unwrap();
        ledger.accepted_hash = hash.clone();
        ledger
            .transactions
            .insert(hash, (signed.signed_payload.clone().unwrap(), 0));
        for input in spent {
            for outputs in ledger.outputs.values_mut() {
                outputs.retain(|(txid, vout, _)| {
                    (txid.as_str(), *vout)
                        != (input.utxo.txid.to_string().as_str(), input.utxo.vout)
                });
            }
        }
    }
    let sent = account
        .service
        .broadcast_send(signed.id, vec![account.server.uri()])
        .await
        .unwrap();
    assert_eq!(
        sent.attempts.last().unwrap().outcome,
        SubmissionOutcome::Accepted
    );
    sent
}

/// The account transfer the stored send `id` prepared.
async fn prepared_transfer(account: &Account, id: &str) -> PreparedAccountTransfer {
    let PreparedPayload::AccountTransfer(prepared) = account
        .service
        .load_send_artifact(id.to_string())
        .await
        .unwrap()
        .prepared
    else {
        panic!("not an account transfer")
    };
    prepared
}

/// BIP-125's floor: every evicted fee, the replaced transaction's
/// descendants' included, and 1 sat/vB of the replacement's own size; a
/// higher rate than the replaced one's in whole sat per 1,000 vB; and the
/// rate of the best chunk of what it evicts, four weight units a virtual
/// byte.
#[test]
fn a_replacement_pays_what_it_evicts_its_relay_and_a_higher_rate() {
    use super::super::fee_bump::{Evicted, replacement_minimum_fee};
    let alone = Evicted::alone;
    assert_eq!(replacement_minimum_fee(&alone(282, 564), 141), 423);
    // A much larger replacement still pays a higher rate: 10 sat/vB over
    // 100 vB is 1,000, so 500 vB pays more than 5,000.
    assert_eq!(replacement_minimum_fee(&alone(1_000, 400), 500), 5_001);
    // 20,001 over 2,000 vB is 10,000.5 sat per 1,000 vB, which Bitcoin
    // Core 29 rounds down to the replaced rate and refuses.
    assert_eq!(replacement_minimum_fee(&alone(1_000, 400), 2_000), 20_002);
    // A child's 2,200 sat is paid too.
    let with_child = alone(282, 564).with(2_200, 440, &[0]);
    assert_eq!(replacement_minimum_fee(&with_child, 141), 282 + 2_200 + 141);
    // A replacement larger than a parent and its child together pays their
    // rate together, 20 sat/vB, over all of its size.
    let paid_for = alone(1_000, 400).with(3_000, 400, &[0]);
    assert_eq!(replacement_minimum_fee(&paid_for, 500), 10_000);
}

/// The chunk whose rate a replacement pays is the evicted set paying the
/// most per weight unit among those holding every evicted transaction
/// their members spend: two children that pay more than their parent go
/// together and a grandchild paying less stays out; a grandchild comes
/// with both its parents, in whatever order they are listed.
#[test]
fn a_replacement_pays_the_rate_of_the_best_chunk_it_evicts() {
    use super::super::fee_bump::{Evicted, replacement_minimum_fee};
    // The replaced transaction pays nothing over 400 units, each child
    // 4,000 over 400 and a grandchild nothing over 4,000: the best is the
    // first three, 8,000 over 1,200 units, so 1,000 vB pays 26,667.
    let children = Evicted::alone(0, 400)
        .with(4_000, 400, &[0])
        .with(4_000, 400, &[0])
        .with(0, 4_000, &[1]);
    assert_eq!(replacement_minimum_fee(&children, 1_000), 26_667);
    // A grandchild of 10,000 spends both children of 100 each, so all four
    // are the chunk: 10,300 over 1,600 units.
    let both = Evicted::alone(100, 400)
        .with(100, 400, &[0])
        .with(100, 400, &[0])
        .with(10_000, 400, &[1, 2]);
    assert_eq!(replacement_minimum_fee(&both, 1_000), 25_750);
    let listed_first = Evicted::alone(100, 400)
        .with(10_000, 400, &[2, 3])
        .with(100, 400, &[0])
        .with(100, 400, &[0]);
    assert_eq!(replacement_minimum_fee(&listed_first, 1_000), 25_750);
}

/// The wallet's own sends a replacement evicts: those spending an output
/// of the replaced transaction, and those spending theirs in turn, in any
/// order; not one spending something else.
#[test]
fn a_replacement_evicts_the_sends_spending_what_it_replaces() {
    use super::super::fee_bump::spending;
    let txid = |byte: u8| -> Txid { hex::encode([byte; 32]).parse().unwrap() };
    let spends = |parents: &[u8]| parents.iter().map(|byte| txid(*byte)).collect();
    // 4 spends 3, which spends 1, which spends the replaced 9; 2 spends
    // an unrelated 8; 5 spends 8 and 4.
    let sends = vec![
        (txid(4), spends(&[3])),
        (txid(2), spends(&[8])),
        (txid(3), spends(&[1])),
        (txid(1), spends(&[9, 7])),
        (txid(5), spends(&[8, 4])),
    ];
    let mut found = spending(&sends, BTreeSet::from([txid(9)]));
    found.sort();
    assert_eq!(found, [0, 2, 3, 4]);
    assert!(spending(&sends, BTreeSet::from([txid(6)])).is_empty());
}

/// A transaction the replaced one's outputs fund, and so on, as Esplora
/// lists them: each one's fee is paid again and its size counted, the
/// rate asked refused below that, a transaction a confirmed one spends is
/// not replaced, and nor is one evicting more than 100 with it.
#[tokio::test]
async fn a_replacement_pays_for_the_transactions_spending_the_replaced_one() {
    use crate::send::stages::WalletOperation;
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    account.fund(&account.root, 1, 100_000);
    let mut request = account.request(chain, 60_000);
    request.fee_rate_svb = Some("2".into());
    let original =
        sign_and_broadcast(&account, account.service.build_send(request).await.unwrap()).await;
    let hash = original.transaction_hash.clone().unwrap();
    let replaced = prepared_transfer(&account, &original.id).await;
    let vsize = crate::send::bitcoin::estimate_vsize(
        replaced
            .inputs
            .iter()
            .map(|input| input.utxo.script_pubkey.as_slice()),
        replaced.outputs.iter().map(|(script, _)| script.len()),
    )
    .unwrap();
    // The recipient spends its output at 40 sat/vB, and another spends
    // that: 5,640 and 4,000 sat more to pay, 141 and 100 vB more evicted.
    let first = account.spender(&[(hash.clone(), 0)], 5_640, 564);
    account.spender(&[(first, 0)], 4_000, 400);
    let build = |rate: &str| {
        account
            .service
            .build_bitcoin_replacement(original.id.clone(), rate.into(), false)
    };
    // 20 sat/vB pays ten times the replaced rate, short of the children.
    let minimum = replaced.fee + 5_640 + 4_000 + vsize;
    let refused = build("20").await.unwrap_err();
    assert!(
        refused
            .to_string()
            .contains(&format!("at least {} sat/vB", minimum.div_ceil(vsize))),
        "{refused}"
    );
    let built = build(&minimum.div_ceil(vsize).to_string()).await.unwrap();
    let stored = account.service.load_send_artifact(built.id).await.unwrap();
    let PreparedPayload::AccountTransfer(prepared) = &stored.prepared else {
        panic!("not an account transfer")
    };
    assert!(prepared.fee >= minimum);
    assert!(matches!(
        stored.view.operation,
        Some(WalletOperation::ReplaceTransaction { cancel: false, .. })
    ));

    // A confirmed spender confirms what it spends.
    account.ledger.lock().unwrap().spenders[1].4 = true;
    let refused = build("200").await.unwrap_err();
    assert!(refused.to_string().contains("confirmed"), "{refused}");

    // 99 descendants are evicted with it, the most nodes relay; a 100th
    // is one too many.
    let chain_of = |count: usize| {
        account.ledger.lock().unwrap().spenders.clear();
        let mut spent = hash.clone();
        for _ in 0..count {
            spent = account.spender(&[(spent, 0)], 100, 400);
        }
    };
    chain_of(99);
    build("200").await.unwrap();
    chain_of(100);
    let refused = build("200").await.unwrap_err();
    assert!(refused.to_string().contains("more than 100"), "{refused}");
}

/// A replacement larger than the replaced send and its child together
/// pays their rate together over all of its size, though a large
/// grandchild paying little brings the rate of everything evicted down and
/// the evicted fees with the relay fee come to less: Bitcoin Core 31
/// refuses a replacement below it, whose feerate diagram would be lower
/// where the send and its child first pay.
#[tokio::test]
async fn a_replacement_pays_the_rate_of_the_best_chunk_of_what_it_evicts() {
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    let own = crate::send::account_utxo::source_script(chain, &account.root).unwrap();
    let coins = [100_000, 10_000, 10_000, 10_000]
        .into_iter()
        .zip(1..)
        .map(|(value, serial)| {
            account.transaction(serial, (P2PKH.to_vec(), 1), (own.clone(), value), 6)
        })
        .collect();
    account
        .ledger
        .lock()
        .unwrap()
        .outputs
        .insert(account.root.clone(), coins);
    let mut request = account.request(chain, 95_000);
    request.fee_rate_svb = Some("2".into());
    let original =
        sign_and_broadcast(&account, account.service.build_send(request).await.unwrap()).await;
    let hash = original.transaction_hash.clone().unwrap();
    let replaced = prepared_transfer(&account, &original.id).await;
    assert_eq!(replaced.inputs.len(), 1);
    let weight = {
        let ledger = account.ledger.lock().unwrap();
        bitcoin::consensus::encode::deserialize_hex::<bitcoin::Transaction>(
            &ledger.transactions[&hash].0,
        )
        .unwrap()
        .weight()
        .to_wu()
    };
    // The recipient's child pays 20,000 over 440 units; its own child
    // 1,000 over 40,000.
    let first = account.spender(&[(hash.clone(), 0)], 20_000, 440);
    account.spender(&[(first, 0)], 1_000, 40_000);
    // The replaced coin and two more pay the recipient and change.
    let vsize = crate::send::bitcoin::estimate_vsize(
        [own.as_slice(); 3],
        replaced.outputs.iter().map(|(script, _)| script.len()),
    )
    .unwrap();
    let minimum = ((replaced.fee + 20_000) * 4 * vsize).div_ceil(weight + 440);
    let evicted_and_relay = replaced.fee + 21_000 + vsize;
    assert!(evicted_and_relay < minimum);
    let build = |rate: u64| {
        account
            .service
            .build_bitcoin_replacement(original.id.clone(), rate.to_string(), false)
    };
    let refused = build(evicted_and_relay.div_ceil(vsize)).await.unwrap_err();
    assert!(
        refused
            .to_string()
            .contains(&format!("at least {} sat/vB", minimum.div_ceil(vsize))),
        "{refused}"
    );
    let built = build(minimum.div_ceil(vsize)).await.unwrap();
    let prepared = prepared_transfer(&account, &built.id).await;
    assert_eq!(prepared.inputs.len(), 3);
    assert!(prepared.fee >= minimum);
}

/// What a replacement evicts is read again before it is signed: a
/// transaction spending the replaced send that appeared after the
/// replacement was built, whose fee the replacement no longer pays, is
/// refused until it is built again, as is one now confirmed; once it is
/// gone, the replacement signs.
#[tokio::test]
async fn a_replacement_reads_what_it_evicts_again_before_it_is_signed() {
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    account.fund(&account.root, 1, 100_000);
    let mut request = account.request(chain, 60_000);
    request.fee_rate_svb = Some("2".into());
    let original =
        sign_and_broadcast(&account, account.service.build_send(request).await.unwrap()).await;
    let hash = original.transaction_hash.clone().unwrap();
    let built = account
        .service
        .build_bitcoin_replacement(original.id.clone(), "10".into(), false)
        .await
        .unwrap();
    let sign = || {
        account
            .service
            .sign_send(built.id.clone(), built.review_digest.clone(), None, None)
    };
    // The recipient spends its output at 40 sat/vB.
    account.spender(&[(hash, 0)], 5_640, 564);
    let refused = sign().await.unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("Network fee changed; build and review again"),
        "{refused}"
    );
    account.ledger.lock().unwrap().spenders[0].4 = true;
    let refused = sign().await.unwrap_err();
    assert!(refused.to_string().contains("confirmed"), "{refused}");
    account.ledger.lock().unwrap().spenders.clear();
    sign().await.unwrap();
}

/// What a signed replacement evicts is read again before its first
/// broadcast: a transaction spending the replaced send that appeared after
/// the replacement was signed, whose fee it no longer pays, keeps it from
/// every node, as do one now confirmed and more than nodes evict; once they
/// are gone, the replacement is sent.
#[tokio::test]
async fn a_replacement_reads_what_it_evicts_again_before_it_is_broadcast() {
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    account.fund(&account.root, 1, 100_000);
    let mut request = account.request(chain, 60_000);
    request.fee_rate_svb = Some("2".into());
    let original =
        sign_and_broadcast(&account, account.service.build_send(request).await.unwrap()).await;
    let hash = original.transaction_hash.clone().unwrap();
    let built = account
        .service
        .build_bitcoin_replacement(original.id.clone(), "10".into(), false)
        .await
        .unwrap();
    let signed = account
        .service
        .sign_send(built.id, built.review_digest, None, None)
        .await
        .unwrap();
    let broadcast = || {
        account
            .service
            .broadcast_send(signed.id.clone(), vec![account.server.uri()])
    };
    let submitted = account.ledger.lock().unwrap().submitted.len();
    // The recipient spends its output at 40 sat/vB.
    account.spender(&[(hash.clone(), 0)], 5_640, 564);
    let refused = broadcast().await.unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("Network fee changed; build and review again"),
        "{refused}"
    );
    account.ledger.lock().unwrap().spenders[0].4 = true;
    let refused = broadcast().await.unwrap_err();
    assert!(refused.to_string().contains("confirmed"), "{refused}");
    // A chain of 100 spenders is more than nodes evict for one replacement.
    account.ledger.lock().unwrap().spenders = (1..=100u8)
        .map(|serial| {
            let spent = if serial == 1 {
                hash.clone()
            } else {
                hex::encode([serial - 1; 32])
            };
            (hex::encode([serial; 32]), (spent, 0), 100, 400, false)
        })
        .collect();
    let refused = broadcast().await.unwrap_err();
    assert!(refused.to_string().contains("more than 100"), "{refused}");
    assert_eq!(account.ledger.lock().unwrap().submitted.len(), submitted);
    account.ledger.lock().unwrap().spenders.clear();
    account.ledger.lock().unwrap().accepted_hash = signed.transaction_hash.clone().unwrap();
    let sent = broadcast().await.unwrap();
    assert_eq!(
        sent.attempts.last().unwrap().outcome,
        SubmissionOutcome::Accepted
    );
}

/// A send the indexer no longer knows, as once it left the mempools or a
/// node took a replacement of it, evicts nothing the indexer lists: its
/// replacement pays for it alone, is signed from the inputs of its own
/// signed bytes and is sent, and the send's record is marked replaced.
#[tokio::test]
async fn a_send_the_indexer_no_longer_knows_is_replaced_against_itself() {
    use crate::store::persistence_models::TransactionFailure;
    use crate::store::wallet_domain::TransactionStatus;
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    account.fund(&account.root, 1, 100_000);
    let mut request = account.request(chain, 60_000);
    request.fee_rate_svb = Some("2".into());
    let original =
        sign_and_broadcast(&account, account.service.build_send(request).await.unwrap()).await;
    account
        .ledger
        .lock()
        .unwrap()
        .gone
        .insert(original.transaction_hash.clone().unwrap());
    let built = account
        .service
        .build_bitcoin_replacement(original.id.clone(), "10".into(), false)
        .await
        .unwrap();
    let replacement = sign_and_broadcast(&account, built).await;
    let record = account
        .service
        .history_record(&original.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.status, TransactionStatus::Failed);
    assert_eq!(
        record.failure_reason,
        Some(TransactionFailure::Replaced {
            transaction_hash: replacement.transaction_hash.unwrap()
        })
    );
}

/// A send every node refused is replaced from its own signed bytes, with no
/// verdict on it: the indexer knows nothing of it and lists its coins
/// unspent. A speed-up spends each of them once beside the coin it adds;
/// refused too, it is cancelled in turn, everything back to the wallet. The
/// cancel, once a node takes it, has replaced both.
#[tokio::test]
async fn a_send_every_node_refused_is_sped_up_and_cancelled() {
    use crate::store::persistence_models::TransactionFailure;
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    account.fund(&account.root, 1, 100_000);
    account.fund(&account.receive.0, 2, 30_000);
    let own = crate::send::account_utxo::source_script(chain, &account.root).unwrap();
    let refused = async |built| {
        let signed = sign_only(&account, built).await.unwrap();
        {
            let mut ledger = account.ledger.lock().unwrap();
            ledger.refuses = true;
            ledger.gone.insert(signed.transaction_hash.clone().unwrap());
        }
        let sent = account
            .service
            .broadcast_send(signed.id, vec![account.server.uri()])
            .await
            .unwrap();
        assert_eq!(sent.attempts[0].outcome, SubmissionOutcome::Uncertain);
        sent
    };
    let mut request = account.request(chain, 95_000);
    request.fee_rate_svb = Some("2".into());
    let original = refused(account.service.build_send(request).await.unwrap()).await;
    let held = spent_by(&account, &original.id).await;
    let replacement = |id: &str, rate: &str, cancel| {
        account
            .service
            .build_bitcoin_replacement(id.to_string(), rate.into(), cancel)
    };
    let sped_up = refused(replacement(&original.id, "50", false).await.unwrap()).await;
    let spent = spent_by(&account, &sped_up.id).await;
    assert_eq!(spent.len(), 2);
    assert!(held.iter().all(|coin| spent.contains(coin)));

    let cancel = replacement(&sped_up.id, "60", true).await.unwrap();
    let prepared = prepared_transfer(&account, &cancel.id).await;
    assert_eq!(prepared.inputs.len(), 2);
    assert_eq!(prepared.outputs, [(own, 130_000 - prepared.fee)]);
    account.ledger.lock().unwrap().refuses = false;
    let cancelled = sign_and_broadcast(&account, cancel).await;
    let replaced = TransactionFailure::Replaced {
        transaction_hash: cancelled.transaction_hash.unwrap(),
    };
    for send in [&original, &sped_up] {
        let record = account.service.history_record(&send.id).await.unwrap();
        assert_eq!(record.unwrap().failure_reason.as_ref(), Some(&replaced));
    }
}

/// A child the wallet built to speed up its own pending send, spending
/// that send's change, is evicted by a replacement of the send: its fee is
/// paid again though the indexer does not list it yet, and once the
/// replacement is accepted the send's record is marked replaced and the
/// child's failed for its parent's replacement, each naming the
/// replacement.
#[tokio::test]
async fn a_replacement_pays_for_and_marks_the_wallets_own_child() {
    use crate::store::persistence_models::TransactionFailure;
    use crate::store::wallet_domain::TransactionStatus;
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    let own = crate::send::account_utxo::source_script(chain, &account.root).unwrap();
    let coin = account.transaction(1, (P2PKH.to_vec(), 1), (own.clone(), 100_000), 6);
    account
        .ledger
        .lock()
        .unwrap()
        .outputs
        .insert(account.root.clone(), vec![coin]);
    let mut request = account.request(chain, 60_000);
    request.fee_rate_svb = Some("2".into());
    let original =
        sign_and_broadcast(&account, account.service.build_send(request).await.unwrap()).await;
    let hash = original.transaction_hash.clone().unwrap();
    let replaced = prepared_transfer(&account, &original.id).await;
    let change = replaced.outputs[1].1;
    account
        .ledger
        .lock()
        .unwrap()
        .outputs
        .insert(account.root.clone(), vec![(hash.clone(), 1, change)]);
    let child = account
        .service
        .build_bitcoin_child_pays_for_parent("w".into(), hash.clone(), 1, "20".into())
        .await
        .unwrap();
    let child = sign_and_broadcast(&account, child).await;
    let child_fee = prepared_transfer(&account, &child.id).await.fee;

    let vsize = crate::send::bitcoin::estimate_vsize(
        [own.as_slice()],
        replaced.outputs.iter().map(|(script, _)| script.len()),
    )
    .unwrap();
    let minimum = replaced.fee + child_fee + vsize;
    let refused = account
        .service
        .build_bitcoin_replacement(original.id.clone(), "10".into(), false)
        .await
        .unwrap_err();
    assert!(
        refused
            .to_string()
            .contains(&format!("at least {} sat/vB", minimum.div_ceil(vsize))),
        "{refused}"
    );
    let built = account
        .service
        .build_bitcoin_replacement(original.id.clone(), "60".into(), false)
        .await
        .unwrap();
    let replacement = sign_and_broadcast(&account, built).await;
    let transaction_hash = replacement.transaction_hash.clone().unwrap();
    for (id, failure) in [
        (
            &original.id,
            TransactionFailure::Replaced {
                transaction_hash: transaction_hash.clone(),
            },
        ),
        (
            &child.id,
            TransactionFailure::AncestorReplaced { transaction_hash },
        ),
    ] {
        let record = account.service.history_record(id).await.unwrap().unwrap();
        assert_eq!(record.status, TransactionStatus::Failed, "{id}");
        assert_eq!(record.failure_reason, Some(failure), "{id}");
    }
    assert!(
        account
            .service
            .history_record(&replacement.id)
            .await
            .unwrap()
            .is_some_and(|record| record.status == TransactionStatus::Pending)
    );
}

/// The wallet's own pending Bitcoin send is replaced from what Spectra
/// signed: sped up to the same recipient, adding a confirmed coin when its
/// change cannot pay; then cancelled, everything back to the wallet. Each
/// replacement takes over the replaced one's coins and marks its record
/// replaced. A cancel is never sped up, a rate under BIP-125's floor is
/// refused, and a confirmed send is not replaced.
#[tokio::test]
async fn a_pending_bitcoin_send_is_sped_up_then_cancelled() {
    use crate::send::stages::WalletOperation;
    use crate::store::persistence_models::TransactionFailure;
    use crate::store::wallet_domain::{TransactionKind, TransactionStatus};
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    account.fund(&account.root, 1, 100_000);
    account.fund(&account.receive.0, 2, 30_000);
    let script =
        |address: &str| crate::send::account_utxo::recipient_script(chain, address).unwrap();
    let own = crate::send::account_utxo::source_script(chain, &account.root).unwrap();
    let mut request = account.request(chain, 95_000);
    request.fee_rate_svb = Some("2".into());
    let to = request.to_address.clone();
    let built = account.service.build_send(request).await.unwrap();
    let original = sign_and_broadcast(&account, built).await;
    let replaceable = account.service.replaceable_sends().await.unwrap();
    assert_eq!(replaceable.len(), 1);
    assert_eq!(replaceable[0].transaction_id, original.id);
    assert!(replaceable[0].can_speed_up);
    assert!(
        replaceable[0]
            .fee_rate
            .as_deref()
            .is_some_and(|rate| rate.starts_with('2'))
    );

    let refused = account
        .service
        .build_bitcoin_replacement(original.id.clone(), "2".into(), false)
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("sat/vB"), "{refused}");
    let built = account
        .service
        .build_bitcoin_replacement(original.id.clone(), "50".into(), false)
        .await
        .unwrap();
    let stored = account
        .service
        .load_send_artifact(built.id.clone())
        .await
        .unwrap();
    let PreparedPayload::AccountTransfer(prepared) = &stored.prepared else {
        panic!("not an account transfer")
    };
    assert_eq!(prepared.inputs.len(), 2);
    assert_eq!(prepared.outputs[0], (script(&to), 95_000));
    assert_eq!(prepared.outputs[1].0, own);
    assert_eq!(
        prepared.outputs[0].1 + prepared.outputs[1].1 + prepared.fee,
        130_000
    );
    let vsize = crate::send::bitcoin::estimate_vsize(
        prepared
            .inputs
            .iter()
            .map(|input| input.utxo.script_pubkey.as_slice()),
        prepared.outputs.iter().map(|(script, _)| script.len()),
    )
    .unwrap();
    assert_eq!(prepared.fee, vsize * 50);
    assert_eq!(
        stored.view.operation,
        Some(WalletOperation::ReplaceTransaction {
            replaced: original.transaction_hash.clone().unwrap(),
            cancel: false,
            asset: None,
        })
    );
    let sped_up = sign_and_broadcast(&account, built).await;
    let record = account
        .service
        .history_record(&original.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.status, TransactionStatus::Failed);
    assert_eq!(
        record.failure_reason,
        Some(TransactionFailure::Replaced {
            transaction_hash: sped_up.transaction_hash.clone().unwrap()
        })
    );
    let replaceable = account.service.replaceable_sends().await.unwrap();
    assert_eq!(replaceable.len(), 1);
    assert_eq!(replaceable[0].transaction_id, sped_up.id);
    assert!(
        account
            .service
            .build_bitcoin_replacement(original.id.clone(), "90".into(), true)
            .await
            .is_err()
    );

    let built = account
        .service
        .build_bitcoin_replacement(sped_up.id.clone(), "60".into(), true)
        .await
        .unwrap();
    let stored = account
        .service
        .load_send_artifact(built.id.clone())
        .await
        .unwrap();
    let PreparedPayload::AccountTransfer(prepared) = &stored.prepared else {
        panic!("not an account transfer")
    };
    assert_eq!(prepared.inputs.len(), 2);
    assert_eq!(prepared.outputs, [(own.clone(), 130_000 - prepared.fee)]);
    assert_eq!(built.recipient, account.root);
    let cancelled = sign_and_broadcast(&account, built).await;
    let record = account
        .service
        .history_record(&cancelled.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.kind, TransactionKind::CancelSend);
    assert_eq!(
        account
            .service
            .history_record(&sped_up.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TransactionStatus::Failed
    );
    let replaceable = account.service.replaceable_sends().await.unwrap();
    assert_eq!(replaceable.len(), 1);
    assert!(!replaceable[0].can_speed_up);

    let refused = account
        .service
        .build_bitcoin_replacement(cancelled.id.clone(), "70".into(), false)
        .await
        .unwrap_err();
    assert!(
        refused.to_string().contains("only be cancelled again"),
        "{refused}"
    );
    account
        .ledger
        .lock()
        .unwrap()
        .transactions
        .get_mut(cancelled.transaction_hash.as_deref().unwrap())
        .unwrap()
        .1 = 1;
    let refused = account
        .service
        .build_bitcoin_replacement(cancelled.id, "80".into(), true)
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("confirmed"), "{refused}");
}

/// What a replacement evicts is read from the evicted transactions' own
/// bytes: a child of the replaced send's recipient, which the indexer
/// states pays 10 sat over 400 units, is weighed by its bytes and its fee
/// read from the outputs its inputs spend, one of them another
/// transaction's; one the indexer lists spending the replaced send that
/// does not spend it is refused.
#[tokio::test]
async fn a_replacement_weighs_what_it_evicts_by_their_bytes() {
    use super::super::fee_bump::{Evicted, replacement_minimum_fee};
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    account.fund(&account.root, 1, 100_000);
    let mut request = account.request(chain, 60_000);
    request.fee_rate_svb = Some("2".into());
    let original =
        sign_and_broadcast(&account, account.service.build_send(request).await.unwrap()).await;
    let hash = original.transaction_hash.clone().unwrap();
    let replaced = prepared_transfer(&account, &original.id).await;
    let weight = served_weight(&account, &hash);
    let vsize = crate::send::bitcoin::estimate_vsize(
        replaced
            .inputs
            .iter()
            .map(|input| input.utxo.script_pubkey.as_slice()),
        replaced.outputs.iter().map(|(script, _)| script.len()),
    )
    .unwrap();
    let (funding, _, _) = account.transaction(7, (P2PKH.to_vec(), 1), (P2PKH.to_vec(), 30_000), 6);
    account.spender(&[(hash.clone(), 0), (funding.clone(), 1)], 8_000, 828);
    {
        let mut ledger = account.ledger.lock().unwrap();
        let listed = ledger.spenders.last_mut().unwrap();
        (listed.2, listed.3) = (10, 400);
    }
    let minimum = replacement_minimum_fee(
        &Evicted::alone(replaced.fee, weight).with(8_000, 828, &[0]),
        vsize,
    );
    assert!(
        minimum
            > replacement_minimum_fee(
                &Evicted::alone(replaced.fee, weight).with(10, 400, &[0]),
                vsize
            )
    );
    let build = |rate: u64| {
        account
            .service
            .build_bitcoin_replacement(original.id.clone(), rate.to_string(), false)
    };
    let refused = build(minimum.div_ceil(vsize) - 1).await.unwrap_err();
    assert!(
        refused
            .to_string()
            .contains(&format!("at least {} sat/vB", minimum.div_ceil(vsize))),
        "{refused}"
    );
    let built = build(minimum.div_ceil(vsize)).await.unwrap();
    assert!(prepared_transfer(&account, &built.id).await.fee >= minimum);

    account.spender(&[(funding, 1)], 100, 400);
    account
        .ledger
        .lock()
        .unwrap()
        .spenders
        .last_mut()
        .unwrap()
        .1 = (hash, 1);
    let refused = build(200).await.unwrap_err();
    assert!(
        refused.to_string().contains("does not spend it"),
        "{refused}"
    );
}

/// A pending send of the wallet's, `original`; a child the wallet built to
/// speed it up, spending its change, which marks nothing failed; and a
/// speed-up replacing the send, which a node accepted: the send failed for
/// it and the child for its parent's replacement.
async fn a_replaced_send(
    account: &Account,
) -> (
    crate::send::stages::SendArtifact,
    crate::send::stages::SendArtifact,
    crate::send::stages::SendArtifact,
) {
    use crate::store::persistence_models::TransactionFailure;
    use crate::store::wallet_domain::TransactionStatus;
    let chain = account.chain;
    let own = crate::send::account_utxo::source_script(chain, &account.root).unwrap();
    let coin = account.transaction(1, (P2PKH.to_vec(), 1), (own, 100_000), 6);
    account
        .ledger
        .lock()
        .unwrap()
        .outputs
        .insert(account.root.clone(), vec![coin]);
    let mut request = account.request(chain, 60_000);
    request.fee_rate_svb = Some("2".into());
    let original =
        sign_and_broadcast(account, account.service.build_send(request).await.unwrap()).await;
    let hash = original.transaction_hash.clone().unwrap();
    let change = prepared_transfer(account, &original.id).await.outputs[1].1;
    account
        .ledger
        .lock()
        .unwrap()
        .outputs
        .insert(account.root.clone(), vec![(hash.clone(), 1, change)]);
    let child = account
        .service
        .build_bitcoin_child_pays_for_parent("w".into(), hash, 1, "20".into())
        .await
        .unwrap();
    let child = sign_and_broadcast(account, child).await;
    assert!(
        account
            .service
            .settle_replacements(chain, None)
            .await
            .unwrap()
            .is_empty()
    );
    for id in [&original.id, &child.id] {
        assert_eq!(status(account, id).await.0, TransactionStatus::Pending);
    }
    let built = account
        .service
        .build_bitcoin_replacement(original.id.clone(), "60".into(), false)
        .await
        .unwrap();
    let replacement = sign_and_broadcast(account, built).await;
    let by = replacement.transaction_hash.clone().unwrap();
    assert_eq!(
        status(account, &original.id).await,
        (
            TransactionStatus::Failed,
            Some(TransactionFailure::Replaced {
                transaction_hash: by.clone()
            })
        )
    );
    assert_eq!(
        status(account, &child.id).await,
        (
            TransactionStatus::Failed,
            Some(TransactionFailure::AncestorReplaced {
                transaction_hash: by
            })
        )
    );
    assert_eq!(sent(account, &original, &replacement).await, 1);
    (original, child, replacement)
}

/// The status and failure of the record `id`.
async fn status(
    account: &Account,
    id: &str,
) -> (
    crate::store::wallet_domain::TransactionStatus,
    Option<crate::store::persistence_models::TransactionFailure>,
) {
    let record = account.service.history_record(id).await.unwrap().unwrap();
    (record.status, record.failure_reason)
}

/// How many of a send and its replacement history counts as sent: those
/// not failed.
async fn sent(
    account: &Account,
    original: &crate::send::stages::SendArtifact,
    replacement: &crate::send::stages::SendArtifact,
) -> usize {
    let mut count = 0;
    for id in [&original.id, &replacement.id] {
        if status(account, id).await.0 != crate::store::wallet_domain::TransactionStatus::Failed {
            count += 1;
        }
    }
    count
}

/// A replaced send that confirms after all is confirmed, and its
/// replacement, which left the mempools, failed for it: the poll, having
/// read the replacement pending, reads the send it replaced. The child
/// spending the send's change is pending again. Settled, nothing more
/// changes.
#[tokio::test]
async fn a_replaced_send_that_confirms_fails_its_replacement() {
    use crate::store::persistence_models::TransactionFailure;
    use crate::store::wallet_domain::TransactionStatus;
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    let (original, child, replacement) = a_replaced_send(&account).await;
    let hash = original.transaction_hash.clone().unwrap();
    {
        let mut ledger = account.ledger.lock().unwrap();
        ledger.transactions.get_mut(&hash).unwrap().1 = 1;
        ledger
            .gone
            .insert(replacement.transaction_hash.clone().unwrap());
    }
    let due = HashSet::from([replacement.id.clone()]);
    let changes = account
        .service
        .settle_replacements(chain, Some(&due))
        .await
        .unwrap();
    let mut changed: Vec<_> = changes
        .iter()
        .map(|change| (change.id.clone(), change.old_status, change.new_status))
        .collect();
    changed.sort_by(|a, b| a.0.cmp(&b.0));
    let mut expected = vec![
        (
            original.id.clone(),
            TransactionStatus::Failed,
            TransactionStatus::Confirmed,
        ),
        (
            child.id.clone(),
            TransactionStatus::Failed,
            TransactionStatus::Pending,
        ),
        (
            replacement.id.clone(),
            TransactionStatus::Pending,
            TransactionStatus::Failed,
        ),
    ];
    expected.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(changed, expected);
    assert_eq!(
        status(&account, &original.id).await,
        (TransactionStatus::Confirmed, None)
    );
    let record = account
        .service
        .history_record(&original.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.receipt_block_number, Some(1));
    assert_eq!(
        status(&account, &replacement.id).await,
        (
            TransactionStatus::Failed,
            Some(TransactionFailure::Replaced {
                transaction_hash: hash
            })
        )
    );
    assert_eq!(
        status(&account, &child.id).await,
        (TransactionStatus::Pending, None)
    );
    assert_eq!(sent(&account, &original, &replacement).await, 1);
    assert!(
        account
            .service
            .settle_replacements(chain, Some(&due))
            .await
            .unwrap()
            .is_empty()
    );
}

/// A replacement that confirms leaves the send it replaced failed for it,
/// and the child of that send failed for its parent's replacement: a
/// recheck of the send reads it gone and changes nothing.
#[tokio::test]
async fn a_replacement_that_confirms_leaves_the_send_it_replaced_failed() {
    use crate::store::persistence_models::TransactionFailure;
    use crate::store::wallet_domain::TransactionStatus;
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    let (original, child, replacement) = a_replaced_send(&account).await;
    let by = replacement.transaction_hash.clone().unwrap();
    {
        let mut ledger = account.ledger.lock().unwrap();
        ledger.transactions.get_mut(&by).unwrap().1 = 1;
        ledger
            .gone
            .insert(original.transaction_hash.clone().unwrap());
    }
    account
        .service
        .poll_pending_transactions(chain)
        .await
        .unwrap();
    let change = account
        .service
        .recheck_transaction_status(original.id.clone())
        .await
        .unwrap();
    assert!(!change.status_changed);
    assert_eq!(
        status(&account, &replacement.id).await,
        (TransactionStatus::Confirmed, None)
    );
    assert_eq!(
        status(&account, &original.id).await,
        (
            TransactionStatus::Failed,
            Some(TransactionFailure::Replaced {
                transaction_hash: by.clone()
            })
        )
    );
    assert_eq!(
        status(&account, &child.id).await,
        (
            TransactionStatus::Failed,
            Some(TransactionFailure::AncestorReplaced {
                transaction_hash: by
            })
        )
    );
    assert_eq!(sent(&account, &original, &replacement).await, 1);
}

/// While neither a replaced send nor its replacement confirms, the send
/// reads replaced and only the replacement counts as sent: a recheck of
/// the send reads both pending and leaves it so, and so does a history
/// merge from an indexer that lists the send unconfirmed, not having seen
/// the replacement, or confirmed: one indexer's page settles no conflict.
#[tokio::test]
async fn a_replaced_send_reads_replaced_until_its_conflict_confirms() {
    use crate::store::persistence_models::TransactionFailure;
    use crate::store::wallet_domain::TransactionStatus;
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    let (original, child, replacement) = a_replaced_send(&account).await;
    let by = replacement.transaction_hash.clone().unwrap();
    let replaced = (
        TransactionStatus::Failed,
        Some(TransactionFailure::Replaced {
            transaction_hash: by.clone(),
        }),
    );
    let child_replaced = (
        TransactionStatus::Failed,
        Some(TransactionFailure::AncestorReplaced {
            transaction_hash: by,
        }),
    );
    let change = account
        .service
        .recheck_transaction_status(original.id.clone())
        .await
        .unwrap();
    assert!(!change.status_changed);
    assert_eq!(status(&account, &original.id).await, replaced);
    assert_eq!(sent(&account, &original, &replacement).await, 1);

    let stored = account
        .service
        .history_record(&original.id)
        .await
        .unwrap()
        .unwrap();
    let listed = |confirmed: bool| {
        let mut row = serde_json::to_value(&stored).unwrap();
        row["id"] = json!("provider-row");
        row["status"] = json!(if confirmed { "confirmed" } else { "pending" });
        row.as_object_mut().unwrap().remove("failureReason");
        serde_json::from_value::<crate::store::persistence_models::TransactionRecord>(row).unwrap()
    };
    for confirmed in [false, true] {
        account
            .service
            .merge_fetched_history(vec![listed(confirmed)])
            .await
            .unwrap();
        assert!(
            account
                .service
                .settle_replacements(chain, None)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(status(&account, &original.id).await, replaced);
        assert_eq!(status(&account, &child.id).await, child_replaced);
        assert_eq!(
            status(&account, &replacement.id).await,
            (TransactionStatus::Pending, None)
        );
        assert_eq!(sent(&account, &original, &replacement).await, 1);
    }
}

/// What settles a replaced send is all in the store: a service opened
/// again on the same database, after the replaced send confirmed, fails
/// its replacement on a recheck of the replacement.
#[tokio::test]
async fn a_replaced_send_is_settled_after_a_restart() {
    use crate::store::persistence_models::TransactionFailure;
    use crate::store::wallet_domain::TransactionStatus;
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    let (original, child, replacement) = a_replaced_send(&account).await;
    let hash = original.transaction_hash.clone().unwrap();
    {
        let mut ledger = account.ledger.lock().unwrap();
        ledger.transactions.get_mut(&hash).unwrap().1 = 1;
        ledger
            .gone
            .insert(replacement.transaction_hash.clone().unwrap());
    }
    let reopened = WalletService::serving(vec![ChainEndpoints {
        capabilities: EndpointCapability::ALL.to_vec(),
        chain_id: chain,
        endpoints: vec![account.server.uri()],
    }])
    .unwrap();
    reopened.set_secret_store(account.service.secrets().unwrap());
    reopened.opened(account._database.string()).await.unwrap();
    let change = reopened
        .recheck_transaction_status(replacement.id.clone())
        .await
        .unwrap();
    assert_eq!(
        (change.old_status, change.new_status, change.status_changed),
        (TransactionStatus::Pending, TransactionStatus::Failed, true)
    );
    let status = |id: String| {
        let reopened = reopened.clone();
        async move {
            let record = reopened.history_record(&id).await.unwrap().unwrap();
            (record.status, record.failure_reason)
        }
    };
    assert_eq!(
        status(replacement.id.clone()).await,
        (
            TransactionStatus::Failed,
            Some(TransactionFailure::Replaced {
                transaction_hash: hash
            })
        )
    );
    assert_eq!(
        status(original.id.clone()).await,
        (TransactionStatus::Confirmed, None)
    );
    assert_eq!(
        status(child.id.clone()).await,
        (TransactionStatus::Pending, None)
    );
}

/// Which stored sends hold a reservation, one entry for each.
fn holders(account: &Account) -> Vec<String> {
    rusqlite::Connection::open(account._database.string())
        .unwrap()
        .prepare("SELECT artifact_id FROM send_reservations ORDER BY artifact_id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// A pending send of 95,000 from a coin of 100,000, and a speed-up of it,
/// signed, that adds the wallet's coin of 30,000, whose outpoint is last.
async fn a_speed_up_adding_a_coin(
    account: &Account,
) -> (
    crate::send::stages::SendArtifact,
    crate::send::stages::SendArtifact,
    (Txid, u32),
) {
    account.fund(&account.root, 1, 100_000);
    account.fund(&account.receive.0, 2, 30_000);
    let mut request = account.request(account.chain, 95_000);
    request.fee_rate_svb = Some("2".into());
    let original =
        sign_and_broadcast(account, account.service.build_send(request).await.unwrap()).await;
    let spent = prepared_transfer(account, &original.id).await.inputs[0]
        .utxo
        .clone();
    let built = account
        .service
        .build_bitcoin_replacement(original.id.clone(), "50".into(), false)
        .await
        .unwrap();
    let signed = account
        .service
        .sign_send(built.id, built.review_digest, None, None)
        .await
        .unwrap();
    let added = prepared_transfer(account, &signed.id)
        .await
        .inputs
        .iter()
        .map(|input| (input.utxo.txid, input.utxo.vout))
        .find(|outpoint| *outpoint != (spent.txid, spent.vout))
        .unwrap();
    (original, signed, added)
}

/// Have a node accept the signed send `signed`, and serve it unconfirmed.
async fn broadcast_signed(account: &Account, signed: &crate::send::stages::SendArtifact) {
    let hash = signed.transaction_hash.clone().unwrap();
    {
        let mut ledger = account.ledger.lock().unwrap();
        ledger.accepted_hash = hash.clone();
        ledger
            .transactions
            .insert(hash, (signed.signed_payload.clone().unwrap(), 0));
    }
    account
        .service
        .broadcast_send(signed.id.clone(), vec![account.server.uri()])
        .await
        .unwrap();
}

/// A replacement keeps the coin it added while neither it nor the send it
/// replaced is confirmed; once the send is, the coin is free for another
/// send and the send holds what it spent.
#[tokio::test]
async fn a_replacement_that_loses_frees_the_coin_it_added() {
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    let (original, replacement, added) = a_speed_up_adding_a_coin(&account).await;
    broadcast_signed(&account, &replacement).await;
    let due = HashSet::from([replacement.id.clone()]);
    account
        .service
        .settle_replacements(chain, Some(&due))
        .await
        .unwrap();
    assert_eq!(holders(&account), [&*replacement.id, &*replacement.id]);
    let request = || {
        let mut request = account.request(chain, 20_000);
        request.coins = vec![crate::send::CoinOutpoint {
            txid: added.0.to_string(),
            vout: added.1,
        }];
        request
    };
    let early = account.service.build_send(request()).await;
    if let Ok(early) = early {
        assert!(
            account
                .service
                .sign_send(early.id, early.review_digest, None, None)
                .await
                .is_err()
        );
    }

    let hash = original.transaction_hash.clone().unwrap();
    account
        .ledger
        .lock()
        .unwrap()
        .transactions
        .get_mut(&hash)
        .unwrap()
        .1 = 1;
    account
        .service
        .settle_replacements(chain, Some(&due))
        .await
        .unwrap();
    assert_eq!(holders(&account), [&*original.id]);
    let built = account.service.build_send(request()).await.unwrap();
    account
        .service
        .sign_send(built.id, built.review_digest, None, None)
        .await
        .unwrap();
}

/// What a confirmation frees is freed by a pass that starts from the store
/// alone: a replacement confirmed before a crash that kept the conflict
/// from being settled frees the evicted child's coin, and a replacement
/// signed and never broadcast is freed with no record of its own.
#[tokio::test]
async fn a_conflict_confirmed_before_a_crash_frees_what_the_losers_hold() {
    use crate::store::wallet_domain::TransactionStatus;
    let chain = Chain::BitcoinTestnet;
    let confirm = |account: &Account, id: String| {
        let service = account.service.clone();
        async move {
            let mut record = service.history_record(&id).await.unwrap().unwrap();
            record.status = TransactionStatus::Confirmed;
            record.failure_reason = None;
            service.upsert_history_records(vec![record]).await.unwrap();
        }
    };
    let account = Account::new(chain).await;
    let (_, child, replacement) = a_replaced_send(&account).await;
    assert!(holders(&account).contains(&child.id));
    confirm(&account, replacement.id.clone()).await;
    account
        .service
        .settle_replacements(chain, None)
        .await
        .unwrap();
    assert_eq!(holders(&account), [&*replacement.id]);

    let account = Account::new(chain).await;
    let (original, unsent, _) = a_speed_up_adding_a_coin(&account).await;
    account
        .service
        .settle_replacements(chain, None)
        .await
        .unwrap();
    assert_eq!(holders(&account), [&*unsent.id, &*unsent.id]);
    confirm(&account, original.id.clone()).await;
    account
        .service
        .settle_replacements(chain, None)
        .await
        .unwrap();
    assert_eq!(holders(&account), [&*original.id]);
}

/// One endpoint's word that a replaced send confirmed settles nothing where
/// the network has two: its replacement stays pending and keeps its coins
/// until the other says so too.
#[tokio::test]
async fn two_endpoints_confirm_a_replaced_send() {
    use crate::store::wallet_domain::TransactionStatus;
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    let (original, _, replacement) = a_replaced_send(&account).await;
    let hash = original.transaction_hash.clone().unwrap();
    let other = Arc::new(Mutex::new(Ledger {
        transactions: account.ledger.lock().unwrap().transactions.clone(),
        ..Default::default()
    }));
    let reads = other.clone();
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(move |request: &Request| {
            indexer_response(chain, &mut reads.lock().unwrap(), request)
        })
        .mount(&server)
        .await;
    let service = WalletService::serving(vec![ChainEndpoints {
        capabilities: EndpointCapability::ALL.to_vec(),
        chain_id: chain,
        endpoints: vec![account.server.uri(), server.uri()],
    }])
    .unwrap();
    service.set_secret_store(account.service.secrets().unwrap());
    service.opened(account._database.string()).await.unwrap();
    let confirm = |ledger: &Mutex<Ledger>| {
        ledger
            .lock()
            .unwrap()
            .transactions
            .get_mut(&hash)
            .unwrap()
            .1 = 1;
    };
    let due = HashSet::from([replacement.id.clone()]);
    confirm(&account.ledger);
    assert!(
        service
            .settle_replacements(chain, Some(&due))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(holders(&account).contains(&replacement.id));
    confirm(&other);
    service
        .settle_replacements(chain, Some(&due))
        .await
        .unwrap();
    assert_eq!(
        status(&account, &original.id).await,
        (TransactionStatus::Confirmed, None)
    );
    assert_eq!(
        status(&account, &replacement.id).await.0,
        TransactionStatus::Failed
    );
}

/// A send another took the place of is not submitted again, by a
/// rebroadcast or as a signed send, and keeps its reason; one failed
/// otherwise that a node takes again is pending, with none.
#[tokio::test]
async fn a_replaced_send_is_not_rebroadcast() {
    use crate::store::persistence_models::TransactionFailure;
    use crate::store::wallet_domain::TransactionStatus;
    let account = Account::new(Chain::BitcoinTestnet).await;
    let (original, child, replacement) = a_replaced_send(&account).await;
    let submitted = account.ledger.lock().unwrap().submitted.len();
    for id in [&original.id, &child.id] {
        let before = status(&account, id).await;
        let record = account.service.transaction(id.clone()).await.unwrap();
        assert!(
            record
                .unwrap()
                .actions
                .rebroadcast_unavailable_reason
                .is_some()
        );
        for refused in [
            account
                .service
                .rebroadcast_transaction(id.clone())
                .await
                .unwrap_err(),
            account
                .service
                .broadcast_send(id.clone(), vec![account.server.uri()])
                .await
                .unwrap_err(),
        ] {
            assert!(refused.to_string().contains("place"), "{refused}");
        }
        assert_eq!(status(&account, id).await, before);
    }
    assert_eq!(account.ledger.lock().unwrap().submitted.len(), submitted);

    let mut record = account
        .service
        .history_record(&replacement.id)
        .await
        .unwrap()
        .unwrap();
    record.status = TransactionStatus::Failed;
    record.failure_reason = Some(TransactionFailure::Reported {
        message: "dropped".into(),
    });
    account
        .service
        .upsert_history_records(vec![record])
        .await
        .unwrap();
    account
        .service
        .rebroadcast_transaction(replacement.id.clone())
        .await
        .unwrap();
    assert_eq!(
        status(&account, &replacement.id).await,
        (TransactionStatus::Pending, None)
    );
}

/// A spender one of two servers lists does not raise what a replacement
/// pays, whichever answers first; where it is the only server, it does.
#[tokio::test]
async fn one_server_of_two_cannot_raise_what_a_replacement_pays() {
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    account.fund(&account.root, 1, 100_000);
    let mut request = account.request(chain, 60_000);
    request.fee_rate_svb = Some("2".into());
    let original =
        sign_and_broadcast(&account, account.service.build_send(request).await.unwrap()).await;
    let honest = {
        let ledger = account.ledger.lock().unwrap();
        Arc::new(Mutex::new(Ledger {
            transactions: ledger.transactions.clone(),
            outputs: ledger.outputs.clone(),
            ..Default::default()
        }))
    };
    let hash = original.transaction_hash.clone().unwrap();
    account.spender(&[(hash, 0)], 30_000, 440);
    // The honest server answers last, so the other's answer is never passed
    // over for being late.
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(move |request: &Request| {
            indexer_response(chain, &mut honest.lock().unwrap(), request)
                .set_delay(std::time::Duration::from_millis(100))
        })
        .mount(&server)
        .await;
    let service = WalletService::serving(vec![ChainEndpoints {
        capabilities: EndpointCapability::ALL.to_vec(),
        chain_id: chain,
        endpoints: vec![account.server.uri(), server.uri()],
    }])
    .unwrap();
    service.set_secret_store(account.service.secrets().unwrap());
    service.opened(account._database.string()).await.unwrap();
    for (service, builds) in [(&account.service, false), (&service, true)] {
        let built = service
            .build_bitcoin_replacement(original.id.clone(), "10".into(), false)
            .await;
        assert_eq!(built.is_ok(), builds, "{built:?}");
    }
}

/// A transaction the indexer made up, spending the replaced send beside an
/// output that exists nowhere, raises only the rate a replacement asks for:
/// one at a lower rate is not built, one already reviewed is not signed,
/// and what is signed once it is gone pays the fee reviewed. One of more
/// inputs than are read is refused before any of them is.
#[tokio::test]
async fn an_invented_spender_cannot_raise_the_fee_signed() {
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    account.fund(&account.root, 1, 100_000);
    let mut request = account.request(chain, 60_000);
    request.fee_rate_svb = Some("2".into());
    let original =
        sign_and_broadcast(&account, account.service.build_send(request).await.unwrap()).await;
    let hash = original.transaction_hash.clone().unwrap();
    let build = || {
        account
            .service
            .build_bitcoin_replacement(original.id.clone(), "10".into(), false)
    };
    let built = build().await.unwrap();
    let reviewed = prepared_transfer(&account, &built.id).await;
    let sign = || {
        account
            .service
            .sign_send(built.id.clone(), built.review_digest.clone(), None, None)
    };
    let (invented, _, _) =
        account.transaction(9, (P2PKH.to_vec(), 1), (P2PKH.to_vec(), 500_000_000), 0);
    account.spender(&[(hash.clone(), 0), (invented, 1)], 400_000_000, 828);
    assert!(build().await.is_err());
    let refused = sign().await.unwrap_err();
    assert!(
        refused.to_string().contains("Network fee changed"),
        "{refused}"
    );

    let many = bitcoin::Transaction {
        version: bitcoin::transaction::Version::TWO,
        lock_time: bitcoin::absolute::LockTime::ZERO,
        input: std::iter::once(hash.parse().unwrap())
            .chain((0..501u16).map(|serial| {
                use bitcoin::hashes::Hash as _;
                let mut id = [7; 32];
                id[..2].copy_from_slice(&serial.to_le_bytes());
                bitcoin::Txid::from_byte_array(id)
            }))
            .map(|txid| bitcoin::TxIn {
                previous_output: bitcoin::OutPoint { txid, vout: 0 },
                ..Default::default()
            })
            .collect(),
        output: vec![bitcoin::TxOut {
            value: bitcoin::Amount::from_sat(1),
            script_pubkey: bitcoin::ScriptBuf::from_bytes(P2PKH.to_vec()),
        }],
    };
    {
        let mut ledger = account.ledger.lock().unwrap();
        let id = many.compute_txid().to_string();
        ledger.spenders = vec![(id.clone(), (hash, 0), 1, 400, false)];
        ledger
            .transactions
            .insert(id, (bitcoin::consensus::encode::serialize_hex(&many), 0));
    }
    let refused = build().await.unwrap_err();
    assert!(refused.to_string().contains("more than 500"), "{refused}");

    account.ledger.lock().unwrap().spenders.clear();
    let signed = sign().await.unwrap();
    let tx: bitcoin::Transaction =
        bitcoin::consensus::encode::deserialize_hex(&signed.signed_payload.unwrap()).unwrap();
    let spent: u64 = reviewed.inputs.iter().map(|input| input.utxo.value).sum();
    let paid: u64 = tx.output.iter().map(|output| output.value.to_sat()).sum();
    assert_eq!(spent - paid, reviewed.fee);
}

/// The signed weight of the transaction the indexer serves as `hash`.
fn served_weight(account: &Account, hash: &str) -> u64 {
    let ledger = account.ledger.lock().unwrap();
    bitcoin::consensus::encode::deserialize_hex::<bitcoin::Transaction>(
        &ledger.transactions[hash].0,
    )
    .unwrap()
    .weight()
    .to_wu()
}

/// A send without change, whose coin left less than a change output's fee
/// over its own and paid that as fee, is sped up by a replacement priced as
/// built: its coin cannot pay more, so a confirmed coin joins it, with
/// change, the rate over that transaction's size paying BIP-125's floor.
#[tokio::test]
async fn a_send_without_change_is_sped_up_with_another_coin() {
    use super::super::fee_bump::{Evicted, replacement_minimum_fee};
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    account.fund(&account.root, 1, 100_000);
    let own = crate::send::account_utxo::source_script(chain, &account.root).unwrap();
    // At 2 sat/vB one P2WPKH coin pays 220 without change and 282 with it:
    // 281 left builds no change output and is the fee.
    let mut request = account.request(chain, 100_000 - 281);
    request.fee_rate_svb = Some("2".into());
    let recipient =
        crate::send::account_utxo::recipient_script(chain, &request.to_address).unwrap();
    let built = account.service.build_send(request).await.unwrap();
    let replaced = prepared_transfer(&account, &built.id).await;
    assert_eq!(replaced.outputs, [(recipient.clone(), 99_719)]);
    assert_eq!(replaced.fee, 281);
    let original = sign_and_broadcast(&account, built).await;
    let weight = served_weight(&account, original.transaction_hash.as_deref().unwrap());
    account.fund(&account.receive.0, 2, 50_000);
    let built = account
        .service
        .build_bitcoin_replacement(original.id.clone(), "5".into(), false)
        .await
        .unwrap();
    let prepared = prepared_transfer(&account, &built.id).await;
    assert_eq!(prepared.inputs.len(), 2);
    let vsize =
        crate::send::bitcoin::estimate_vsize([own.as_slice(); 2], [recipient.len(), own.len()])
            .unwrap();
    assert_eq!(prepared.fee, 5 * vsize);
    assert_eq!(
        prepared.outputs,
        [(recipient, 99_719), (own, 150_000 - 99_719 - prepared.fee)]
    );
    assert!(prepared.fee >= replacement_minimum_fee(&Evicted::alone(281, weight), vsize));
}

/// A speed-up whose change the higher rate leaves below the dust threshold
/// with its output's fee has no change output: its coin pays everything it
/// left as fee, held to BIP-125's floor over the size without change. Where
/// what it evicts asks more than that coin pays, another joins it, and the
/// rate a refusal states is the least at which the two pay it.
#[tokio::test]
async fn a_speed_up_drops_change_its_rate_leaves_too_small() {
    use super::super::fee_bump::{Evicted, replacement_minimum_fee};
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    account.fund(&account.root, 1, 100_000);
    let own = crate::send::account_utxo::source_script(chain, &account.root).unwrap();
    // At 2 sat/vB, 900 left pays 282 for the transaction with change, and
    // 618 is change.
    let mut request = account.request(chain, 99_100);
    request.fee_rate_svb = Some("2".into());
    let recipient =
        crate::send::account_utxo::recipient_script(chain, &request.to_address).unwrap();
    let built = account.service.build_send(request).await.unwrap();
    let replaced = prepared_transfer(&account, &built.id).await;
    assert_eq!(
        replaced.outputs,
        [(recipient.clone(), 99_100), (own.clone(), 618)]
    );
    let original = sign_and_broadcast(&account, built).await;
    let hash = original.transaction_hash.clone().unwrap();
    let weight = served_weight(&account, &hash);
    account.fund(&account.receive.0, 2, 50_000);
    let build = |rate: u64| {
        account
            .service
            .build_bitcoin_replacement(original.id.clone(), rate.to_string(), false)
    };
    // At 7 sat/vB a change output's fee, 987, is more than the 900 left,
    // which pays the 770 of the transaction without one, and the rest.
    let bare = crate::send::bitcoin::estimate_vsize([own.as_slice()], [recipient.len()]).unwrap();
    let built = build(7).await.unwrap();
    let prepared = prepared_transfer(&account, &built.id).await;
    assert_eq!(prepared.inputs.len(), 1);
    assert_eq!(prepared.outputs, [(recipient.clone(), 99_100)]);
    assert_eq!(prepared.fee, 900);
    assert!(7 * bare <= 900 && 900 < 7 * (bare + 31));
    assert!(900 >= replacement_minimum_fee(&Evicted::alone(282, weight), bare));

    // A transaction spending the replaced one, paying 2,000 over 440 units,
    // asks more than the coin's 900 pays: both coins are spent, with
    // change, and 12 sat/vB is the least rate whose fee over them pays
    // what is evicted (the coin alone, without change, would ask 22).
    account.spender(&[(hash, 0)], 2_000, 440);
    let evicted = Evicted::alone(282, weight).with(2_000, 440, &[0]);
    assert!(900 < replacement_minimum_fee(&evicted, bare));
    let both =
        crate::send::bitcoin::estimate_vsize([own.as_slice(); 2], [recipient.len(), own.len()])
            .unwrap();
    let rate = replacement_minimum_fee(&evicted, both).div_ceil(both);
    assert_eq!(
        (rate, replacement_minimum_fee(&evicted, bare).div_ceil(bare)),
        (12, 22)
    );
    let refused = build(7).await.unwrap_err();
    assert!(
        refused
            .to_string()
            .contains(&format!("at least {rate} sat/vB")),
        "{refused}"
    );
    assert!(build(rate - 1).await.is_err());
    let built = build(rate).await.unwrap();
    let prepared = prepared_transfer(&account, &built.id).await;
    assert_eq!(prepared.inputs.len(), 2);
    assert_eq!(prepared.fee, rate * both);
    assert!(prepared.fee >= replacement_minimum_fee(&evicted, both));
}

/// A pending transaction paying the wallet is sped up by a child spending
/// its output back to the wallet at a fee that brings the two to the rate
/// asked, the parent's fee read from what its inputs spend. A parent that
/// already pays the rate, an output carrying an inscription or a rune, and
/// a parent spending another unconfirmed transaction are refused.
#[tokio::test]
async fn a_pending_payment_to_the_wallet_is_sped_up_by_its_child() {
    use crate::send::stages::WalletOperation;
    use crate::store::wallet_domain::TransactionKind;
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    let payer =
        crate::send::account_utxo::recipient_script(chain, &account.context.derive(9).unwrap().0)
            .unwrap();
    let receive = crate::send::account_utxo::source_script(chain, &account.receive.0).unwrap();
    let own = crate::send::account_utxo::source_script(chain, &account.root).unwrap();
    let (funding, _, _) = account.transaction(3, (P2PKH.to_vec(), 1), (payer.clone(), 60_000), 6);
    let parent = bitcoin::Transaction {
        version: bitcoin::transaction::Version::TWO,
        lock_time: bitcoin::absolute::LockTime::ZERO,
        input: vec![bitcoin::TxIn {
            previous_output: bitcoin::OutPoint {
                txid: funding.parse().unwrap(),
                vout: 1,
            },
            sequence: bitcoin::Sequence::ENABLE_RBF_NO_LOCKTIME,
            witness: bitcoin::Witness::from_slice(&[vec![1u8; 72], vec![2u8; 33]]),
            ..Default::default()
        }],
        output: [(receive.clone(), 50_000), (payer, 9_000)]
            .into_iter()
            .map(|(script, value)| bitcoin::TxOut {
                value: bitcoin::Amount::from_sat(value),
                script_pubkey: bitcoin::ScriptBuf::from_bytes(script),
            })
            .collect(),
    };
    let parent_txid = parent.compute_txid().to_string();
    let parent_vsize = parent.vsize() as u64;
    {
        let mut ledger = account.ledger.lock().unwrap();
        ledger.transactions.insert(
            parent_txid.clone(),
            (bitcoin::consensus::encode::serialize_hex(&parent), 0),
        );
        ledger.outputs.insert(
            account.receive.0.clone(),
            vec![(parent_txid.clone(), 0, 50_000)],
        );
    }
    let build = |rate: &str| {
        account.service.build_bitcoin_child_pays_for_parent(
            "w".into(),
            parent_txid.clone(),
            0,
            rate.into(),
        )
    };
    let refused = build("5").await.unwrap_err();
    assert!(refused.to_string().contains("already pays"), "{refused}");
    let built = build("20").await.unwrap();
    let stored = account
        .service
        .load_send_artifact(built.id.clone())
        .await
        .unwrap();
    let PreparedPayload::AccountTransfer(prepared) = &stored.prepared else {
        panic!("not an account transfer")
    };
    let vsize = crate::send::bitcoin::estimate_vsize([receive.as_slice()], [own.len()]).unwrap();
    assert_eq!(prepared.fee, (parent_vsize + vsize) * 20 - 1_000);
    assert_eq!(prepared.outputs, [(own, 50_000 - prepared.fee)]);
    let Some(WalletOperation::ChildPaysForParent {
        parent,
        vout: 0,
        package_fee_rate,
    }) = &stored.view.operation
    else {
        panic!("not a child")
    };
    assert_eq!(
        (parent.as_str(), package_fee_rate.as_str()),
        (parent_txid.as_str(), "20")
    );
    let child = sign_and_broadcast(&account, built).await;
    let record = account
        .service
        .history_record(&child.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.kind, TransactionKind::SpeedUp);

    // It is cancelled, and its cancel in turn, though the payment it spends
    // is unconfirmed: it was when the child was built.
    let cancel = |id: &str| account.service.build_send_cancel(id.to_string());
    let cancelled = sign_and_broadcast(&account, cancel(&child.id).await.unwrap()).await;
    cancel(&cancelled.id).await.unwrap();

    account.ledger.lock().unwrap().outputs.insert(
        account.receive.0.clone(),
        vec![(parent_txid.clone(), 0, 50_000)],
    );
    account
        .ledger
        .lock()
        .unwrap()
        .inscribed
        .insert((parent_txid.clone(), 0));
    let refused = build("20").await.unwrap_err();
    assert!(refused.to_string().contains("inscription"), "{refused}");
    account.ledger.lock().unwrap().inscribed.clear();
    account
        .ledger
        .lock()
        .unwrap()
        .transactions
        .get_mut(&funding)
        .unwrap()
        .1 = 0;
    let refused = build("20").await.unwrap_err();
    assert!(
        refused.to_string().contains("another unconfirmed"),
        "{refused}"
    );
}

/// The child of a pending payment is built only where the payment can carry
/// no inscription and no rune, though the Ordinals indexer lists it plain:
/// its parent reveals no inscription, has no runestone and was served with
/// its witness, and what the parent spends is stated plain in a block the
/// indexer has indexed. What the indexer states is read again at signing.
#[tokio::test]
async fn a_child_spends_only_a_payment_that_can_carry_no_asset() {
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    let receive = crate::send::account_utxo::source_script(chain, &account.receive.0).unwrap();
    let (funding, _, _) = account.transaction(3, (P2PKH.to_vec(), 1), (P2PKH.to_vec(), 60_000), 6);
    let spent = (funding.clone(), 1);
    // Each parent pays the wallet 50,000 of the same 60,000.
    let pay = |witness: &[Vec<u8>], extra: Option<Vec<u8>>| {
        let parent = bitcoin::Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn {
                previous_output: bitcoin::OutPoint {
                    txid: funding.parse().unwrap(),
                    vout: 1,
                },
                witness: bitcoin::Witness::from_slice(witness),
                ..Default::default()
            }],
            output: [
                (receive.clone(), 50_000),
                (extra.unwrap_or(P2PKH.to_vec()), 9_000),
            ]
            .into_iter()
            .map(|(script, value)| bitcoin::TxOut {
                value: bitcoin::Amount::from_sat(value),
                script_pubkey: bitcoin::ScriptBuf::from_bytes(script),
            })
            .collect(),
        };
        let txid = parent.compute_txid().to_string();
        let mut ledger = account.ledger.lock().unwrap();
        ledger.transactions.insert(
            txid.clone(),
            (bitcoin::consensus::encode::serialize_hex(&parent), 0),
        );
        ledger
            .outputs
            .insert(account.receive.0.clone(), vec![(txid.clone(), 0, 50_000)]);
        txid
    };
    let build = |txid: String| {
        account
            .service
            .build_bitcoin_child_pays_for_parent("w".into(), txid, 0, "20".into())
    };
    let signature = vec![1u8; 64];
    // OP_FALSE OP_IF "ord" OP_ENDIF, then its control block.
    let reveal = vec![0x00, 0x63, 0x03, b'o', b'r', b'd', 0x68];
    for (witness, extra) in [
        (vec![signature.clone(), reveal, vec![0xc0; 33]], None),
        (vec![signature.clone()], Some(vec![0x6a, 0x5d, 0x01, 0x00])),
        (Vec::new(), None),
    ] {
        let refused = build(pay(&witness, extra)).await.unwrap_err().to_string();
        assert!(refused.contains("may create an inscription"), "{refused}");
    }
    let plain = pay(&[signature], None);
    let built = build(plain.clone()).await.unwrap();
    let sign = || {
        account
            .service
            .sign_send(built.id.clone(), built.review_digest.clone(), None, None)
    };
    type Change = fn(&mut Ledger, (String, u32));
    for change in [
        (|ledger, _| ledger.lagging = true) as Change,
        |ledger, spent| ledger.unindexed = Some(spent),
        |ledger, spent| {
            ledger
                .inscriptions
                .push((format!("{}i0", "cc".repeat(32)), 1, spent))
        },
        |ledger, spent| {
            ledger.inscribed.insert(spent);
        },
        |ledger, spent| {
            ledger.runes.insert(spent, vec![("840000:1".into(), 5)]);
        },
    ] {
        change(&mut account.ledger.lock().unwrap(), spent.clone());
        for refused in [build(plain.clone()).await.err(), sign().await.err()] {
            let refused = refused.unwrap().to_string();
            assert!(refused.contains("does not list as plain"), "{refused}");
        }
        let mut ledger = account.ledger.lock().unwrap();
        ledger.lagging = false;
        ledger.unindexed = None;
        ledger.inscriptions.clear();
        ledger.inscribed.clear();
        ledger.runes.clear();
    }
    sign().await.unwrap();
}

/// A txid does not commit to witnesses, so one of two servers can serve a
/// payment that reveals an inscription as one that does not: its child takes
/// a witness both serve, whichever answers first.
#[tokio::test]
async fn one_server_of_two_cannot_hide_what_a_payment_reveals() {
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    let receive = crate::send::account_utxo::source_script(chain, &account.receive.0).unwrap();
    let (funding, _, _) = account.transaction(3, (P2PKH.to_vec(), 1), (P2PKH.to_vec(), 60_000), 6);
    let parent = |witness: &[Vec<u8>]| bitcoin::Transaction {
        version: bitcoin::transaction::Version::TWO,
        lock_time: bitcoin::absolute::LockTime::ZERO,
        input: vec![bitcoin::TxIn {
            previous_output: bitcoin::OutPoint {
                txid: funding.parse().unwrap(),
                vout: 1,
            },
            witness: bitcoin::Witness::from_slice(witness),
            ..Default::default()
        }],
        output: vec![bitcoin::TxOut {
            value: bitcoin::Amount::from_sat(59_000),
            script_pubkey: bitcoin::ScriptBuf::from_bytes(receive.clone()),
        }],
    };
    let signature = vec![1u8; 64];
    let reveal = vec![0x00, 0x63, 0x03, b'o', b'r', b'd', 0x68];
    let plain = parent(std::slice::from_ref(&signature));
    let revealing = parent(&[signature, reveal, vec![0xc0; 33]]);
    let txid = plain.compute_txid().to_string();
    assert_eq!(revealing.compute_txid().to_string(), txid);
    let serve = |ledger: &Mutex<Ledger>, parent: &bitcoin::Transaction| {
        ledger.lock().unwrap().transactions.insert(
            txid.clone(),
            (bitcoin::consensus::encode::serialize_hex(parent), 0),
        );
    };
    serve(&account.ledger, &plain);
    let honest = {
        let mut ledger = account.ledger.lock().unwrap();
        ledger
            .outputs
            .insert(account.receive.0.clone(), vec![(txid.clone(), 0, 59_000)]);
        Arc::new(Mutex::new(Ledger {
            transactions: ledger.transactions.clone(),
            outputs: ledger.outputs.clone(),
            ..Default::default()
        }))
    };
    serve(&honest, &revealing);
    let reads = honest.clone();
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(move |request: &Request| {
            indexer_response(chain, &mut reads.lock().unwrap(), request)
                .set_delay(std::time::Duration::from_millis(100))
        })
        .mount(&server)
        .await;
    let service = WalletService::serving(vec![ChainEndpoints {
        capabilities: EndpointCapability::ALL.to_vec(),
        chain_id: chain,
        endpoints: vec![account.server.uri(), server.uri()],
    }])
    .unwrap();
    service.set_secret_store(account.service.secrets().unwrap());
    service.opened(account._database.string()).await.unwrap();
    let build =
        || service.build_bitcoin_child_pays_for_parent("w".into(), txid.clone(), 0, "20".into());
    let refused = build().await.unwrap_err().to_string();
    assert!(refused.contains("servers disagree"), "{refused}");

    serve(&honest, &plain);
    let built = build().await.unwrap();
    serve(&honest, &revealing);
    let refused = service
        .sign_send(built.id.clone(), built.review_digest.clone(), None, None)
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("servers disagree"), "{refused}");
}

/// A send to a silent payment address reviews a pending output and signs
/// the Taproot key its inputs derive; a speed-up over the same inputs pays
/// the same key. The address is a send's on its own network only.
#[tokio::test]
async fn a_silent_payment_is_signed_to_the_key_its_inputs_derive() {
    use bech32::primitives::iter::{ByteIterExt, Fe32IterExt};
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    account.fund(&account.root, 1, 100_000);
    // BIP-352's first recipient, on a test network.
    let keys = crate::send::silent_payment::parse(
        Chain::Bitcoin,
        "sp1qqgste7k9hx0qftg6qmwlkqtwuy6cycyavzmzj85c6qdfhjdpdjtdgqjuexzk6murw56suy3e0rd2cgqvycxttddwsvgxe2usfpxumr70xc9pkqwv",
    )
    .unwrap();
    let mut payload = keys.scan.serialize().to_vec();
    payload.extend(keys.spend.serialize());
    let address: String = payload
        .iter()
        .copied()
        .bytes_to_fes()
        .with_checksum::<bech32::Bech32m>(&bech32::Hrp::parse("tsp").unwrap())
        .with_witness_version(bech32::Fe32::Q)
        .chars()
        .collect();
    assert!(crate::send::flow::is_valid_send_address(
        chain,
        address.clone()
    ));
    assert!(!crate::send::flow::is_valid_send_address(
        Chain::Bitcoin,
        address.clone()
    ));
    assert!(!crate::validation::address::validate_address(chain, &address).is_valid);

    let mut request = account.request(chain, 60_000);
    request.to_address = address.clone();
    request.fee_rate_svb = Some("2".into());
    let built = account.service.build_send(request).await.unwrap();
    let PreparedAccountTransfer {
        outputs,
        silent_payments,
        ..
    } = match account
        .service
        .load_send_artifact(built.id.clone())
        .await
        .unwrap()
        .prepared
    {
        PreparedPayload::AccountTransfer(prepared) => prepared,
        _ => panic!("not an account transfer"),
    };
    assert_eq!(
        outputs[0],
        (crate::send::silent_payment::PENDING_OUTPUT.to_vec(), 60_000)
    );
    assert_eq!(
        silent_payments,
        [crate::send::account_utxo::SilentPaymentOutput {
            output: 0,
            address: address.clone(),
        }]
    );
    let signed_outputs = |artifact: &crate::send::stages::SendArtifact| {
        let raw = artifact.signed_payload.clone().unwrap();
        let tx: bitcoin::Transaction =
            bitcoin::consensus::deserialize(&hex::decode(raw).unwrap()).unwrap();
        tx.output
    };
    let original = sign_and_broadcast(&account, built).await;
    let paid = signed_outputs(&original)[0].clone();
    assert!(paid.script_pubkey.is_p2tr());
    assert_ne!(
        paid.script_pubkey.as_bytes(),
        crate::send::silent_payment::PENDING_OUTPUT
    );
    assert_eq!(paid.value.to_sat(), 60_000);

    let built = account
        .service
        .build_bitcoin_replacement(original.id.clone(), "20".into(), false)
        .await
        .unwrap();
    let replacement = sign_and_broadcast(&account, built).await;
    let outputs = signed_outputs(&replacement);
    assert_eq!(outputs[0], paid);
    assert!(outputs.len() == 2);
}

/// Fractal's list of an address's outputs leaves out inscribed ones, so an
/// address that holds an inscription and nothing else lists none, and its
/// inscription is still an NFT of the wallet.
#[tokio::test]
async fn a_fractal_address_holding_only_an_inscription_lists_it() {
    let account = Account::new(Chain::FractalBitcoin).await;
    // As in the catalog, UniSat alone lists its outputs.
    {
        let mut records = account.service.built_in_endpoints.write();
        let served = records.iter().cloned().map(|mut record| {
            if record.api == EndpointApi::UnisatOpenApi {
                record.capabilities.push(EndpointCapability::Utxo);
            } else {
                record
                    .capabilities
                    .retain(|c| *c != EndpointCapability::Utxo);
            }
            record
        });
        let served = served.collect();
        *records = Arc::new(served);
    }
    let inscribed = (format!("{:064x}", 2), 0u32);
    let id = format!("{}i0", inscribed.0);
    {
        let mut ledger = account.ledger.lock().unwrap();
        ledger.outputs.insert(
            account.receive.0.clone(),
            vec![(inscribed.0.clone(), 0, 546)],
        );
        ledger.inscriptions.push((id.clone(), 77, inscribed));
    }
    let nfts = account.service.wallet_nfts("w".into()).await.unwrap();
    assert!(nfts.complete);
    let held: Vec<_> = nfts
        .nfts
        .iter()
        .map(|nft| (nft.contract.as_str(), nft.token_id.as_str()))
        .collect();
    assert_eq!(held, [(id.as_str(), "77")]);
}

/// An inscription's send spends the output holding it first and pays all
/// of it to the recipient first, so the inscribed satoshi lands there; the
/// fee comes from plain coins. An output holding another inscription or a
/// rune is refused, at build and again at signing, and the send is not
/// replaced.
#[tokio::test]
async fn an_inscription_is_sent_whole_to_its_recipient_first() {
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    account.fund(&account.root, 1, 100_000);
    let coin = account.coin(&account.receive.0, 2, 0, 546);
    let inscribed = (coin.0.clone(), 0u32);
    let id = format!("{}i0", inscribed.0);
    {
        let mut ledger = account.ledger.lock().unwrap();
        ledger.outputs.insert(account.receive.0.clone(), vec![coin]);
        ledger
            .inscriptions
            .push((id.clone(), 77, inscribed.clone()));
    }
    let nfts = account.service.wallet_nfts("w".into()).await.unwrap();
    assert!(nfts.complete);
    assert_eq!(
        nfts.nfts,
        [crate::service::wallet_nfts::WalletNft {
            standard: crate::registry::NftStandard::Ordinals,
            contract: id.clone(),
            token_id: "77".into(),
            quantity: "1".into(),
            collection: String::new(),
            symbol: "NFT".into(),
            name: None,
        }]
    );

    let recipient = account.context.derive(9).unwrap().0;
    let build = |quantity: &str| {
        account.service.build_nft_transfer(
            "w".into(),
            id.clone(),
            "77".into(),
            quantity.into(),
            recipient.clone(),
        )
    };
    let refused = build("2").await.unwrap_err();
    assert!(refused.to_string().contains("one at a time"), "{refused}");
    // A second inscription in the same output would go with the first.
    account.ledger.lock().unwrap().inscriptions.push((
        format!("{}i1", inscribed.0),
        78,
        inscribed.clone(),
    ));
    let refused = build("1").await.unwrap_err();
    assert!(refused.to_string().contains("2 inscriptions"), "{refused}");
    account.ledger.lock().unwrap().inscriptions.pop();
    account
        .ledger
        .lock()
        .unwrap()
        .runes
        .insert(inscribed.clone(), vec![("1:0".into(), 1)]);
    let refused = build("1").await.unwrap_err();
    assert!(refused.to_string().contains("runes"), "{refused}");
    account.ledger.lock().unwrap().runes.clear();

    let built = build("1").await.unwrap();
    assert_eq!(built.asset, id);
    assert_eq!(built.amount, "1");
    let terms = built.review.transfer_terms.clone().unwrap();
    assert_eq!(terms.carried_native.as_deref(), Some("0.00000546"));
    let stored = account
        .service
        .load_send_artifact(built.id.clone())
        .await
        .unwrap();
    let PreparedPayload::AccountTransfer(prepared) = &stored.prepared else {
        panic!("not an account transfer")
    };
    let recipient_script = crate::send::account_utxo::source_script(chain, &recipient).unwrap();
    assert_eq!(
        (
            prepared.inputs[0].utxo.txid.to_string(),
            prepared.inputs[0].utxo.vout
        ),
        inscribed
    );
    assert_eq!(prepared.inputs.len(), 2);
    assert_eq!(prepared.outputs[0], (recipient_script.clone(), 546));
    let change = crate::send::account_utxo::source_script(chain, &account.root).unwrap();
    assert_eq!(prepared.outputs[1].0, change);
    assert_eq!(
        546 + 100_000,
        prepared.outputs.iter().map(|(_, value)| value).sum::<u64>() + prepared.fee
    );
    assert_eq!(
        built.review.network_fee.as_ref().unwrap().amount,
        crate::amount::decimal::from_units(u128::from(prepared.fee), 8)
    );

    // A rune that reached the output after review is refused at signing.
    account
        .ledger
        .lock()
        .unwrap()
        .runes
        .insert(inscribed.clone(), vec![("1:0".into(), 1)]);
    let refused = account
        .service
        .sign_send(built.id.clone(), built.review_digest.clone(), None, None)
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("runes"), "{refused}");
    account.ledger.lock().unwrap().runes.clear();

    let sent = sign_and_broadcast(&account, built).await;
    let tx: bitcoin::Transaction = bitcoin::consensus::deserialize(
        &hex::decode(sent.signed_payload.clone().unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(tx.input[0].previous_output.txid.to_string(), inscribed.0);
    assert_eq!(tx.output[0].value.to_sat(), 546);
    assert_eq!(tx.output[0].script_pubkey.as_bytes(), recipient_script);
    let record = account
        .service
        .history_record(&sent.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        record.deployment_id.as_deref(),
        Some(
            crate::catalog::tokens::nft_deployment_id(
                chain,
                crate::registry::NftStandard::Ordinals,
                &id,
                "77"
            )
            .as_str()
        )
    );
    assert_eq!(
        (record.amount.as_str(), record.asset_display_name.as_str()),
        ("1", "#77")
    );
    let refused = account
        .service
        .build_bitcoin_replacement(sent.id.clone(), "20".into(), false)
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("sped up"), "{refused}");

    // Its cancel, and a cancel of that, return the inscribed coin whole to
    // the script it was at, the fee paid by the plain coin alone.
    let at = crate::send::account_utxo::source_script(chain, &account.receive.0).unwrap();
    let spent = spent_by(&account, &sent.id).await;
    let mut cancelled = (sent, prepared.fee);
    for _ in 0..2 {
        let built = account
            .service
            .build_send_cancel(cancelled.0.id.clone())
            .await
            .unwrap();
        assert_eq!(spent_by(&account, &built.id).await, spent);
        let cancel = prepared_transfer(&account, &built.id).await;
        assert!(cancel.fee > cancelled.1);
        assert_eq!(
            cancel.outputs,
            [(at.clone(), 546), (change.clone(), 100_000 - cancel.fee)]
        );
        cancelled = (sign_and_broadcast(&account, built).await, cancel.fee);
    }
}

/// A wallet's runes and BRC-20 tokens are the sum over its addresses. A
/// rune is sent from the outputs holding it, largest first and never one
/// that holds an inscription too: its runestone moves the amount to the
/// recipient's output and every other rune those outputs hold back to the
/// wallet's, each output the network's least; the fee is the wallet's
/// plain coins'. A send of a rune is not sped up; its cancel has no
/// runestone, and its first output, which ord gives every rune of the
/// inputs, is the wallet's.
#[tokio::test]
async fn a_rune_is_sent_by_its_runestone_and_the_rest_comes_back() {
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    account.fund(&account.root, 1, 100_000);
    let rune = "840000:3";
    let outpoint = |n: u8, vout: u32| {
        let (txid, ..) = account.coin(&account.receive.0, n, vout, 330);
        (txid, vout)
    };
    let (large, small, inscribed) = (outpoint(0xa, 0), outpoint(0xb, 1), outpoint(0xc, 0));
    {
        let mut ledger = account.ledger.lock().unwrap();
        ledger.outputs.insert(
            account.receive.0.clone(),
            [&large, &small, &inscribed]
                .map(|(txid, vout)| (txid.clone(), *vout, 330))
                .to_vec(),
        );
        ledger
            .runes
            .insert(large.clone(), vec![(rune.into(), 700), ("2:5".into(), 9)]);
        ledger.runes.insert(small.clone(), vec![(rune.into(), 500)]);
        ledger
            .runes
            .insert(inscribed.clone(), vec![(rune.into(), 10_000)]);
        ledger
            .inscriptions
            .push((format!("{}i0", inscribed.0), 5, inscribed.clone()));
        ledger
            .brc20
            .push((account.receive.0.clone(), "ORDI".into(), 5 * 10u128.pow(18)));
    }

    let held = account
        .service
        .wallet_held_tokens("w".into())
        .await
        .unwrap();
    let listed: Vec<_> = held
        .iter()
        .map(|token| {
            (
                token.contract.as_str(),
                token.standard,
                token.balance.as_str(),
            )
        })
        .collect();
    use crate::registry::TokenStandard::{Brc20, Rune};
    assert_eq!(
        listed,
        [
            ("2:5", Some(Rune), "0.09"),
            (rune, Some(Rune), "112"),
            ("ordi", Some(Brc20), "5"),
        ]
    );

    let recipient = account.context.derive(9).unwrap().0;
    let request = |amount: &str| SendExecutionRequest {
        contract_address: Some(rune.into()),
        amount_str: amount.into(),
        ..account.request(chain, 0)
    };
    // The inscribed output's 100 are not the wallet's to send.
    let refused = account
        .service
        .build_send(request("12.01"))
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("nsufficient"), "{refused}");
    let refused = account
        .service
        .build_send(SendExecutionRequest {
            memo: Some(crate::send::payment_memo::PaymentMemo {
                kind: crate::registry::PaymentMemoKind::MemoText,
                value: "hi".into(),
            }),
            ..request("1")
        })
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("sent alone"), "{refused}");
    let refused = account
        .service
        .build_send(SendExecutionRequest {
            contract_address: Some("ordi".into()),
            ..request("1")
        })
        .await
        .unwrap_err();
    assert!(
        refused.to_string().contains("Sending BRC-20 tokens"),
        "{refused}"
    );

    // Two places are the indexer's word: an etching of five refuses them.
    account.ledger.lock().unwrap().etched = Some(5);
    let refused = account
        .service
        .build_send(request("7.5"))
        .await
        .unwrap_err();
    assert!(
        refused.to_string().contains("servers disagree"),
        "{refused}"
    );
    account.ledger.lock().unwrap().etched = None;

    // 7.5 takes the larger output, then the smaller.
    let built = account.service.build_send(request("7.5")).await.unwrap();
    assert_eq!((built.asset.as_str(), built.amount.as_str()), (rune, "7.5"));
    let terms = built.review.transfer_terms.clone().unwrap();
    assert_eq!(
        (terms.debited.as_str(), terms.carried_native.as_deref()),
        ("7.5", Some("0.00000294"))
    );
    assert_eq!(built.review.total, None);
    let stored = account
        .service
        .load_send_artifact(built.id.clone())
        .await
        .unwrap();
    let PreparedPayload::AccountTransfer(prepared) = &stored.prepared else {
        panic!("not an account transfer")
    };
    let spent: Vec<_> = prepared
        .inputs
        .iter()
        .map(|input| (input.utxo.txid.to_string(), input.utxo.vout))
        .collect();
    assert_eq!(spent[..2], [large.clone(), small.clone()]);
    assert_eq!(spent.len(), 3, "and a plain coin for the fee");
    let own = crate::send::account_utxo::source_script(chain, &account.root).unwrap();
    let runestone = crate::send::runes::transfer_runestone(
        crate::send::runes::RuneId::parse(rune).unwrap(),
        750,
        0,
        1,
    );
    assert_eq!(
        prepared.outputs[..3],
        [
            (
                crate::send::account_utxo::source_script(chain, &recipient).unwrap(),
                294
            ),
            (own.clone(), 294),
            (runestone.clone(), 0),
        ]
    );
    assert!(matches!(&prepared.outputs[3..], [(script, _)] if *script == own));
    assert_eq!(
        330 * 2 + 100_000,
        prepared.outputs.iter().map(|(_, value)| value).sum::<u64>() + prepared.fee
    );

    // An inscription the indexer lists on a spent output since the review
    // refuses the signature.
    account
        .ledger
        .lock()
        .unwrap()
        .inscriptions
        .push((format!("{}i0", small.0), 6, small.clone()));
    let refused = account
        .service
        .sign_send(built.id.clone(), built.review_digest.clone(), None, None)
        .await
        .unwrap_err();
    assert!(
        refused.to_string().contains("carries an inscription"),
        "{refused}"
    );
    account.ledger.lock().unwrap().inscriptions.pop();

    // Nor is a rune spent from a block the indexer has not indexed.
    account.ledger.lock().unwrap().unindexed = Some(large.clone());
    let refused = account
        .service
        .build_send(request("7.5"))
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("nsufficient"), "{refused}");
    account.ledger.lock().unwrap().unindexed = None;

    let sent = sign_and_broadcast(&account, built).await;
    let tx: bitcoin::Transaction = bitcoin::consensus::deserialize(
        &hex::decode(sent.signed_payload.clone().unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(tx.output[2].script_pubkey.as_bytes(), runestone);
    let record = account
        .service
        .history_record(&sent.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        record.deployment_id,
        crate::catalog::tokens::protocol_deployment_id(chain, Rune, rune)
    );
    let refused = account
        .service
        .build_bitcoin_replacement(sent.id.clone(), "20".into(), false)
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("sped up"), "{refused}");

    let built = account
        .service
        .build_send_cancel(sent.id.clone())
        .await
        .unwrap();
    assert_eq!(built.recipient, account.root);
    let cancel = prepared_transfer(&account, &built.id).await;
    assert_eq!(
        cancel.outputs,
        [
            (own.clone(), 294),
            (own.clone(), 2 * 330 - 294 + 100_000 - cancel.fee)
        ]
    );
    sign_and_broadcast(&account, built).await;
}

/// The wallet's pending send on each network of Bitcoin's family is
/// cancelled by spending every coin it spends back to the wallet, which
/// settles it as replaced. Where nodes replace by fee, its inputs signal
/// for that and the cancel pays its fee and their relay fee; where they
/// keep the first transaction they saw, one is neither built nor signed
/// while the indexer lists the send. Kaspa's is submitted as a replacement,
/// which its nodes do not take otherwise.
#[tokio::test]
async fn a_pending_send_is_cancelled_as_its_nodes_allow() {
    use crate::registry::UtxoReplacement;
    use crate::store::wallet_domain::TransactionStatus;
    let networks = account_networks()
        .chain([(Chain::Litecoin, 1), (Chain::Peercoin, 1)])
        .filter(|(chain, _)| !chain.is_testnet())
        .filter_map(|(chain, scale)| Some((chain, scale, chain.utxo_replacement()?)));
    for (chain, scale, replacement) in networks {
        let account = Account::new(chain).await;
        account.fund(&account.root, 1, 900_000 * scale);
        let coins = account.ledger.lock().unwrap().outputs.clone();
        let request = account.request(chain, 600_000 * scale);
        let original =
            sign_and_broadcast(&account, account.service.build_send(request).await.unwrap()).await;
        let hash = original.transaction_hash.clone().unwrap();
        let listed = account.service.replaceable_sends().await.unwrap();
        assert_eq!(listed.len(), 1, "{chain}");
        let rated = chain == Chain::Bitcoin;
        assert_eq!(
            (listed[0].can_speed_up, listed[0].core_priced),
            (rated, !rated),
            "{chain}"
        );

        let cancel = || account.service.build_send_cancel(original.id.clone());
        let first_seen = replacement == UtxoReplacement::FirstSeen;
        if first_seen {
            let refused = cancel().await.unwrap_err().to_string();
            assert!(refused.contains("keep the first"), "{chain}: {refused}");
            // The nodes drop it, and its coin is unspent again.
            let mut ledger = account.ledger.lock().unwrap();
            ledger.gone.insert(hash.clone());
            ledger.outputs = coins;
        } else if replacement == UtxoReplacement::AsReplacement {
            // Its indexer lists a coin until a block spends it.
            account.ledger.lock().unwrap().outputs = coins;
        }
        let built = cancel().await.unwrap();
        let own = crate::send::account_utxo::source_script(chain, &account.root).unwrap();
        let paid = |stored: &crate::send::stages::StoredSend| match &stored.prepared {
            PreparedPayload::AccountTransfer(p) => (p.outputs.clone(), p.fee),
            PreparedPayload::Litecoin(p) | PreparedPayload::Peercoin(p) => {
                (vec![(p.recipient_script.clone(), p.amount)], p.fee)
            }
            _ => panic!("{chain}: not a spend of coins"),
        };
        let load = |id: &str| account.service.load_send_artifact(id.to_string());
        let (_, replaced_fee) = paid(&load(&original.id).await.unwrap());
        let (outputs, fee) = paid(&load(&built.id).await.unwrap());
        assert_eq!(outputs, [(own, 900_000 * scale - fee)], "{chain}");

        if first_seen {
            // A node that lists it again keeps its cancel out.
            account.ledger.lock().unwrap().gone.remove(&hash);
            let (id, digest) = (built.id.clone(), built.review_digest.clone());
            let refused = account.service.sign_send(id, digest, None, None).await;
            let refused = refused.unwrap_err().to_string();
            assert!(refused.contains("keep the first"), "{chain}: {refused}");
            account.ledger.lock().unwrap().gone.insert(hash.clone());
        }
        let signed = sign_and_broadcast(&account, built).await;
        if let UtxoReplacement::ByFee { relay_per_kvb } = replacement {
            let read = |send: &crate::send::stages::SendArtifact| -> bitcoin::Transaction {
                let raw = send.signed_payload.as_deref().unwrap();
                bitcoin::consensus::encode::deserialize_hex(raw).unwrap()
            };
            let signals = read(&original);
            assert!(signals.input.iter().all(|i| i.sequence.is_rbf()), "{chain}");
            let vsize = read(&signed).vsize() as u64;
            assert!(
                (fee - replaced_fee) * 1_000 >= relay_per_kvb * vsize,
                "{chain}: {fee} over {replaced_fee}"
            );
        }
        if replacement == UtxoReplacement::AsReplacement {
            let requests = account.server.received_requests().await.unwrap();
            let submitted: Vec<_> = requests
                .iter()
                .filter(|request| request.url.path() == "/transactions")
                .map(|request| request.url.query())
                .collect();
            assert_eq!(submitted, [None, Some("replaceByFee=true")], "{chain}");
        }
        assert_eq!(
            status(&account, &original.id).await,
            (
                TransactionStatus::Failed,
                Some(
                    crate::store::persistence_models::TransactionFailure::Replaced {
                        transaction_hash: signed.transaction_hash.unwrap()
                    }
                )
            ),
            "{chain}"
        );
    }
}

/// A send is not replaced while a coin it spends, confirmed when it was
/// built, is unconfirmed again after a reorganization: neither sped up nor
/// cancelled, nor is a replacement built before that signed. Confirmed
/// again, it is.
#[tokio::test]
async fn a_send_whose_coin_a_reorganization_unconfirmed_is_not_replaced() {
    for (chain, scale) in [(Chain::Bitcoin, 1), (Chain::Dogecoin, 100)] {
        let account = Account::new(chain).await;
        let own = crate::send::account_utxo::source_script(chain, &account.root).unwrap();
        let coin = account.transaction(1, (P2PKH.to_vec(), 1), (own, 900_000 * scale), 6);
        let confirm = |confirmations| {
            let mut ledger = account.ledger.lock().unwrap();
            ledger.transactions.get_mut(&coin.0).unwrap().1 = confirmations;
        };
        let held = vec![coin.clone()];
        account
            .ledger
            .lock()
            .unwrap()
            .outputs
            .insert(account.root.clone(), held);
        let request = account.request(chain, 600_000 * scale);
        let original =
            sign_and_broadcast(&account, account.service.build_send(request).await.unwrap()).await;
        let cancel = || account.service.build_send_cancel(original.id.clone());
        let built = cancel().await.unwrap();

        confirm(0);
        let mut refusals = vec![
            cancel().await.unwrap_err(),
            sign_only(&account, built.clone()).await.unwrap_err(),
        ];
        if chain == Chain::Bitcoin {
            let sped_up =
                account
                    .service
                    .build_bitcoin_replacement(original.id.clone(), "50".into(), false);
            refusals.push(sped_up.await.unwrap_err());
        }
        for refused in refusals {
            assert!(
                refused.to_string().contains("no longer confirmed"),
                "{chain}: {refused}"
            );
        }

        confirm(6);
        sign_and_broadcast(&account, built).await;
    }
}

/// A rune is not sent from an address whose inscribed coins the Ordinals
/// indexer lists only in part: a coin holding the rune and an inscription
/// the indexer lists past where it pages would be spent as a plain holder
/// of the rune, its inscription going with it. Listed whole, the rune is
/// sent from the coins that hold no inscription.
#[tokio::test]
async fn a_rune_is_not_sent_where_the_inscribed_coins_are_listed_in_part() {
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    account.fund(&account.root, 1, 100_000);
    let rune = "840000:3";
    let outpoint = |n: u64| (format!("{n:064x}"), 0u32);
    let plain = (account.coin(&account.receive.0, 0xa, 0, 546).0, 0u32);
    let inscribed = outpoint(0xb);
    // More inscribed coins than the indexer pages, the one holding the
    // rune listed last.
    let others: Vec<_> = (0..600).map(|n| outpoint(0x1000 + n)).collect();
    {
        let mut ledger = account.ledger.lock().unwrap();
        let held = [&plain]
            .into_iter()
            .chain(&others)
            .chain([&inscribed])
            .map(|(txid, vout)| (txid.clone(), *vout, 546))
            .collect();
        ledger.outputs.insert(account.receive.0.clone(), held);
        ledger.runes.insert(plain.clone(), vec![(rune.into(), 700)]);
        ledger
            .runes
            .insert(inscribed.clone(), vec![(rune.into(), 10_000)]);
        for (number, at) in others.iter().chain([&inscribed]).enumerate() {
            ledger
                .inscriptions
                .push((format!("{}i0", at.0), number as i64, at.clone()));
        }
    }
    let request = SendExecutionRequest {
        contract_address: Some(rune.into()),
        amount_str: "5".into(),
        ..account.request(chain, 0)
    };
    let refused = account
        .service
        .build_send(request.clone())
        .await
        .unwrap_err();
    let SpectraBridgeError::Failure { reason } = refused else {
        panic!("{refused:?}")
    };
    assert_eq!(
        (reason.template.as_str(), reason.args),
        (
            "The Ordinals indexer lists more inscribed coins at %@ than it pages, so a coin there holding this rune may carry an inscription, which would go with it.",
            vec![account.receive.0.clone()]
        )
    );
    assert!(account.service.list_sends().await.unwrap().is_empty());

    // Listed whole: the inscribed coin is passed over, though it holds more.
    {
        let mut ledger = account.ledger.lock().unwrap();
        let held = ledger.outputs.get_mut(&account.receive.0).unwrap();
        held.retain(|(txid, vout, _)| !others.contains(&(txid.clone(), *vout)));
        ledger.inscriptions.retain(|(_, _, at)| *at == inscribed);
    }
    let built = account.service.build_send(request).await.unwrap();
    let PreparedPayload::AccountTransfer(prepared) = account
        .service
        .load_send_artifact(built.id)
        .await
        .unwrap()
        .prepared
    else {
        panic!("not an account transfer")
    };
    let spent: Vec<_> = prepared
        .inputs
        .iter()
        .map(|input| (input.utxo.txid.to_string(), input.utxo.vout))
        .collect();
    assert_eq!(spent[0], plain);
    assert!(!spent.contains(&inscribed), "{spent:?}");
}

/// A dapp's call to the wallet, `{id, method, params}`, from one page.
async fn dapp_call(account: &Account, method: &str, params: Value) -> crate::service::DappReply {
    account
        .service
        .dapp_request(
            "w".into(),
            "https://dapp.example".into(),
            json!({"id": 1, "method": method, "params": params}).to_string(),
        )
        .await
}

fn dapp_answer(reply: crate::service::DappReply) -> Value {
    match reply {
        crate::service::DappReply::Answer { json } => serde_json::from_str(&json).unwrap(),
        other => panic!("not an answer: {other:?}"),
    }
}

/// Approve what `method` asks, as its approval reviewed it.
async fn dapp_approve(
    account: &Account,
    method: &str,
    params: Value,
) -> Result<(crate::service::DappApprovalRequest, Value), SpectraBridgeError> {
    let crate::service::DappReply::Approval { approval } =
        dapp_call(account, method, params.clone()).await
    else {
        panic!("{method} asks no approval");
    };
    let answer = account
        .service
        .approve_dapp_request(
            "w".into(),
            "https://dapp.example".into(),
            json!({"id": 1, "method": method, "params": params}).to_string(),
            approval.digest,
            None,
        )
        .await?;
    let answer: Value = serde_json::from_str(&answer).unwrap();
    Ok((approval.request, answer["result"].clone()))
}

#[tokio::test]
async fn a_bitcoin_dapp_has_the_wallet_sign_only_its_own_plain_coins() {
    use bitcoin::psbt::Psbt;
    let account = Account::new(Chain::Bitcoin).await;
    let root_script =
        crate::send::account_utxo::source_script(Chain::Bitcoin, &account.root).unwrap();
    let foreign = P2PKH.to_vec();
    let payee = account.context.derive(9).unwrap().0;
    let payee_script = crate::send::account_utxo::source_script(Chain::Bitcoin, &payee).unwrap();
    let own = account.transaction(1, (P2PKH.to_vec(), 1), (root_script.clone(), 80_000), 6);
    let inscribed = account.transaction(2, (P2PKH.to_vec(), 1), (root_script.clone(), 546), 6);
    let theirs = account.transaction(3, (P2PKH.to_vec(), 1), (foreign.clone(), 50_000), 6);
    {
        let mut ledger = account.ledger.lock().unwrap();
        ledger
            .outputs
            .insert(account.root.clone(), vec![own.clone(), inscribed.clone()]);
        ledger.outputs.insert("theirs".into(), vec![theirs.clone()]);
        ledger.inscribed.insert((inscribed.0.clone(), 1));
        ledger
            .inscriptions
            .push((format!("{}i0", inscribed.0), 7, (inscribed.0.clone(), 1)));
    }
    let outpoint = |(txid, vout, _): &(String, u32, u64)| bitcoin::OutPoint {
        txid: txid.parse().unwrap(),
        vout: *vout,
    };
    let psbt = |spent: &[&(String, u32, u64)], outputs: &[(&[u8], u64)]| {
        let tx = bitcoin::Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: spent
                .iter()
                .map(|spent| bitcoin::TxIn {
                    previous_output: outpoint(spent),
                    sequence: bitcoin::Sequence::ENABLE_RBF_NO_LOCKTIME,
                    ..Default::default()
                })
                .collect(),
            output: outputs
                .iter()
                .map(|(script, value)| bitcoin::TxOut {
                    value: bitcoin::Amount::from_sat(*value),
                    script_pubkey: bitcoin::ScriptBuf::from_bytes(script.to_vec()),
                })
                .collect(),
        };
        crate::send::psbt::encode(&Psbt::from_unsigned_tx(tx).unwrap())
    };
    let error_code = |answer: Value| answer["error"]["code"].as_i64().unwrap();

    // Nothing is read before the page connects.
    assert_eq!(
        error_code(dapp_answer(
            dapp_call(&account, "getAccounts", json!([])).await
        )),
        -32002
    );
    let (request, accounts) = dapp_approve(&account, "connect", json!([])).await.unwrap();
    assert_eq!(request, crate::service::DappApprovalRequest::Connect);
    assert_eq!(accounts[0]["address"], account.root);
    assert_eq!(accounts[0]["addressType"], "p2wpkh");
    assert_eq!(accounts[0]["publicKey"].as_str().unwrap().len(), 66);
    let listed = dapp_answer(dapp_call(&account, "getInscriptions", json!([])).await);
    assert_eq!(listed["result"][0]["inscriptionNumber"], 7);
    assert_eq!(listed["result"][0]["txid"], inscribed.0);

    // A spend beside another wallet's input: the wallet signs its own.
    let shared = psbt(
        &[&own, &theirs],
        &[(&payee_script, 100_000), (&root_script, 29_000)],
    );
    let (request, signed) = dapp_approve(&account, "signPsbt", json!([shared, null, false, false]))
        .await
        .unwrap();
    let crate::service::DappApprovalRequest::SignPsbt { review } = request else {
        panic!("not a PSBT review");
    };
    assert_eq!(
        (
            review.signed_inputs,
            review.unsigned_inputs,
            review.coin_change.as_str(),
            review.fee.as_str()
        ),
        (1, 1, "-0.00051", "0.00001")
    );
    assert_eq!(review.outputs.len(), 1);
    assert_eq!(review.outputs[0].address.as_deref(), Some(payee.as_str()));
    assert!(!review.finalizes && !review.broadcasts && !review.anyone_can_pay);
    let signed = crate::send::psbt::decode(signed["psbt"].as_str().unwrap()).unwrap();
    assert_eq!(signed.inputs[0].partial_sigs.len(), 1);
    assert!(signed.inputs[1].partial_sigs.is_empty());
    let refusal = |reply: crate::service::DappReply| {
        dapp_answer(reply)["error"]["info"]
            .as_str()
            .unwrap()
            .to_string()
    };
    // Not broadcast while another input is unsigned; another's input is not
    // the wallet's to sign; nor is an inscribed coin.
    assert!(
        refusal(dapp_call(&account, "signPsbt", json!([shared, null, true, true])).await)
            .contains("does not sign")
    );
    assert!(
        refusal(dapp_call(&account, "signPsbt", json!([shared, [1], false, false])).await)
            .contains("not this wallet's")
    );
    let inscription = psbt(&[&inscribed, &own], &[(&payee_script, 80_000)]);
    assert!(
        refusal(
            dapp_call(
                &account,
                "signPsbt",
                json!([inscription, null, false, false])
            )
            .await
        )
        .contains("does not list as plain")
    );
    // Declined, the page hears the user rejected it.
    let declined: Value = serde_json::from_str(&crate::service::decline_dapp_request(
        json!({"id": 4, "method": "signPsbt", "params": [shared]}).to_string(),
    ))
    .unwrap();
    assert_eq!(error_code(declined), -32000);

    // The wallet's own spend, finalized and broadcast.
    let alone = psbt(&[&own], &[(&payee_script, 79_000)]);
    let hex = {
        let mut ledger = account.ledger.lock().unwrap();
        ledger.accepted_hash = "ab".repeat(32);
        ledger.submitted.clear();
        ledger.accepted_hash.clone()
    };
    let (_, sent) = dapp_approve(&account, "signPsbt", json!([alone, null, true, true]))
        .await
        .unwrap();
    assert_eq!(sent["txid"], hex);
    let submitted = account.ledger.lock().unwrap().submitted.clone();
    let tx: bitcoin::Transaction =
        bitcoin::consensus::encode::deserialize_hex(&submitted[0]).unwrap();
    assert_eq!(tx.input[0].witness.len(), 2);
    // The reviewed PSBT, changed after its approval, is refused.
    let crate::service::DappReply::Approval { approval } =
        dapp_call(&account, "signPsbt", json!([alone, null, false, false])).await
    else {
        panic!("no approval");
    };
    let changed = psbt(&[&own], &[(&payee_script, 70_000)]);
    assert!(
        account
            .service
            .approve_dapp_request(
                "w".into(),
                "https://dapp.example".into(),
                json!({"id": 1, "method": "signPsbt", "params": [changed, null, false, false]})
                    .to_string(),
                approval.digest,
                None,
            )
            .await
            .unwrap_err()
            .to_string()
            .contains("changed since it was reviewed")
    );

    // A message, from the wallet's address, in the scheme it signs.
    let (request, signed) = dapp_approve(
        &account,
        "signMessage",
        json!([account.root, "Spectra dapp", null]),
    )
    .await
    .unwrap();
    assert!(matches!(
        request,
        crate::service::DappApprovalRequest::SignMessage { .. }
    ));
    assert_eq!(signed["protocol"], "BIP322");
    assert!(crate::send::message::verify_message(
        Chain::Bitcoin,
        account.root.clone(),
        "Spectra dapp".into(),
        signed["signature"].as_str().unwrap().into(),
    ));
    assert!(
        refusal(dapp_call(&account, "signMessage", json!([account.root, "x", "ECDSA"])).await)
            .contains("BIP-322 alone")
    );
    assert!(
        refusal(dapp_call(&account, "signMessage", json!([payee, "x", null])).await)
            .contains("not this wallet's")
    );
}

/// A marketplace's listing sells a coin to whoever holds its signature, so
/// the approval names everything the Ordinals indexer lists on the coin, and
/// one whose content is not known, or that carries nothing, is not listed.
#[tokio::test]
async fn a_bitcoin_dapp_lists_a_coin_only_with_what_it_carries() {
    use bitcoin::sighash::EcdsaSighashType;
    let account = Account::new(Chain::Bitcoin).await;
    let script = crate::send::account_utxo::source_script(Chain::Bitcoin, &account.root).unwrap();
    let plain = account.transaction(1, (P2PKH.to_vec(), 1), (script.clone(), 80_000), 6);
    let carrying = account.transaction(2, (P2PKH.to_vec(), 1), (script.clone(), 546), 6);
    let outpoint = (carrying.0.clone(), 1);
    let rune = "840000:1";
    {
        let mut ledger = account.ledger.lock().unwrap();
        ledger
            .outputs
            .insert(account.root.clone(), vec![plain.clone(), carrying.clone()]);
        ledger
            .inscriptions
            .push((format!("{}i0", carrying.0), 7, outpoint.clone()));
        ledger
            .runes
            .insert(outpoint.clone(), vec![(rune.into(), 1_234)]);
    }
    // The coin at index 1, beside a stand-in for the buyer's input, which no
    // indexer knows.
    let listing = |coin: &(String, u32, u64), pays: u64| {
        let spent = |txid: &str, vout| bitcoin::TxIn {
            previous_output: bitcoin::OutPoint {
                txid: txid.parse().unwrap(),
                vout,
            },
            ..Default::default()
        };
        let output = |script: &[u8], value| bitcoin::TxOut {
            value: bitcoin::Amount::from_sat(value),
            script_pubkey: bitcoin::ScriptBuf::from_bytes(script.to_vec()),
        };
        let mut psbt = bitcoin::Psbt::from_unsigned_tx(bitcoin::Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![spent(&"ee".repeat(32), 0), spent(&coin.0, coin.1)],
            output: vec![output(&P2PKH, 1_200), output(&script, pays)],
        })
        .unwrap();
        psbt.inputs[1].sighash_type = Some(EcdsaSighashType::SinglePlusAnyoneCanPay.into());
        crate::send::psbt::encode(&psbt)
    };
    dapp_approve(&account, "connect", json!([])).await.unwrap();

    let sale = listing(&carrying, 100_546);
    for asked in [json!(null), json!([1])] {
        let (request, signed) =
            dapp_approve(&account, "signPsbt", json!([sale, asked, false, false]))
                .await
                .unwrap();
        let crate::service::DappApprovalRequest::SignListing { review } = request else {
            panic!("not a listing's review");
        };
        assert_eq!(
            review,
            crate::service::DappListingReview {
                coins: vec![crate::service::DappListedCoin {
                    outpoint: format!("{}:1", carrying.0),
                    value: "0.00000546".into(),
                    inscriptions: vec![crate::service::DappListedInscription {
                        id: format!("{}i0", carrying.0),
                        number: 7,
                        content_type: String::new(),
                    }],
                    unnamed_inscriptions: 0,
                    runes: vec![crate::service::DappListedRune {
                        id: rune.into(),
                        name: format!("RUNE•{rune}"),
                        symbol: "R".into(),
                        amount: "12.34".into(),
                    }],
                    pays_address: account.root.clone(),
                    pays: "0.00100546".into(),
                    price: "0.001".into(),
                }],
                price: "0.001".into(),
                unsigned_inputs: 1,
                finalizes: false,
            }
        );
        let signed = crate::send::psbt::decode(signed["psbt"].as_str().unwrap()).unwrap();
        assert_eq!(
            signed.inputs[1]
                .partial_sigs
                .values()
                .map(|signature| signature.sighash_type)
                .collect::<Vec<_>>(),
            [EcdsaSighashType::SinglePlusAnyoneCanPay]
        );
        assert_eq!(signed.inputs[0], Default::default());
    }

    let refused = async |psbt: &str, broadcast: bool| {
        let answer = dapp_answer(
            dapp_call(&account, "signPsbt", json!([psbt, null, true, broadcast])).await,
        );
        answer["error"]["info"].as_str().unwrap().to_string()
    };
    let info = refused(&sale, true).await;
    assert!(info.contains("broadcast by its buyer"), "{info}");
    let info = refused(&listing(&carrying, 546), false).await;
    assert!(
        info.contains("no more than the coin itself holds"),
        "{info}"
    );
    let info = refused(&listing(&plain, 100_000), false).await;
    assert!(info.contains("no inscription and no rune"), "{info}");
    // The indexer behind the coin's block, stating another amount, and
    // answering that the coin is spent.
    account.ledger.lock().unwrap().unindexed = Some(outpoint.clone());
    let info = refused(&sale, false).await;
    assert!(info.contains("has not indexed"), "{info}");
    {
        let mut ledger = account.ledger.lock().unwrap();
        ledger.unindexed = None;
        ledger.outputs.get_mut(&account.root).unwrap()[1].2 = 547;
    }
    let info = refused(&sale, false).await;
    assert!(info.contains("another amount or script"), "{info}");
    account
        .ledger
        .lock()
        .unwrap()
        .outputs
        .get_mut(&account.root)
        .unwrap()
        .truncate(1);
    let info = refused(&sale, false).await;
    assert!(info.contains("already spends"), "{info}");
}

/// An inscription's output goes whole to the recipient, so one that holds
/// less than the network relays to the recipient's kind of address is
/// refused before anything is built: 330 satoshis reach a Taproot address
/// and not a P2PKH one, whose threshold is Bitcoin Core's 546.
#[tokio::test]
async fn an_inscription_is_not_sent_where_its_postage_is_dust() {
    let chain = Chain::BitcoinTestnet;
    let scripts: [(&[u8], u64); 5] = [
        (
            &[&[0x76, 0xa9, 0x14][..], &[7; 20], &[0x88, 0xac]].concat(),
            546,
        ),
        (&[&[0xa9, 0x14][..], &[7; 20], &[0x87]].concat(), 540),
        (&[&[0x00, 0x14][..], &[7; 20]].concat(), 294),
        (&[&[0x00, 0x20][..], &[7; 32]].concat(), 330),
        (&[&[0x51, 0x20][..], &[7; 32]].concat(), 330),
    ];
    for (script, dust) in scripts {
        assert_eq!(change_dust(chain, script).unwrap(), dust, "{script:02x?}");
    }
    // The rule at another node's rate, and a network whose dust limit is
    // one for every script.
    for (chain, dust) in [
        (Chain::Digibyte, 3_300),
        (Chain::Qtum, 44_000),
        (Chain::Dogecoin, 1_000_000),
    ] {
        assert_eq!(change_dust(chain, scripts[4].0).unwrap(), dust, "{chain}");
    }

    let account = Account::new(chain).await;
    account.fund(&account.root, 1, 100_000);
    let coin = account.coin(&account.receive.0, 2, 0, 330);
    let inscribed = (coin.0.clone(), 0u32);
    let id = format!("{}i0", inscribed.0);
    {
        let mut ledger = account.ledger.lock().unwrap();
        ledger.outputs.insert(account.receive.0.clone(), vec![coin]);
        ledger
            .inscriptions
            .push((id.clone(), 77, inscribed.clone()));
    }
    let address = |script: &[u8]| {
        bitcoin::Address::from_script(
            bitcoin::Script::from_bytes(script),
            bitcoin::Network::Testnet,
        )
        .unwrap()
        .to_string()
    };
    // secp256k1's generator, a key Taproot can commit to.
    let taproot = [
        &[0x51, 0x20][..],
        &hex::decode("79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798").unwrap(),
    ]
    .concat();
    let build = |recipient: String| {
        account.service.build_nft_transfer(
            "w".into(),
            id.clone(),
            "77".into(),
            "1".into(),
            recipient,
        )
    };
    let refused = build(address(scripts[0].0)).await.unwrap_err().to_string();
    assert!(
        refused.contains("0.0000033 tBTC, below the 0.00000546 tBTC"),
        "{refused}"
    );
    assert!(account.service.list_sends().await.unwrap().is_empty());
    let built = build(address(&taproot)).await.unwrap();
    let terms = built.review.transfer_terms.unwrap();
    assert_eq!(terms.carried_native.as_deref(), Some("0.0000033"));
}

/// A quote's maximum is what the build sends: every coin, in a transaction
/// without change whose fee is the network's for that transaction, each
/// network's floor included, so nothing is left over. Its quote states that
/// fee and no change, and a build at that reviewed fee, as a quote asks of
/// a network without a fee rate, sends it too; one unit more is refused.
#[tokio::test]
async fn a_quoted_maximum_builds_on_every_account_network() {
    for (chain, scale) in account_networks() {
        let account = Account::new(chain).await;
        account.fund(&account.root, 1, 100_000 * scale);
        account.fund(&account.receive.0, 2, 50_000 * scale);
        let decimals = u32::from(chain.native_decimals());
        let units = |raw: u64| crate::amount::decimal::from_units(u128::from(raw), decimals);
        let raw = |amount: &str| {
            crate::amount::decimal::to_units(amount, decimals)
                .and_then(|units| u64::try_from(units).ok())
                .unwrap()
        };
        let request = account.request(chain, 1);
        let quote = |amount: u64| {
            let service = account.service.clone();
            let to = request.to_address.clone();
            async move {
                service
                    .preview_account_send(chain, "w", &units(amount), &to, None)
                    .await
                    .unwrap()
            }
        };
        let maximum = raw(&quote(1).await.max_sendable);
        let recipient =
            crate::send::account_utxo::recipient_script(chain, &request.to_address).unwrap();
        let own = crate::send::account_utxo::source_script(chain, &account.root).unwrap();
        let policy = account
            .service
            .account_fee_policy(chain, None)
            .await
            .unwrap();
        let fee = policy
            .fee(&Shape {
                inputs: vec![own.as_slice(); 2],
                outputs: vec![recipient.len()],
            })
            .unwrap();
        assert_eq!(maximum, 150_000 * scale - fee, "{chain}");
        let quoted = quote(maximum).await;
        assert_eq!(raw(&quoted.estimated_network_fee), fee, "{chain}");
        let crate::send::preview_types::SendFeeTerms::Utxo {
            uses_change_output, ..
        } = quoted.terms
        else {
            panic!("{chain}: not a UTXO quote")
        };
        assert!(!uses_change_output, "{chain}");
        for fee_sat in [None, Some(fee)] {
            let built = account
                .service
                .build_send(SendExecutionRequest {
                    amount_str: units(maximum),
                    fee_sat,
                    ..request.clone()
                })
                .await
                .unwrap_or_else(|error| panic!("{chain}: {error}"));
            let prepared = prepared_transfer(&account, &built.id).await;
            assert_eq!(prepared.inputs.len(), 2, "{chain}");
            assert_eq!(prepared.outputs, [(recipient.clone(), maximum)], "{chain}");
            assert_eq!(prepared.fee, fee, "{chain}");
            let refused = account
                .service
                .build_send(SendExecutionRequest {
                    amount_str: units(maximum + 1),
                    fee_sat,
                    ..request.clone()
                })
                .await
                .unwrap_err();
            assert!(
                refused.to_string().contains("Insufficient"),
                "{chain}: {refused}"
            );
        }
    }
}

/// The virtual size of a signed Bitcoin transaction with each ECDSA
/// signature at its longest, 72 bytes with its hash type: what a spend's
/// size is estimated at.
fn longest_vsize(raw: &str) -> u64 {
    let tx: bitcoin::Transaction = bitcoin::consensus::encode::deserialize_hex(raw).unwrap();
    let short: u64 = tx
        .input
        .iter()
        .map(|input| match input.witness.len() {
            0 => match input.script_sig.instructions().next() {
                Some(Ok(bitcoin::script::Instruction::PushBytes(signature))) => {
                    (72 - signature.len() as u64) * 4
                }
                _ => panic!("no signature"),
            },
            2 => 72 - input.witness[0].len() as u64,
            _ => 0,
        })
        .sum();
    (tx.weight().to_wu() + short).div_ceil(4)
}

/// On each script type a Bitcoin account spends, the quoted maximum is
/// what the build signs, to the unit, a frozen coin left out of both: every
/// other coin in a transaction without change, whose fee is the rate over
/// its signed size, each ECDSA signature counted at its longest (a Taproot
/// spend's exactly). One unit more is refused.
#[tokio::test]
async fn a_quoted_maximum_signs_to_the_unit_on_each_script_type() {
    let chain = Chain::BitcoinTestnet;
    for purpose in [44, 49, 84, 86] {
        let account = Account::on_path(chain, format!("m/{purpose}'/1'/0'/0/0")).await;
        account.fund(&account.root, 1, 100_000);
        account.fund(&account.receive.0, 2, 50_000);
        account.fund(&account.change.0, 3, 70_000);
        let (txid, vout, _) = account
            .ledger
            .lock()
            .unwrap()
            .held(chain, &account.change.0)[0]
            .clone();
        account
            .service
            .set_coin_frozen("w".into(), txid, vout, true)
            .await
            .unwrap();
        let request = account.request(chain, 1);
        let quote = account
            .service
            .preview_account_send(chain, "w", "0.00000001", &request.to_address, None)
            .await
            .unwrap();
        let crate::send::preview_types::SendFeeTerms::Utxo {
            fee_rate_sat_vb: rate,
            ..
        } = quote.terms
        else {
            panic!("not a UTXO quote")
        };
        let maximum = crate::amount::decimal::to_units(&quote.max_sendable, 8)
            .and_then(|units| u64::try_from(units).ok())
            .unwrap();
        let units = |sats: u64| crate::amount::decimal::from_units(u128::from(sats), 8);
        let built = account
            .service
            .build_send(SendExecutionRequest {
                amount_str: units(maximum),
                ..request.clone()
            })
            .await
            .unwrap_or_else(|error| panic!("{purpose}: {error}"));
        let prepared = prepared_transfer(&account, &built.id).await;
        assert_eq!(prepared.inputs.len(), 2, "{purpose}");
        assert_eq!(prepared.outputs.len(), 1, "{purpose}");
        assert_eq!(prepared.fee, 150_000 - maximum, "{purpose}");
        let signed = account
            .service
            .sign_send(built.id, built.review_digest, None, None)
            .await
            .unwrap();
        let raw = signed.signed_payload.unwrap();
        let tx: bitcoin::Transaction = bitcoin::consensus::encode::deserialize_hex(&raw).unwrap();
        let vsize = longest_vsize(&raw);
        assert_eq!(prepared.fee, rate * vsize, "{purpose}");
        assert!(tx.vsize() as u64 <= vsize, "{purpose}");
        if purpose == 86 {
            assert_eq!(tx.vsize() as u64, vsize);
        }
        let refused = account
            .service
            .build_send(SendExecutionRequest {
                amount_str: units(maximum + 1),
                ..request
            })
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("Insufficient"),
            "{purpose}: {refused}"
        );
    }
}

/// What the composer hands a review: `amount` of the coin `holding` to the
/// address [`Account::request`] pays, with `options`.
fn with_options(
    account: &Account,
    holding: &str,
    amount: u64,
    options: crate::send::SendOptions,
) -> crate::service::send_review::SendReviewInput {
    let request = account.request(account.chain, amount);
    crate::service::send_review::SendReviewInput {
        wallet_id: "w".into(),
        holding_key: holding.into(),
        amount: request.amount_str,
        destination: request.to_address,
        overrides: None,
        memo: None,
        expires_at: None,
        references: Vec::new(),
        options: Some(options),
    }
}

/// A send with a rate, coins and further recipients of its own is reviewed
/// at the fee of the transaction they make: the fee stated, the one the
/// warning goes by and the one the build is held to are that transaction's.
/// Without them each is the default's.
#[tokio::test]
async fn a_send_with_options_is_reviewed_at_the_fee_they_cost() {
    use crate::send::preview_types::SendFeeTerms;
    use crate::send::stages::ReviewWarning;
    use crate::send::{CoinOutpoint, SendOptions, SendPayment};
    let units = |sats: u64| crate::amount::decimal::from_units(u128::from(sats), 8);
    let account = Account::new(Chain::Bitcoin).await;
    account.fund(&account.root, 1, 100_000);
    account.fund(&account.receive.0, 2, 900_000);
    let holding = account.service.hold_coin("w", "0.01").await;
    let (txid, vout, _) = account
        .ledger
        .lock()
        .unwrap()
        .held(account.chain, &account.root)[0]
        .clone();
    let options = |rate: &str| SendOptions {
        fee_rate: Some(rate.into()),
        coins: vec![CoinOutpoint {
            txid: txid.clone(),
            vout,
        }],
        additional_payments: vec![SendPayment {
            address: account.context.derive(10).unwrap().0,
            amount: "0.0001".into(),
            memo: None,
        }],
        ..Default::default()
    };
    let review = |options| {
        account
            .service
            .review_owned_send(with_options(&account, &holding, 20_000, options))
    };
    let plain = review(SendOptions::default()).await.unwrap();
    assert_eq!(plain.fee_warning, None);
    let priced = review(options("20.5")).await.unwrap();
    let built = account
        .service
        .build_owned_send(with_options(&account, &holding, 20_000, options("20.5")))
        .await
        .unwrap();
    let prepared = prepared_transfer(&account, &built.id).await;
    assert_eq!((prepared.inputs.len(), prepared.outputs.len()), (1, 3));
    let size = crate::send::bitcoin::estimate_vsize(
        prepared
            .inputs
            .iter()
            .map(|input| input.utxo.script_pubkey.as_slice()),
        prepared.outputs.iter().map(|(script, _)| script.len()),
    )
    .unwrap();
    assert_eq!(prepared.fee, (size * 41).div_ceil(2));
    let fee = units(prepared.fee);
    assert_ne!(plain.preview.unwrap().estimated_network_fee, fee);
    let preview = priced.preview.unwrap();
    assert_eq!(preview.estimated_network_fee, fee);
    assert_eq!(
        preview.fee_basis,
        Some(crate::error::LocalizableMessage::new("%@ sat/vB", ["20.5"]))
    );
    assert_eq!(
        preview.estimated_transaction_bytes,
        Some(i64::try_from(size).unwrap())
    );
    assert_eq!(
        preview.terms,
        SendFeeTerms::Utxo {
            fee_rate_sat_vb: 21,
            selected_input_count: 1,
            uses_change_output: true,
            unlisted_balance: None,
        }
    );
    assert_eq!(priced.request.fee_amount.as_ref(), Some(&fee));
    assert!(
        matches!(&priced.fee_warning, Some(ReviewWarning::HighFee { fee: high, amount, .. })
            if *high == fee && *amount == units(30_000)),
        "{:?}",
        priced.fee_warning
    );
    assert_eq!(built.review.network_fee.unwrap().amount, fee);

    // What the build refuses, the review does.
    let refused = review(SendOptions {
        fee_rate: Some("0".into()),
        ..Default::default()
    })
    .await
    .unwrap_err()
    .to_string();
    assert!(refused.contains("Invalid fee rate"), "{refused}");
    let refused = review(options("600")).await.unwrap_err().to_string();
    assert!(refused.contains("Insufficient"), "{refused}");
}

/// ZIP-317 charges for each output past the second: a Zcash send with
/// further recipients is reviewed at the fee for all of them.
#[tokio::test]
async fn a_zcash_send_with_further_recipients_is_reviewed_at_the_fee_for_all() {
    use crate::send::{SendOptions, SendPayment};
    let account = Account::new(Chain::Zcash).await;
    account.fund(&account.root, 1, 1_000_000);
    let holding = account.service.hold_coin("w", "0.01").await;
    for (further, fee) in [(0, "0.0001"), (2, "0.0002")] {
        let options = SendOptions {
            additional_payments: vec![
                SendPayment {
                    address: account.context.derive(10).unwrap().0,
                    amount: "0.0005".into(),
                    memo: None,
                };
                further
            ],
            ..Default::default()
        };
        let input = with_options(&account, &holding, 100_000, options);
        let review = account
            .service
            .review_owned_send(input.clone())
            .await
            .unwrap();
        assert_eq!(review.preview.unwrap().estimated_network_fee, fee);
        assert_eq!(review.request.fee_amount.as_deref(), Some(fee));
        let built = account.service.build_owned_send(input).await.unwrap();
        assert_eq!(built.review.network_fee.unwrap().amount, fee);
    }
}

/// The balance is checked against the fee the options cost and everything
/// they pay: a rate below the network's current one sends what that one
/// leaves no fee for, and further recipients past the balance are refused.
#[tokio::test]
async fn a_send_with_options_is_afforded_at_what_they_cost() {
    use crate::send::{SendOptions, SendPayment};
    let account = Account::new(Chain::Bitcoin).await;
    account.fund(&account.root, 1, 100_000);
    let holding = account.service.hold_coin("w", "0.001").await;
    let review = |amount, options| {
        account
            .service
            .review_owned_send(with_options(&account, &holding, amount, options))
    };
    // One input and one output are 110 vB: 220 at the network's 2 sat/vB.
    let refused = review(99_850, SendOptions::default()).await.unwrap_err();
    assert!(refused.to_string().contains("Insufficient BTC"));
    let slower = review(
        99_850,
        SendOptions {
            fee_rate: Some("1".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        slower.preview.unwrap().estimated_network_fee,
        slower.request.fee_amount.unwrap()
    );
    let refused = review(
        60_000,
        SendOptions {
            additional_payments: vec![SendPayment {
                address: account.context.derive(10).unwrap().0,
                amount: "0.0005".into(),
                memo: None,
            }],
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(refused.to_string().contains("Insufficient"), "{refused}");
}

/// The one-call send signs a transaction its review priced: coins that
/// changed since, which make it dearer at the same rate, refuse it, and
/// nothing is built or sent.
#[tokio::test]
async fn a_reviewed_send_with_options_is_refused_above_its_fee() {
    let account = Account::new(Chain::Bitcoin).await;
    account.fund(&account.root, 1, 1_000_000);
    let holding = account.service.hold_coin("w", "0.01").await;
    let input = with_options(
        &account,
        &holding,
        900_000,
        crate::send::SendOptions {
            fee_rate: Some("3".into()),
            ..Default::default()
        },
    );
    let review = account
        .service
        .review_owned_send(input.clone())
        .await
        .unwrap();
    // The coin comes back as ten.
    account.ledger.lock().unwrap().outputs.insert(
        account.root.clone(),
        (0..10)
            .map(|vout| (format!("{:064x}", 9), vout, 100_000))
            .collect(),
    );
    let refused = account
        .service
        .execute_owned_send(review.id, input, None)
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("Network fee changed"), "{refused}");
    assert!(account.service.list_sends().await.unwrap().is_empty());
    assert!(account.ledger.lock().unwrap().submitted.is_empty());
}

/// A Bitcoin quote counts the `OP_RETURN` output the memo entered adds, so
/// its maximum builds with that memo, which the maximum without one does
/// not; a memo the build refuses is quoted as the longest it takes.
#[tokio::test]
async fn a_bitcoin_maximum_is_quoted_for_the_memo_it_carries() {
    use crate::send::payment_memo::PaymentMemo;
    let chain = Chain::BitcoinTestnet;
    let account = Account::new(chain).await;
    account.fund(&account.root, 1, 100_000);
    account.fund(&account.receive.0, 2, 50_000);
    let holding = crate::store::wallet_domain::AssetHolding {
        name: "Bitcoin Testnet".into(),
        symbol: "tBTC".into(),
        chain_id: chain,
        token_standard: None,
        amount: "0.0015".into(),
        id: String::new(),
        coingecko_id: String::new(),
        contract_address: None,
    };
    let key = holding.deployment_id();
    account
        .service
        .wallet_state
        .write()
        .await
        .wallets
        .iter_mut()
        .find(|wallet| wallet.id == "w")
        .unwrap()
        .holdings
        .push(holding);
    let memo = |value: &str| PaymentMemo {
        kind: crate::registry::PaymentMemoKind::MemoText,
        value: value.into(),
    };
    // No destination is quoted as a payment to the wallet's own address,
    // whose script is as long as the recipient's.
    let quote = |memo: Option<PaymentMemo>| {
        let key = key.clone();
        let service = account.service.clone();
        async move {
            let quote = service
                .preview_owned_send(
                    "w".into(),
                    key,
                    "0.0001".into(),
                    "".into(),
                    None,
                    None,
                    memo,
                )
                .await
                .unwrap()
                .unwrap();
            let crate::send::preview_types::SendFeeTerms::Utxo {
                fee_rate_sat_vb, ..
            } = quote.preview.terms
            else {
                panic!("not a UTXO quote")
            };
            let maximum = crate::amount::decimal::to_units(&quote.preview.max_sendable, 8)
                .and_then(|units| u64::try_from(units).ok())
                .unwrap();
            (maximum, fee_rate_sat_vb.to_string())
        }
    };
    let build = |amount: u64, rate: String, memo: PaymentMemo| {
        let mut request = account.request(chain, amount);
        request.fee_rate_svb = Some(rate);
        request.memo = Some(memo);
        let service = account.service.clone();
        async move { service.build_send(request).await }
    };
    let (plain, rate) = quote(None).await;
    let (rent, _) = quote(Some(memo("rent"))).await;
    assert!(rent < plain, "{rent} {plain}");
    let built = build(rent, rate.clone(), memo("rent")).await.unwrap();
    let PreparedPayload::AccountTransfer(prepared) = account
        .service
        .load_send_artifact(built.id)
        .await
        .unwrap()
        .prepared
    else {
        panic!("not an account transfer")
    };
    assert_eq!(prepared.inputs.len(), 2);
    assert_eq!(
        prepared.outputs,
        [
            (
                crate::send::account_utxo::recipient_script(
                    chain,
                    &account.request(chain, 1).to_address
                )
                .unwrap(),
                rent
            ),
            (
                crate::send::bitcoin::op_return_script(chain, &memo("rent")).unwrap(),
                0
            ),
        ]
    );
    assert_eq!(prepared.fee, 150_000 - rent);
    // The rate over the transaction built, its memo's output and no change.
    let vsize = crate::send::bitcoin::estimate_vsize(
        prepared
            .inputs
            .iter()
            .map(|input| input.utxo.script_pubkey.as_slice()),
        prepared.outputs.iter().map(|(script, _)| script.len()),
    )
    .unwrap();
    assert_eq!(prepared.fee, rate.parse::<u64>().unwrap() * vsize);
    for over in [rent + 1, plain] {
        let refused = build(over, rate.clone(), memo("rent")).await.unwrap_err();
        assert!(refused.to_string().contains("Insufficient"), "{refused}");
    }

    // 81 bytes, one more than an `OP_RETURN` memo carries: quoted as 80.
    let longest = "m".repeat(80);
    let (over, _) = quote(Some(memo(&"m".repeat(81)))).await;
    let (most, _) = quote(Some(memo(&longest))).await;
    assert_eq!(over, most);
    assert!(most < rent, "{most} {rent}");
    build(most, rate, memo(&longest)).await.unwrap();
}
