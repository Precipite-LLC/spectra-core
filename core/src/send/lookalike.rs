//! Addresses made to be taken for one the user knows.
//!
//! A person knows an address by its ends, and so does a front end that has no
//! room for the middle. A poisoner makes an address with the ends of one the
//! user pays, sends from it, or has a token record a transfer to it, and
//! waits for the user to copy it out of the history.

use crate::registry::Chain;
use serde::{Deserialize, Serialize};

/// An address the user's own records hold, which a recipient looks like.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct KnownAddress {
    pub address: String,
    pub holder: KnownAddressHolder,
}

/// How the user knows an address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Enum)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum KnownAddressHolder {
    /// The user saved it under a name.
    Contact { name: String },
    /// It is one of the user's own wallets.
    Wallet { name: String },
    /// The user's wallets have paid it.
    PaidBefore,
}

/// The least characters two addresses share at each end to look alike.
const EACH_END: usize = 3;

/// The least they share at both ends together. An address nobody chose shares
/// this many with a given one about once in 16^7 (268 million) in
/// hexadecimal, the smallest alphabet an address is written in.
const BOTH_ENDS: usize = 7;

/// The shortest text the ends of which stand for the whole. A shorter one, a
/// Hedera account number or a NEAR name, is read in full.
const SHORTEST: usize = 20;

/// Whether `a` and `b`, addresses of two accounts on `chain`, look alike: the
/// same characters at both ends, whatever their case. What every address of
/// the format begins with is no likeness and is not counted.
pub(crate) fn looks_alike(chain: Chain, a: &str, b: &str) -> bool {
    let (a, b) = (told_apart_by(chain, a), told_apart_by(chain, b));
    if a.chars().count() < SHORTEST || b.chars().count() < SHORTEST {
        return false;
    }
    let same = |(a, b): &(char, char)| a.eq_ignore_ascii_case(b);
    let start = a.chars().zip(b.chars()).take_while(same).count();
    let end = a
        .chars()
        .rev()
        .zip(b.chars().rev())
        .take_while(same)
        .count();
    start >= EACH_END && end >= EACH_END && start + end >= BOTH_ENDS
}

/// `address` without what its format puts before the account: a scheme
/// (`bitcoincash:`), `0x`, or a Bech32 prefix and its separator. A TON
/// address is first written in one of its forms, since the form changes both
/// ends.
fn told_apart_by(chain: Chain, address: &str) -> String {
    let address = address.trim();
    if chain.mainnet_counterpart() == Chain::Ton
        && let Ok(ton) = crate::derivation::ton::parse_ton_address(address)
    {
        return crate::derivation::ton::friendly_address(ton.workchain, &ton.account_id, false);
    }
    let text = address.rsplit_once(':').map_or(address, |(_, text)| text);
    if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        return hex.to_string();
    }
    match text.rsplit_once('1') {
        Some((prefix, data)) if is_bech32(prefix, data) => data.to_string(),
        _ => text.to_string(),
    }
}

