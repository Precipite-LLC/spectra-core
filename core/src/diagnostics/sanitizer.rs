//! Takes private keys and phrases out of text that is kept or sent on: log
//! lines, and every string of a diagnostics document.
//!
//! What counts is what core itself reads and writes: every form in
//! `Chain::private_key_formats` and `Chain::phrase_formats`, the keys
//! `export_wallet_key` writes, and BIP-32's extended private keys. The tests
//! walk the registry, so a form added there and not here fails them.
//!
//! What a form shares with nothing public is redacted by its shape, whether
//! or not its checksum holds: a key with one character mistyped is still
//! most of a key. A base58 string of 64 bytes is a Solana keypair or a Solana
//! signature, and the keypair is the one whose second half is the public key
//! of its first. Hex of a key's length is redacted whatever it is, since
//! nothing tells a key from a transaction hash there.

use std::borrow::Cow;
use std::ops::Range;
use std::sync::OnceLock;

use unicode_normalization::UnicodeNormalization as _;
use unicode_normalization::char::is_combining_mark;

use crate::derivation::phrase::{word_counts, wordlists};
use crate::derivation::setup::WalletSecretFormat;
use crate::registry::Chain;

const PRIVATE_KEY: &str = "[REDACTED_PRIVATE_KEY]";
const EXTENDED_PRIVATE_KEY: &str = "[REDACTED_EXTENDED_PRIVATE_KEY]";
const VIEWING_KEY: &str = "[REDACTED_VIEWING_KEY]";
const SEED_PHRASE: &str = "[REDACTED_SEED_PHRASE]";

/// `input` without the keys and phrases in it.
pub fn sanitize_diagnostics_string(input: &str) -> String {
    redact_phrases(&redact_byte_arrays(&redact_keys(input)))
}

// ── Keys ─────────────────────────────────────────────────────────────────────

/// A form a key is written in as one run of letters and digits, and what
/// stands in its place.
struct KeyForm {
    placeholder: &'static str,
    reads: fn(&str) -> bool,
}

const KEY_FORMS: &[KeyForm] = &[
    KeyForm {
        placeholder: PRIVATE_KEY,
        reads: is_hex_key,
    },
    KeyForm {
        placeholder: PRIVATE_KEY,
        reads: is_marked_key,
    },
    KeyForm {
        placeholder: PRIVATE_KEY,
        reads: is_stellar_seed,
    },
    KeyForm {
        placeholder: PRIVATE_KEY,
        reads: is_wif,
    },
    KeyForm {
        placeholder: PRIVATE_KEY,
        reads: is_base58_keypair,
    },
    KeyForm {
        placeholder: EXTENDED_PRIVATE_KEY,
        reads: is_extended_private_key,
    },
    KeyForm {
        placeholder: VIEWING_KEY,
        reads: is_zcash_viewing_key,
    },
];

/// Every run of ASCII letters and digits a [`KeyForm`] reads, replaced. A
/// form with a separator in it — `ed25519:…`, `ed25519-priv-0x…` — keeps what
/// stands before the key.
fn redact_keys(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut copied = 0;
    let mut at = 0;
    while at < bytes.len() {
        let start = at;
        while bytes.get(at).is_some_and(u8::is_ascii_alphanumeric) {
            at += 1;
        }
        if at == start {
            at += 1;
            continue;
        }
        let run = &input[start..at];
        if let Some(form) = KEY_FORMS.iter().find(|form| (form.reads)(run)) {
            out.push_str(&input[copied..start]);
            out.push_str(form.placeholder);
            copied = at;
        }
    }
    out.push_str(&input[copied..]);
    out
}

/// PKCS#8's header of an Ed25519 and of a secp256k1 private key, as a Hedera
/// key's DER hex begins.
const PRIVATE_DER: [&str; 2] = [
    "302e020100300506032b657004220420",
    "3030020100300706052b8104000a04220420",
];

/// Hex, with or without `0x`, of a 32-byte key, of a 64-byte one (Cardano's
/// extended key, a Monero spend and view key together) or of a PKCS#8 key.
/// A Stark key is written without its leading zeros, in 63 digits or fewer:
/// about one in 30,000 is shorter than the 60 taken here.
fn is_hex_key(run: &str) -> bool {
    let digits = run
        .strip_prefix("0x")
        .or_else(|| run.strip_prefix("0X"))
        .unwrap_or(run);
    digits.bytes().all(|b| b.is_ascii_hexdigit())
        && (matches!(digits.len(), 60..=64 | 128)
            || PRIVATE_DER.iter().any(|header| {
                digits.len() > header.len()
                    && digits.as_bytes()[..header.len()].eq_ignore_ascii_case(header.as_bytes())
            }))
}

