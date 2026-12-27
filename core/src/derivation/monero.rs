//! Monero: a wallet's keys and addresses, and Monero's base58.
//!
//! A Monero wallet is restored from one of Monero's own phrases, never from
//! BIP-39, which no Monero wallet reads:
//!
//! **Monero seed (25 words)** — monero-wallet-cli, the GUI, Cake and every
//!   Monero wallet. The words encode the spend key itself
//!   ([`super::monero_words`]).
//!
//! **Polyseed (16 words)** — Feather, Cake and current wallets. The words
//!   carry a 150-bit secret the key is derived from ([`super::polyseed`]).
//!
//! **Private spend key** — what `--generate-from-spend-key` restores.
//!
//! Either way, as wallet2's `account_base::generate`:
//!     private_spend = sc_reduce32(key)
//!     private_view  = sc_reduce32(Keccak256(private_spend))
//!
//! An address is written for its chain's network by `monero-address`.

use crate::derivation::error::DerivationError;
use crate::derivation::types::{DerivationResult, Wants};
use crate::registry::Chain;
use curve25519_dalek::scalar::Scalar as DalekScalar;
use monero_wallet::{
    ViewPair,
    address::{AddressType, MoneroAddress, Network, SubaddressIndex},
    ed25519::{Point, Scalar},
};
use sha3::{Digest, Keccak256};
use zeroize::Zeroizing;

/// How many characters Monero's base58 writes a block of each length in, 0
/// to 8 bytes.
const BLOCK_CHARACTERS: [usize; 9] = [0, 2, 3, 5, 6, 7, 9, 10, 11];

/// Monero's base58: each 8-byte block of `data` in 11 characters of
/// Bitcoin's alphabet, and a shorter last one in as many as its length
/// takes, a smaller number padded with `1`, the zero.
pub(crate) fn monero_base58_encode(data: &[u8]) -> String {
    data.chunks(8)
        .map(|block| {
            let width = BLOCK_CHARACTERS[block.len()];
            format!("{:1>width$}", bs58::encode(block).into_string())
        })
        .collect()
}

/// The inverse of [`monero_base58_encode`]: `None` for an unknown
/// character, a last block of a length no block encodes to, or a block
/// whose value overflows its bytes.
pub(crate) fn monero_base58_decode(text: &str) -> Option<Vec<u8>> {
    let mut data = Vec::with_capacity(text.len());
    for block in text.as_bytes().chunks(11) {
        let size = BLOCK_CHARACTERS.iter().position(|n| *n == block.len())?;
        let decoded = bs58::decode(block).into_vec().ok()?;
        // bs58 writes a zero byte for each leading `1`.
        let zeros = decoded.iter().take_while(|byte| **byte == 0).count();
        let value = &decoded[zeros..];
        data.resize(data.len() + size.checked_sub(value.len())?, 0);
        data.extend(value);
    }
    Some(data)
}

/// The public key of the private `key`.
fn public_key(key: &DalekScalar) -> Point {
    Point::from(key * curve25519_dalek::constants::ED25519_BASEPOINT_TABLE)
}

/// The private key `bytes` spell, unless they are the group order or above.
fn canonical(bytes: [u8; 32]) -> Option<DalekScalar> {
    DalekScalar::from_canonical_bytes(bytes).into()
}

/// The primary address on `chain` of the wallet with these public keys.
fn primary_address(
    chain: Chain,
    spend: Point,
    view: Point,
) -> Result<MoneroAddress, DerivationError> {
    let network = address_network(chain)?;
    Ok(MoneroAddress::new(
        network,
        AddressType::Legacy,
        spend,
        view,
    ))
}

/// The spend key a Monero phrase stands for: 25 words are a Monero seed, 16
/// a Polyseed, and anything else is refused.
pub(crate) fn spend_key_from_phrase(
    seed_phrase: &str,
) -> Result<Zeroizing<[u8; 32]>, DerivationError> {
    match seed_phrase.split_whitespace().count() {
        25 => super::monero_words::decode(seed_phrase),
        16 => Ok(super::polyseed::decode(seed_phrase)?.monero_key()),
        count => Err(DerivationError::refused(
            "A Monero phrase has 25 words, or 16 for a Polyseed, not %@.",
            [count],
        )),
    }
}

/// Derive a Monero wallet on `chain`'s network from a Monero seed or
/// Polyseed. Both keys are spend ‖ view.
pub(crate) fn derive_from_seed_phrase(
    chain: Chain,
    seed_phrase: &str,
    wants: Wants,
) -> Result<DerivationResult, DerivationError> {
    derive_from_spend_seed(chain, &*spend_key_from_phrase(seed_phrase)?, wants)
}