/// Whether `prefix` and `data` are the two parts of a Bech32 text, by the
/// letters each is written in.
fn is_bech32(prefix: &str, data: &str) -> bool {
    const ALPHABET: &str = "qpzry9x8gf2tvdw0s3jn54khce6mua7l";
    let mixed_case = |text: &str| {
        text.contains(|c: char| c.is_ascii_uppercase())
            && text.contains(|c: char| c.is_ascii_lowercase())
    };
    prefix.starts_with(|c: char| c.is_ascii_alphabetic())
        && prefix.len() <= 16
        && data.len() >= SHORTEST
        && !mixed_case(prefix)
        && !mixed_case(data)
        && data
            .chars()
            .all(|c| ALPHABET.contains(c.to_ascii_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::looks_alike;
    use crate::registry::Chain;

    const KNOWN: &str = "0x9858EfFD232B4033E47d90003D41EC34EcaEda94";

    /// Four characters at one end and three at the other are what a front
    /// end's short form shows, and the middle is where nobody looks.
    #[test]
    fn the_same_ends_look_alike_whatever_their_case() {
        for lookalike in [
            "0x9858c31B7A06e9D25fB81047aE5592d0C6F3da94",
            "0x985bc31B7A06e9D25fB81047aE5592d0C6F3da94",
            "0x9858c31B7A06e9D25fB81047aE5592d0C6F31a94",
            "0X9858C31B7A06E9D25FB81047AE5592D0C6F3DA94",
        ] {
            assert!(
                looks_alike(Chain::Ethereum, KNOWN, lookalike),
                "{lookalike}"
            );
        }
    }

    /// One end alone, or six characters in all, is chance.
    #[test]
    fn less_than_both_ends_is_no_likeness() {
        for other in [
            "0x9858EfFD232B4033E47d90003D41EC34EcaE1111",
            "0x1111EfFD232B4033E47d90003D41EC34EcaEda94",
            "0x985bc31B7A06e9D25fB81047aE5592d0C6F31a94",
            "0x98c3c31B7A06e9D25fB81047aE5592d0CcaEda94",
        ] {
            assert!(!looks_alike(Chain::Ethereum, KNOWN, other), "{other}");
        }
    }

    /// Every address of a format begins alike: that is no likeness.
    #[test]
    fn a_formats_own_prefix_does_not_count() {
        let known = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq";
        let same_end = "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kwf5mdq";
        let both_ends = "bc1qar08d6qejxtdg4y5r3zarvary0c5xw7kwf5mdq";
        assert!(!looks_alike(Chain::Bitcoin, known, same_end));
        assert!(looks_alike(Chain::Bitcoin, known, both_ends));

        let known = "bitcoincash:qpm2qsznhks23z7629mms6s4cwef74vcwvy22gdx6a";
        let same_end = "bitcoincash:qr95sy3j9xwd2ap32xkykttr4cvcu7as4y0qxgdx6a";
        assert!(!looks_alike(Chain::BitcoinCash, known, same_end));
    }

    /// Base58 letters differ by case alone, and nobody reads the difference.
    #[test]
    fn a_change_of_case_looks_alike() {
        assert!(looks_alike(
            Chain::Solana,
            "9WzDXwBbmkg8ZTbNMqUxvQRAyrZzDsGYdLVL9zYtAWWM",
            "9WzDXwBbmkg8ZTbNMqUxvQRAyrZzDsGYdLVL9zYtAWWm",
        ));
    }

    /// TON writes one account several ways, so two are compared in one of
    /// them: a lookalike of the account in either.
    #[test]
    fn ton_addresses_are_compared_in_one_form() {
        let account = |first: u8, last: u8| {
            let mut id = [7u8; 32];
            id[..4].fill(first);
            id[31] = last;
            id
        };
        let friendly =
            |id: &[u8; 32], bounceable| crate::derivation::ton::friendly_address(0, id, bounceable);
        let known = account(9, 9);
        // The checksum ends the text, so search for a middle that repeats
        // the ends, as a poisoner does.
        let shown = friendly(&known, false);
        let mut lookalike = known;
        let found = (0u32..2_000_000).any(|n| {
            lookalike[12..16].copy_from_slice(&n.to_be_bytes());
            lookalike != known && friendly(&lookalike, false).ends_with(&shown[45..])
        });
        assert!(found);
        for bounceable in [false, true] {
            assert!(looks_alike(
                Chain::Ton,
                &friendly(&known, true),
                &friendly(&lookalike, bounceable)
            ));
        }
    }

    /// An account number or a name is short enough to be read whole.
    #[test]
    fn a_short_address_is_read_whole() {
        assert!(!looks_alike(Chain::Hedera, "0.0.1234567", "0.0.1244567"));
        assert!(!looks_alike(
            Chain::Near,
            "alice-pays.near",
            "alice_pays.near"
        ));
    }
}