/// A key whose encoding names itself: Sui's, and Tezos's, those of the
/// schemes and the encrypted form import refuses by name included.
fn is_marked_key(run: &str) -> bool {
    const MARKS: [&str; 7] = [
        "suiprivkey1",
        "edsk",
        "edesk",
        "spsk",
        "p2sk",
        "BLsk",
        "mdsk",
    ];
    run.len() >= 50 && MARKS.iter().any(|mark| run.starts_with(mark))
}

/// A Stellar secret seed: 56 characters of base32 whose version byte writes
/// an `S`. An account's is a `G`, and no other version's is an `S`.
fn is_stellar_seed(run: &str) -> bool {
    run.len() == 56
        && run.starts_with('S')
        && run.bytes().all(|b| matches!(b, b'A'..=b'Z' | b'2'..=b'7'))
}

/// The bytes a run of base58 as long as a key's holds.
fn base58(run: &str) -> Option<Vec<u8>> {
    (50..=120)
        .contains(&run.len())
        .then(|| bs58::decode(run).into_vec().ok())
        .flatten()
}

/// A WIF key, compressed or not: a network's version byte, 32 bytes, the
/// compressed flag and four bytes of checksum.
fn is_wif(run: &str) -> bool {
    base58(run).is_some_and(|bytes| {
        matches!(bytes.len(), 37 | 38)
            && Chain::all().any(|chain| chain.wif_version() == Some(bytes[0]))
    })
}

/// An Ed25519 `secret ‖ public` keypair in base58, as Solana and NEAR write
/// one. A signature is as long, and its second half is no public key of its
/// first.
fn is_base58_keypair(run: &str) -> bool {
    base58(run).is_some_and(|bytes| {
        let Ok(pair) = <[u8; 64]>::try_from(bytes) else {
            return false;
        };
        ed25519_dalek::SigningKey::from_keypair_bytes(&pair).is_ok()
    })
}

/// A BIP-32 extended private key under any version: 78 bytes and a checksum,
/// with the zero a private key is padded with where a public key's parity
/// byte stands. The versions named are read by their letters too, so one a
/// character short is still one.
fn is_extended_private_key(run: &str) -> bool {
    const VERSIONS: [&str; 6] = ["xprv", "yprv", "zprv", "tprv", "uprv", "vprv"];
    (run.len() >= 36 && VERSIONS.iter().any(|version| run.starts_with(version)))
        || base58(run).is_some_and(|bytes| bytes.len() == 82 && bytes[45] == 0)
}

/// A Zcash unified full viewing key: it spends nothing, and shows everything
/// the account receives and spends.
fn is_zcash_viewing_key(run: &str) -> bool {
    run.len() >= 50 && (run.starts_with("uview1") || run.starts_with("uviewtest1"))
}

/// Every bracketed list of 64 byte values, as the Solana CLI keeps a keypair,
/// replaced.
fn redact_byte_arrays(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(open) = rest.find('[') {
        let body = &rest[open + 1..];
        let Some(close) = body.find(']') else {
            break;
        };
        let values = body[..close].split(',');
        if values.clone().count() == 64 && values.clone().all(|v| v.trim().parse::<u8>().is_ok()) {
            out.push_str(&rest[..open]);
            out.push_str(PRIVATE_KEY);
            rest = &body[close + 1..];
        } else {
            out.push_str(&rest[..=open]);
            rest = body;
        }
    }
    out.push_str(rest);
    out
}

// ── Phrases ──────────────────────────────────────────────────────────────────

/// How many words of a phrase may be in no list: a phrase refused for one
/// mistyped word gives the others away.
const MISTYPED: usize = 1;

/// One list a phrase format writes its words from.
struct PhraseWords {
    /// The words of the format's shortest phrase.
    phrase: usize,
    /// The fewest letters a word may be shortened to and still be read.
    shortened: usize,
    /// Folded and sorted.
    words: Vec<Cow<'static, str>>,
}

