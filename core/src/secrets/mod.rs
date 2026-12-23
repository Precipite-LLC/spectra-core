//! Wallet secrets: the `SecretStore` the platform implements, its native file
//! and in-memory backends, the device key and envelopes that seal what it
//! holds, and the password stretching that opens them.

pub mod backends;
mod device_key;
pub(crate) mod kdf;
pub mod seed_envelope;
pub mod store;
pub mod wallet;

/// What the `Debug` output of a record that carries a secret shows in its
/// place. A record's own `Debug` names every field, so one added later is
/// shown or withheld by choice.
pub(crate) struct Redacted;

impl std::fmt::Debug for Redacted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[REDACTED]")
    }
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
}
