//! The Bitcoin family's keys and their outputs: the BIP-39 → BIP-32 →
//! secp256k1 pipeline, the output script a key owns as each script type, and
//! the address naming it. An address is read, and written from a script, by
//! `utxo_address`.

use crate::derivation::error::DerivationError;
use crate::derivation::types::{BitcoinScriptType, DerivationResult, Wants};
use crate::derivation::utxo_address::script_address;
use crate::registry::Chain;

use bitcoin::{CompressedPublicKey, Script, ScriptBuf};
use ripemd::Ripemd160;
use secp256k1::{PublicKey, SECP256K1};
use sha2::{Digest, Sha256};

// ── Hashing primitives ───────────────────────────────────────────────────

/// RIPEMD160(SHA256(bytes)) — Bitcoin's Hash160 primitive.
pub(crate) fn hash160(bytes: &[u8]) -> [u8; 20] {
    Ripemd160::digest(Sha256::digest(bytes)).into()
}

// Base58Check-encode a payload (appends a 4-byte SHA-256² checksum before encoding).
pub(crate) fn base58check_encode(payload: &[u8]) -> String {
    bs58::encode(payload).with_check().into_string()
}

// Decode a Base58Check string, verify the 4-byte SHA-256² checksum, and return the payload.
#[cfg(test)]
pub(crate) fn base58check_decode(s: &str) -> Result<Vec<u8>, DerivationError> {
    bs58::decode(s)
        .with_check(None)
        .into_vec()
        .map_err(|e| DerivationError::Invalid(format!("base58check decode: {e}").into()))
}

// ── A key's outputs ──────────────────────────────────────────────────────

impl BitcoinScriptType {
    /// What a key spends `script` as. P2SH is read as nested P2WPKH, the
    /// only P2SH script a key alone spends.
    pub(crate) fn from_script(script: &Script) -> Result<Self, DerivationError> {
        if script.is_p2pkh() {
            Ok(Self::P2pkh)
        } else if script.is_p2wpkh() {
            Ok(Self::P2wpkh)
        } else if script.is_p2sh() {
            Ok(Self::P2shP2wpkh)
        } else if script.is_p2tr() {
            Ok(Self::P2tr)
        } else {
            Err(DerivationError::invalid(
                "Input must be P2PKH, P2WPKH, P2SH-P2WPKH or P2TR",
            ))
        }
    }

    /// The output script `key` owns as this type. Taproot's is BIP-86's:
    /// the key tweaked with no script tree, spent by its key path.
    pub(crate) fn script(self, key: &CompressedPublicKey) -> ScriptBuf {
        match self {
            Self::P2pkh => ScriptBuf::new_p2pkh(&key.pubkey_hash()),
            Self::P2wpkh => ScriptBuf::new_p2wpkh(&key.wpubkey_hash()),
            Self::P2shP2wpkh => ScriptBuf::new_p2wpkh(&key.wpubkey_hash()).to_p2sh(),
            Self::P2tr => ScriptBuf::new_p2tr(SECP256K1, key.0.into(), None),
        }
    }
}

/// The address on `chain` of the output `key` owns as `script_type`,
/// refused where the network has no such output.
pub(crate) fn encode_address(
    chain: Chain,
    script_type: BitcoinScriptType,
    key: &PublicKey,
) -> Result<String, DerivationError> {
    let script = script_type.script(&CompressedPublicKey(*key));
    script_address(chain, script.as_bytes())
        .ok_or_else(|| DerivationError::invalid("The network has no address of this script type"))
}

// ── Derivation pipeline (shared by Bitcoin-family chains) ────────────────

/// BIP-39 → BIP-32 path walk → (compressed pubkey, raw private bytes).
fn derive_secp_keypair(
    seed_phrase: &str,
    derivation_path: &str,
    passphrase: Option<&str>,
) -> Result<(PublicKey, [u8; 32]), DerivationError> {
    let private_key =
        crate::derivation::bip32::phrase_key(seed_phrase, passphrase, derivation_path)?;
    let public_key = PublicKey::from_secret_key(SECP256K1, &private_key);
    Ok((public_key, private_key.secret_bytes()))
}

/// Derive a secp256k1 UTXO wallet on `chain` (the Bitcoin, Litecoin,
/// Peercoin, Bitcoin Cash, Bitcoin SV, Dogecoin, Dash, Bitcoin Gold, Zcash,
/// Decred, Kaspa, Qtum, Fractal Bitcoin, eCash and DigiByte networks) from a
/// seed phrase.
///
/// The address is `chain`'s encoding of the key for `script_type`, which
/// [`Chain::encode_discovery_address`] owns: the P2PKH-only networks ignore
/// the script type, and Litecoin refuses Taproot. It is encoded even when
/// only keys are wanted, so a script the network does not take is refused
/// either way.
pub(crate) fn derive_from_seed_phrase(
    chain: Chain,
    seed_phrase: &str,
    derivation_path: &str,
    passphrase: Option<&str>,
    script_type: BitcoinScriptType,
    wants: Wants,
) -> Result<DerivationResult, DerivationError> {
    let (public_key, private_bytes) =
        derive_secp_keypair(seed_phrase, derivation_path, passphrase)?;
    let address = chain.encode_discovery_address(&public_key, script_type)?;
    Ok(DerivationResult {
        address: wants.address.then_some(address),
        public_key_hex: wants.public_key_hex(&public_key.serialize()),
        private_key_hex: wants.private_key_hex(&private_bytes),
    })
}
