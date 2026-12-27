//! Version-1 P2PKH transactions of the networks that kept Bitcoin's legacy
//! wire format, spending a wallet account's inputs, each with its own key.
//!
//! Dogecoin and Dash sign the legacy SIGHASH_ALL hash. Bitcoin SV, eCash and
//! Bitcoin Gold sign BIP143's hash with SIGHASH_FORKID: the preimage's
//! 32-bit hash type carries the network's fork id above the flag
//! (`fork_id << 8 | 0x41`), and the signature ends in `0x41` alone. Bitcoin
//! Gold's fork id is 79; the other two keep 0. Bitcoin Cash signs with
//! SIGHASH_UTXOS as well (`0x61`, CHIP-2022-02), whose preimage holds the
//! hash of every output the transaction spends. An output that carries a
//! CashToken is signed for with the token: its prefix goes before the script
//! in the preimage.

use secp256k1::{Message, PublicKey, Secp256k1, SecretKey};

use super::bitcoin_wire::{build_input, build_tx, dsha256, p2pkh_script_sig, varint};
use crate::derivation::bitcoin::hash160;
use crate::derivation::utxo_address::ParsedUtxoAddress;
use crate::send::error::SendError;

const SIGHASH_ALL: u8 = 0x01;
const SIGHASH_ALL_FORKID: u8 = 0x41;
const SIGHASH_ALL_FORKID_UTXOS: u8 = 0x61;

/// What each input's signature commits to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum LegacyHash {
    /// The transaction, by the hash Bitcoin had before SegWit.
    All,
    /// The transaction and the input's own amount, by BIP143's hash under
    /// this fork id.
    ForkId(u32),
    /// That under fork id 0, and every output the transaction spends: a hash
    /// type Bitcoin Cash alone has, so the signature is valid nowhere else.
    ForkIdUtxos,
}

/// One input and the key of the address it pays.
pub(crate) struct LegacyInput<'a> {
    pub utxo: &'a crate::api::utxo::UtxoInput,
    pub private_key: &'a [u8],
}

