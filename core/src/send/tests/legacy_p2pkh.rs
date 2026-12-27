//! Legacy and SIGHASH_FORKID account spends against bitcoinjs-lib
//! (`account-utxo-transactions.json`), and Bitcoin Cash's with SIGHASH_UTXOS
//! and its CashTokens against libauth (`bitcoin-cash-transactions.json`).

use super::*;
use crate::send::bitcoin::tests::{fixtures, spend};

pub(crate) fn cash_fixtures() -> serde_json::Value {
    serde_json::from_str(include_str!(
        "../../../tests/fixtures/bitcoin-cash-transactions.json"
    ))
    .unwrap()
}

/// The hash a bitcoinjs-lib vector is signed under.
pub(crate) fn hash_of(vector: &serde_json::Value) -> LegacyHash {
    vector["fork_id"].as_u64().map_or(LegacyHash::All, |id| {
        LegacyHash::ForkId(u32::try_from(id).unwrap())
    })
}

fn sign_vector(
    vector: &serde_json::Value,
    hash: LegacyHash,
    swap: bool,
) -> Result<Vec<u8>, SendError> {
    let (utxos, mut keys, outputs) = spend(vector);
    if swap {
        keys.swap(0, 1);
    }
    sign(
        &utxos
            .iter()
            .zip(&keys)
            .map(|(utxo, key)| LegacyInput {
                utxo,
                private_key: key,
            })
            .collect::<Vec<_>>(),
        &outputs,
        hash,
        bitcoin::Sequence(vector["sequence"].as_u64().unwrap() as u32),
    )
}

/// Dash's and Dogecoin's legacy hash, over final and replaceable inputs,
/// Bitcoin Cash and SV's fork id 0 and Bitcoin Gold's 79: bitcoinjs-lib's
/// signed bytes, three inputs on two keys.
#[test]
fn legacy_and_forkid_spends_match_bitcoinjs_byte_for_byte() {
    for vector in fixtures()["legacy"].as_array().unwrap() {
        let hash = hash_of(vector);
        let raw = sign_vector(vector, hash, false).unwrap();
        assert_eq!(
            hex::encode(&raw),
            vector["raw"].as_str().unwrap(),
            "{}",
            vector["name"]
        );
        assert_eq!(
            crate::send::payload::bitcoin_transaction_id(&hex::encode(&raw)).as_deref(),
            vector["txid"].as_str()
        );
        assert!(
            sign_vector(vector, hash, true).is_err(),
            "{}",
            vector["name"]
        );
    }
}

/// Bitcoin Cash's spends, one input and three on two keys: the bytes
/// libauth signs, which its Bitcoin Cash machine runs and its eCash one
/// refuses. Each input's signature holds every other's amount.
#[test]
fn bitcoin_cash_spends_match_libauth_byte_for_byte() {
    for vector in cash_fixtures()["vectors"].as_array().unwrap() {
        let raw = hex::encode(sign_vector(vector, LegacyHash::ForkIdUtxos, false).unwrap());
        assert_eq!(raw, vector["raw"].as_str().unwrap(), "{}", vector["name"]);
        let mut understated = vector.clone();
        let last = understated["inputs"].as_array().unwrap().len() - 1;
        let value = &mut understated["inputs"][last]["value"];
        *value = (value.as_u64().unwrap() - 1).into();
        let other = sign_vector(&understated, LegacyHash::ForkIdUtxos, false).unwrap();
        let first_signature = 84..84 + 140;
        assert_ne!(
            raw[first_signature.clone()],
            hex::encode(other)[first_signature],
            "{}",
            vector["name"]
        );
    }
}

/// Spends of outputs that carry CashTokens, part of one, two whole, and the
/// most a category holds: the bytes libauth signs and its machine runs. The
/// signature holds the token spent, so one signed for another amount of it
/// is another signature; no other network's signer takes such an output.
#[test]
fn cash_token_spends_match_libauth_byte_for_byte() {
    use crate::registry::cash_token::{CashToken, locking_script};
    let fixture = cash_fixtures();
    let tokens = fixture["tokens"].as_array().unwrap();
    assert_eq!(tokens.len(), 3);
    for vector in tokens {
        let raw = hex::encode(sign_vector(vector, LegacyHash::ForkIdUtxos, false).unwrap());
        assert_eq!(raw, vector["raw"].as_str().unwrap(), "{}", vector["name"]);
        assert!(sign_vector(vector, LegacyHash::ForkId(0), false).is_err());

        let field = hex::decode(vector["inputs"][0]["script"].as_str().unwrap()).unwrap();
        let mut token = CashToken::read(&field).unwrap().0.unwrap();
        token.amount -= 1;
        let mut misstated = vector.clone();
        misstated["inputs"][0]["script"] =
            hex::encode(token.before(locking_script(&field).unwrap())).into();
        let other = hex::encode(sign_vector(&misstated, LegacyHash::ForkIdUtxos, false).unwrap());
        let first_signature = 84..84 + 140;
        assert_ne!(
            raw[first_signature.clone()],
            other[first_signature],
            "{}",
            vector["name"]
        );
    }
}