impl PhraseWords {
    fn holds(&self, word: &str) -> bool {
        // Of the words that begin with `word`, the first in order.
        let at = self.words.partition_point(|held| held.as_ref() < word);
        self.words.get(at).is_some_and(|held| {
            held == word
                || (held.starts_with(word) && word.chars().nth(self.shortened - 1).is_some())
        })
    }
}

/// The lists of every phrase format a network restores.
fn phrase_words() -> &'static [PhraseWords] {
    static LISTS: OnceLock<Vec<PhraseWords>> = OnceLock::new();
    LISTS.get_or_init(|| {
        let mut formats: Vec<WalletSecretFormat> = Vec::new();
        for format in Chain::all().flat_map(Chain::phrase_formats) {
            if !formats.contains(&format) {
                formats.push(format);
            }
        }
        formats
            .into_iter()
            .flat_map(|format| {
                let phrase = word_counts(format).iter().min().copied().unwrap_or(12) as usize;
                // Monero reads a word by its first three or four letters and
                // Polyseed by four or more; the others read whole words.
                let shortened = match format {
                    WalletSecretFormat::MoneroPhrase => 3,
                    WalletSecretFormat::Polyseed => 4,
                    _ => usize::MAX,
                };
                wordlists(format).into_iter().map(move |list| {
                    let mut words: Vec<Cow<'static, str>> = list
                        .words_starting_with("")
                        .into_iter()
                        .flat_map(|word| words_in(word).map(move |range| folded(&word[range])))
                        .collect();
                    words.sort_unstable();
                    words.dedup();
                    PhraseWords {
                        phrase,
                        shortened,
                        words,
                    }
                })
            })
            .collect()
    })
}

/// The words of `text`: its runs of letters. A single ASCII letter is no word
/// of any list and is passed over; a single character is, in Chinese.
fn words_in(text: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    let letter = |c: char| c.is_alphabetic() || is_combining_mark(c);
    let mut at = 0;
    std::iter::from_fn(move || {
        loop {
            let start = at + text[at..].find(letter)?;
            let run = &text[start..];
            let end = start + run.find(|c| !letter(c)).unwrap_or(run.len());
            at = end;
            if end - start > 1 {
                return Some(start..end);
            }
        }
    })
}

/// A word as lists and text are compared: decomposed, without accents, in
/// lower case.
fn folded(word: &str) -> Cow<'_, str> {
    if word.bytes().all(|b| b.is_ascii_lowercase()) {
        return Cow::Borrowed(word);
    }
    Cow::Owned(
        word.nfkd()
            .filter(|c| !is_combining_mark(*c))
            .flat_map(char::to_lowercase)
            .collect(),
    )
}

/// Every stretch of `input` that holds a phrase, replaced: as many words in a
/// row as the format's shortest phrase has, all in one of its lists but for
/// [`MISTYPED`], whatever stands between them.
fn redact_phrases(input: &str) -> String {
    let words: Vec<Range<usize>> = words_in(input).collect();
    let shortest = crate::validation::STANDARD_SEED_PHRASE_WORD_COUNTS[0] as usize;
    if words.len() < shortest {
        return input.to_string();
    }
    let forms: Vec<Cow<'_, str>> = words
        .iter()
        .map(|word| folded(&input[word.clone()]))
        .collect();
    let mut secret = vec![false; words.len()];
    for list in phrase_words() {
        let held: Vec<bool> = forms.iter().map(|word| list.holds(word)).collect();
        for (start, window) in held.windows(list.phrase).enumerate() {
            if window.iter().filter(|held| !**held).count() > MISTYPED {
                continue;
            }
            // From its first word to its last: a word at the edge that is in
            // no list is the text beside the phrase.
            let first = window.iter().position(|held| *held).unwrap_or(0);
            let last = window.iter().rposition(|held| *held).unwrap_or(0);
            secret[start + first..=start + last].fill(true);
        }
    }
    let mut out = String::with_capacity(input.len());
    let mut copied = 0;
    let mut at = 0;
    while at < words.len() {
        if !secret[at] {
            at += 1;
            continue;
        }
        out.push_str(&input[copied..words[at].start]);
        out.push_str(SEED_PHRASE);
        while secret.get(at).copied().unwrap_or(false) {
            copied = words[at].end;
            at += 1;
        }
    }
    out.push_str(&input[copied..]);
    out
}

#[cfg(test)]
#[path = "tests/sanitizer.rs"]
mod tests;