/// Sign `inputs` into a version-1 transaction paying `outputs` in order.
/// `sequence` is every input's, which says whether another may take its
/// place. Every input must pay its key's P2PKH script, behind the token it
/// carries under [`LegacyHash::ForkIdUtxos`].
pub(crate) fn sign(
    inputs: &[LegacyInput<'_>],
    outputs: &[(Vec<u8>, u64)],
    hash: LegacyHash,
    sequence: bitcoin::Sequence,
) -> Result<Vec<u8>, SendError> {
    let sequence = sequence.to_consensus_u32();
    if inputs.is_empty() || outputs.is_empty() {
        return Err(SendError::Invalid(
            "transaction must have inputs and outputs".into(),
        ));
    }
    // A script field as the token before the locking script, and that.
    let split = |field: &'_ [u8]| -> Result<usize, SendError> {
        if hash != LegacyHash::ForkIdUtxos {
            return Ok(0);
        }
        crate::registry::cash_token::locking_script(field)
            .map(|script| field.len() - script.len())
            .ok_or_else(|| SendError::Invalid("an input's CashToken cannot be read".into()))
    };
    let secp = Secp256k1::new();
    let mut keys = Vec::with_capacity(inputs.len());
    let mut outpoints = std::collections::HashSet::new();
    for input in inputs {
        let secret = SecretKey::from_slice(input.private_key).map_err(SendError::invalid)?;
        let public = PublicKey::from_secret_key(&secp, &secret).serialize();
        let token = split(&input.utxo.script_pubkey)?;
        if input.utxo.script_pubkey[token..]
            != ParsedUtxoAddress::P2pkh(hash160(&public)).script_pubkey()
        {
            return Err(SendError::Invalid(
                "Input script does not match the supplied private key".into(),
            ));
        }
        if !outpoints.insert((input.utxo.txid, input.utxo.vout)) {
            return Err(SendError::Invalid("duplicate input".into()));
        }
        keys.push((secret, public, token));
    }
    let serialize_output = |bytes: &mut Vec<u8>, script: &[u8], value: u64| {
        bytes.extend_from_slice(&value.to_le_bytes());
        bytes.extend_from_slice(&varint(script.len()));
        bytes.extend_from_slice(script);
    };
    let mut serialized_outputs = Vec::new();
    for (script, value) in outputs {
        serialize_output(&mut serialized_outputs, script, *value);
    }
    // The preimage's hash type and the byte a signature ends in, under BIP143.
    let hash_type = match hash {
        LegacyHash::All => None,
        LegacyHash::ForkId(fork_id) => Some((
            fork_id
                .checked_shl(8)
                .filter(|shifted| shifted >> 8 == fork_id)
                .ok_or_else(|| SendError::Invalid("fork id out of range".into()))?
                | u32::from(SIGHASH_ALL_FORKID),
            SIGHASH_ALL_FORKID,
        )),
        LegacyHash::ForkIdUtxos => Some((
            u32::from(SIGHASH_ALL_FORKID_UTXOS),
            SIGHASH_ALL_FORKID_UTXOS,
        )),
    };
    let bip143 = hash_type.map(|hash_type| {
        let mut prevouts = Vec::new();
        let mut sequences = Vec::new();
        for input in inputs {
            prevouts.extend_from_slice(&input.utxo.txid.wire_bytes());
            prevouts.extend_from_slice(&input.utxo.vout.to_le_bytes());
            sequences.extend_from_slice(&sequence.to_le_bytes());
        }
        let mut committed = dsha256(&prevouts).to_vec();
        if hash == LegacyHash::ForkIdUtxos {
            let mut spent = Vec::new();
            for LegacyInput { utxo, .. } in inputs {
                serialize_output(&mut spent, &utxo.script_pubkey, utxo.value);
            }
            committed.extend_from_slice(&dsha256(&spent));
        }
        committed.extend_from_slice(&dsha256(&sequences));
        (committed, dsha256(&serialized_outputs), hash_type)
    });

    let mut signed = Vec::with_capacity(inputs.len());
    for (index, (input, (secret, public, token))) in inputs.iter().zip(&keys).enumerate() {
        let utxo = input.utxo;
        let (token, script) = utxo.script_pubkey.split_at(*token);
        let (digest, hash_type) = match &bip143 {
            Some((committed, hashed_outputs, (hash_type, flags))) => {
                let mut preimage = Vec::new();
                preimage.extend_from_slice(&1u32.to_le_bytes());
                preimage.extend_from_slice(committed);
                preimage.extend_from_slice(&utxo.txid.wire_bytes());
                preimage.extend_from_slice(&utxo.vout.to_le_bytes());
                preimage.extend_from_slice(token);
                preimage.extend_from_slice(&varint(script.len()));
                preimage.extend_from_slice(script);
                preimage.extend_from_slice(&utxo.value.to_le_bytes());
                preimage.extend_from_slice(&sequence.to_le_bytes());
                preimage.extend_from_slice(hashed_outputs);
                preimage.extend_from_slice(&0u32.to_le_bytes());
                preimage.extend_from_slice(&hash_type.to_le_bytes());
                (dsha256(&preimage), *flags)
            }
            None => {
                let mut preimage = Vec::new();
                preimage.extend_from_slice(&1u32.to_le_bytes());
                preimage.extend_from_slice(&varint(inputs.len()));
                for (other, candidate) in inputs.iter().enumerate() {
                    preimage.extend_from_slice(&candidate.utxo.txid.wire_bytes());
                    preimage.extend_from_slice(&candidate.utxo.vout.to_le_bytes());
                    if other == index {
                        preimage.extend_from_slice(&varint(script.len()));
                        preimage.extend_from_slice(script);
                    } else {
                        preimage.push(0x00);
                    }
                    preimage.extend_from_slice(&sequence.to_le_bytes());
                }
                preimage.extend_from_slice(&varint(outputs.len()));
                preimage.extend_from_slice(&serialized_outputs);
                preimage.extend_from_slice(&0u32.to_le_bytes());
                preimage.extend_from_slice(&u32::from(SIGHASH_ALL).to_le_bytes());
                (dsha256(&preimage), SIGHASH_ALL)
            }
        };
        let mut signature = secp
            .sign_ecdsa(&Message::from_digest(digest), secret)
            .serialize_der()
            .to_vec();
        signature.push(hash_type);
        signed.push(build_input(
            &utxo.txid,
            utxo.vout,
            &p2pkh_script_sig(&signature, public),
            sequence,
        ));
    }
    Ok(build_tx(&signed, outputs))
}

#[cfg(test)]
#[path = "tests/legacy_p2pkh.rs"]
pub(crate) mod tests;