/// Derive a Monero wallet on `chain`'s network from its spend seed: a
/// phrase's key, or a private spend key. Both keys are spend ‖ view.
pub(crate) fn derive_from_spend_seed(
    chain: Chain,
    spend_seed: &[u8; 32],
    wants: Wants,
) -> Result<DerivationResult, DerivationError> {
    let spend = Zeroizing::new(DalekScalar::from_bytes_mod_order(*spend_seed));
    let view = Zeroizing::new(DalekScalar::from_bytes_mod_order(
        Keccak256::digest(spend.as_bytes()).into(),
    ));
    let (public_spend, public_view) = (public_key(&spend), public_key(&view));
    let address = if wants.address {
        Some(primary_address(chain, public_spend, public_view)?.to_string())
    } else {
        None
    };

    let mut public = [0u8; 64];
    public[..32].copy_from_slice(&public_spend.compress().to_bytes());
    public[32..].copy_from_slice(&public_view.compress().to_bytes());
    let mut private = Zeroizing::new([0u8; 64]);
    private[..32].copy_from_slice(spend.as_bytes());
    private[32..].copy_from_slice(view.as_bytes());

    Ok(DerivationResult {
        address,
        public_key_hex: wants.public_key_hex(&public),
        private_key_hex: wants.private_key_hex(&*private),
    })
}

// ── Subaddresses and the view key ───────────────────────────────────────

/// The address network `chain` writes Monero addresses for.
pub(crate) fn address_network(chain: Chain) -> Result<Network, DerivationError> {
    match chain {
        Chain::Monero => Ok(Network::Mainnet),
        Chain::MoneroStagenet => Ok(Network::Stagenet),
        _ => Err(DerivationError::invalid(format!(
            "{chain} is not a Monero network"
        ))),
    }
}

/// What scans a Monero wallet and derives its subaddresses: its primary
/// address, whose public spend key it carries, and its private view key.
/// Neither spends anything.
pub(crate) struct ViewKeys {
    pub address: MoneroAddress,
    pub view: Zeroizing<[u8; 32]>,
}

impl ViewKeys {
    /// The scan keys of the wallet `private` (the spend key, then the view
    /// key, 64 bytes in hex) holds on `chain`.
    pub(crate) fn from_private(chain: Chain, private: &str) -> Result<Self, DerivationError> {
        let malformed =
            || DerivationError::invalid("Monero signing identity must contain spend and view keys");
        let raw = Zeroizing::new(hex::decode(private.trim()).map_err(|_| malformed())?);
        let (Ok(spend), Ok(view)) = (
            <[u8; 32]>::try_from(raw.get(..32).unwrap_or_default()),
            <[u8; 32]>::try_from(raw.get(32..).unwrap_or_default()),
        ) else {
            return Err(malformed());
        };
        let (spend, view) = (Zeroizing::new(spend), Zeroizing::new(view));
        let public = |key: &[u8; 32]| {
            canonical(*key)
                .map(|key| public_key(&key))
                .ok_or_else(|| DerivationError::invalid("Not a Monero private key"))
        };
        Ok(Self {
            address: primary_address(chain, public(&spend)?, public(&view)?)?,
            view,
        })
    }

    /// The keys a scanner reads outputs with.
    pub(crate) fn pair(&self) -> Result<ViewPair, DerivationError> {
        let view = Scalar::read(&mut self.view.as_slice())
            .map_err(|_| DerivationError::invalid("Not a private view key"))?;
        ViewPair::new(self.address.spend(), Zeroizing::new(view))
            .map_err(|error| DerivationError::invalid(error.to_string()))
    }

    /// The private view key as a scalar.
    pub(crate) fn scalar(&self) -> Result<Zeroizing<DalekScalar>, DerivationError> {
        canonical(*self.view)
            .map(Zeroizing::new)
            .ok_or_else(|| DerivationError::invalid("Not a private view key"))
    }

    /// The wallet's address at `(account, index)`: its primary address at
    /// `(0, 0)`, a subaddress anywhere else.
    pub(crate) fn address_at(&self, at: (u32, u32)) -> Result<MoneroAddress, DerivationError> {
        Ok(match SubaddressIndex::new(at.0, at.1) {
            Some(index) => self.pair()?.subaddress(self.address.network(), index),
            None => self.address,
        })
    }
}

/// `address` and `view_key` (64 hex digits) as one wallet's scan keys on
/// `chain`: refused unless the address is a standard address of the network
/// and the view key is the one its view public key was made from.
pub(crate) fn view_keys(
    chain: Chain,
    address: &str,
    view_key: &str,
) -> Result<ViewKeys, DerivationError> {
    let network = address_network(chain)?;
    let address = address.trim();
    let parsed = MoneroAddress::from_str(network, address).map_err(|_| {
        DerivationError::refused(
            "Not a %@ address: %@",
            [chain.chain_display_name(), address],
        )
    })?;
    if *parsed.kind() != AddressType::Legacy {
        return Err(DerivationError::invalid(
            "A view-only wallet is watched by its primary address, not a subaddress or an integrated address.",
        ));
    }
    let not_a_key = || DerivationError::invalid("A private view key is 64 hex digits.");
    let view: [u8; 32] = hex::decode(view_key.trim())
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(not_a_key)?;
    let view = Zeroizing::new(view);
    let key = canonical(*view).ok_or_else(not_a_key)?;
    if public_key(&key) != parsed.view() {
        return Err(DerivationError::invalid(
            "This private view key does not belong to the address.",
        ));
    }
    Ok(ViewKeys {
        address: parsed,
        view,
    })
}

/// [`ViewKeys::address_at`], as text.
pub(crate) fn subaddress(
    keys: &ViewKeys,
    account: u32,
    index: u32,
) -> Result<String, DerivationError> {
    Ok(keys.address_at((account, index))?.to_string())
}

#[cfg(test)]
#[path = "tests/monero.rs"]
mod tests;
