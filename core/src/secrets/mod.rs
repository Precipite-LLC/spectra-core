//! Wallet secrets: the `SecretStore` the platform implements, its native file
//! and in-memory backends, the device key and envelopes that seal what it
//! holds, and the password stretching that opens them.

pub mod backends;
pub(crate) mod device_key;
pub(crate) mod kdf;
pub mod seed_envelope;
pub mod store;
pub mod wallet;

use zeroize::Zeroizing;

/// What the `Debug` output of a record that carries a secret shows in its
/// place. A record's own `Debug` names every field, so one added later is
/// shown or withheld by choice.
pub(crate) struct Redacted;

impl std::fmt::Debug for Redacted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// `value` as JSON in one buffer that is wiped when it drops. `to_vec` grows
/// its buffer as it writes, and frees each smaller one with what it held.
pub(crate) fn wiped_json<T: serde::Serialize>(
    value: &T,
) -> Result<Zeroizing<Vec<u8>>, serde_json::Error> {
    struct Length(usize);
    impl std::io::Write for Length {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut length = Length(0);
    serde_json::to_writer(&mut length, value)?;
    let mut json = Zeroizing::new(Vec::with_capacity(length.0));
    serde_json::to_writer(&mut *json, value)?;
    Ok(json)
}

#[cfg(test)]
mod tests {
    /// A parsed phrase is wiped when it drops: `bip39` does so only with its
    /// `zeroize` feature, and without it this does not compile.
    #[test]
    fn a_parsed_phrase_is_wiped_when_it_drops() {
        fn wiped<T: zeroize::ZeroizeOnDrop>() {}
        wiped::<bip39::Mnemonic>();
    }

    /// The buffer holds the JSON in the allocation it was given: one that
    /// grew would have left a copy behind.
    #[test]
    fn json_of_a_secret_is_written_into_one_allocation() {
        let value = vec!["a secret \"quoted\""; 1_000];
        let json = super::wiped_json(&value).unwrap();
        assert_eq!(*json, serde_json::to_vec(&value).unwrap());
        assert_eq!(json.capacity(), json.len());
    }
}
