//! AES-256-GCM envelopes: a versioned JSON object of base64 ciphertext and
//! nonce, in two forms.
//!
//! [`seal`] is for what a wallet's secrets are kept as. One key seals many of
//! them — the device key every wallet's — so each envelope is bound to what it
//! holds ([`Binding`]): the cipher authenticates the binding with the
//! ciphertext, and an envelope moved to another wallet, class or item does not
//! open. A wallet password seals under a key derived from it; the device seal,
//! under [`device_key`](super::device_key).
//!
//! [`encrypt`] binds nothing. It is for data whose key is derived for that
//! data alone, wallet included: a wallet's scan cache and what is built from
//! it. The two forms carry different versions and neither opens the other.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use super::store::SecretClass;

/// The version of an envelope that is bound to nothing.
const UNBOUND: u32 = 1;
/// The version of an envelope that is bound to what it holds.
const BOUND: u32 = 2;

/// Which of the two seals on a wallet's secret an envelope is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Layer {
    /// Under the device key; every stored secret has it.
    Device,
    /// Under the wallet's password, inside the device seal.
    Password,
}

/// What an envelope is sealed for. It is authenticated with the ciphertext
/// and stored nowhere: whoever opens the envelope states it, from where the
/// envelope was found.
#[derive(Debug, Clone, Copy)]
pub(super) struct Binding<'a> {
    pub layer: Layer,
    pub class: SecretClass,
    /// Which of the wallet's secrets of that class it is.
    pub item: &'a str,
    pub wallet_id: &'a str,
}

impl Binding<'_> {
    /// The associated data: a fixed domain string and every field, each
    /// behind its length, so no two bindings write the same bytes.
    fn associated_data(&self) -> Vec<u8> {
        let layer = match self.layer {
            Layer::Device => "device",
            Layer::Password => "password",
        };
        let mut data = Vec::new();
        for field in [
            "spectra wallet secret envelope 2",
            layer,
            self.class.bucket(),
            self.item,
            self.wallet_id,
        ] {
            data.extend_from_slice(&(field.len() as u64).to_be_bytes());
            data.extend_from_slice(field.as_bytes());
        }
        data
    }
}

/// An envelope as it is stored.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    version: u32,
    #[serde(with = "base64_serde")]
    ciphertext: Vec<u8>,
    #[serde(with = "base64_serde")]
    nonce: Vec<u8>,
}

/// An envelope that could not be sealed or opened.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EnvelopeError {
    #[error("master key must be 32 bytes")]
    KeyLength,
    /// The bytes are not an envelope this module writes.
    #[error("{0}")]
    Malformed(String),
    /// AES-GCM refused the ciphertext: the key is wrong, the data changed, or
    /// it was sealed for something else.
    #[error("AES-GCM decrypt failed (bad key or corrupted data)")]
    Decrypt,
    #[error("AES-GCM encrypt failed: {0}")]
    Encrypt(String),
}

impl From<EnvelopeError> for crate::error::SpectraBridgeError {
    fn from(error: EnvelopeError) -> Self {
        let message = error.to_string();
        match error {
            EnvelopeError::KeyLength => Self::InvalidInput {
                reason: message.into(),
            },
            EnvelopeError::Malformed(_) => Self::Decode { reason: message },
            EnvelopeError::Decrypt | EnvelopeError::Encrypt(_) => Self::Failure {
                reason: message.into(),
            },
        }
    }
}

/// Length of the envelope's master key. AES-256, so 32 bytes; the number is
/// the cipher's, not a caller's choice, and both halves check it.
pub const MASTER_KEY_LEN: usize = 32;

/// Seal one of a wallet's secrets under `master_key` ([`MASTER_KEY_LEN`]
/// bytes), bound to what `binding` says it is.
pub(super) fn seal(
    plaintext: &[u8],
    master_key: &[u8],
    binding: &Binding<'_>,
) -> Result<Vec<u8>, EnvelopeError> {
    write(BOUND, plaintext, master_key, &binding.associated_data())
}

/// Open what [`seal`] wrote for the same `binding`.
pub(super) fn open(
    data: &[u8],
    master_key: &[u8],
    binding: &Binding<'_>,
) -> Result<String, EnvelopeError> {
    read(BOUND, data, master_key, &binding.associated_data())
}

/// Encrypt `plaintext` under `master_key` ([`MASTER_KEY_LEN`] bytes), a key
/// derived for this data alone.
pub fn encrypt(plaintext: &[u8], master_key: &[u8]) -> Result<Vec<u8>, EnvelopeError> {
    write(UNBOUND, plaintext, master_key, &[])
}

/// Open what [`encrypt`] wrote.
pub fn decrypt(data: &[u8], master_key: &[u8]) -> Result<String, EnvelopeError> {
    read(UNBOUND, data, master_key, &[])
}

fn write(
    version: u32,
    plaintext: &[u8],
    master_key: &[u8],
    associated_data: &[u8],
) -> Result<Vec<u8>, EnvelopeError> {
    if master_key.len() != MASTER_KEY_LEN {
        return Err(EnvelopeError::KeyLength);
    }
    let cipher = Aes256Gcm::new_from_slice(master_key).map_err(|_| EnvelopeError::KeyLength)?;

    let mut nonce_bytes = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from(nonce_bytes);

    // aes-gcm encrypt() returns ciphertext‖tag, same layout as CryptoKit.
    let ciphertext = cipher
        .encrypt(
            &nonce,
            Payload {
                msg: plaintext,
                aad: associated_data,
            },
        )
        .map_err(|e| EnvelopeError::Encrypt(e.to_string()))?;

    let envelope = Envelope {
        version,
        ciphertext,
        nonce: nonce_bytes.to_vec(),
    };

    Ok(serde_json::to_vec(&envelope).expect("an envelope of bytes and a version serializes"))
}

fn read(
    version: u32,
    data: &[u8],
    master_key: &[u8],
    associated_data: &[u8],
) -> Result<String, EnvelopeError> {
    let malformed = |message: String| EnvelopeError::Malformed(message);
    if master_key.len() != MASTER_KEY_LEN {
        return Err(EnvelopeError::KeyLength);
    }
    let envelope: Envelope =
        serde_json::from_slice(data).map_err(|e| malformed(format!("JSON decode failed: {e}")))?;
    if envelope.version != version {
        return Err(malformed(format!(
            "unsupported envelope version: {}",
            envelope.version
        )));
    }
    let nonce: [u8; 12] = envelope
        .nonce
        .as_slice()
        .try_into()
        .map_err(|_| malformed("invalid nonce length".into()))?;
    if envelope.ciphertext.len() < 16 {
        return Err(malformed(
            "ciphertext too short (must include 16-byte tag)".into(),
        ));
    }

    let cipher = Aes256Gcm::new_from_slice(master_key).map_err(|_| EnvelopeError::KeyLength)?;

    let plaintext = cipher
        .decrypt(
            &Nonce::from(nonce),
            Payload {
                msg: &envelope.ciphertext,
                aad: associated_data,
            },
        )
        .map_err(|_| EnvelopeError::Decrypt)?;

    // Consume `plaintext` directly (no clone). On the error path the raw bytes
    // are still recovered from the error and wiped before returning.
    String::from_utf8(plaintext).map_err(|e| {
        let mut bytes = e.into_bytes();
        bytes.zeroize();
        malformed("decrypted data is not valid UTF-8".into())
    })
}

/// Serde helper — encodes `Vec<u8>` as standard base64, matching Swift's
/// `JSONEncoder` treatment of `Data`.
pub(crate) mod base64_serde {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(data: &Vec<u8>, serializer: S) -> Result<S::Ok, S::Error> {
        STANDARD.encode(data).serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let s = String::deserialize(deserializer)?;
        STANDARD.decode(s).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_encrypt_decrypt() {
        let key = [0xABu8; 32];
        let plaintext = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        let envelope = encrypt(plaintext.as_bytes(), &key).unwrap();
        let decrypted = decrypt(&envelope, &key).unwrap();
        assert_eq!(decrypted, plaintext);
    }

    #[test]
    fn valid_length_tampering_fails_authentication() {
        let key = [7; 32];
        let sealed = encrypt(b"public test fixture", &key).unwrap();
        let original: Envelope = serde_json::from_slice(&sealed).unwrap();
        // Change message bytes, the appended authentication tag, and the nonce
        // independently. All still pass structural validation.
        for target in [0, original.ciphertext.len() - 1, original.ciphertext.len()] {
            let mut envelope: Envelope = serde_json::from_slice(&sealed).unwrap();
            if target == envelope.ciphertext.len() {
                envelope.nonce[0] ^= 1;
            } else {
                envelope.ciphertext[target] ^= 1;
            }
            let tampered = serde_json::to_vec(&envelope).unwrap();
            assert_eq!(
                decrypt(&tampered, &key).unwrap_err(),
                EnvelopeError::Decrypt
            );
        }
    }

    #[test]
    fn malformed_nonce_is_refused_before_decryption() {
        let sealed = encrypt(b"fixture", &[7; 32]).unwrap();
        let mut envelope: Envelope = serde_json::from_slice(&sealed).unwrap();
        envelope.nonce = vec![0];
        assert_eq!(
            decrypt(&serde_json::to_vec(&envelope).unwrap(), &[7; 32]).unwrap_err(),
            EnvelopeError::Malformed("invalid nonce length".into())
        );
    }

    #[test]
    fn wrong_key_fails() {
        let key = [0xABu8; 32];
        let wrong_key = [0xCDu8; 32];
        let envelope = encrypt(b"secret seed", &key).unwrap();
        assert!(decrypt(&envelope, &wrong_key).is_err());
    }

    /// An envelope opens for exactly the binding it was sealed for: another
    /// wallet, class, item or seal is refused, and so is one whose fields run
    /// together the same.
    #[test]
    fn an_envelope_opens_only_for_what_it_was_sealed_for() {
        let key = [7; 32];
        let binding = Binding {
            layer: Layer::Device,
            class: SecretClass::Seed,
            item: "seed",
            wallet_id: "wallet-1",
        };
        let sealed = seal(b"public test fixture", &key, &binding).unwrap();
        assert_eq!(
            open(&sealed, &key, &binding).unwrap(),
            "public test fixture"
        );
        let others = [
            Binding {
                wallet_id: "wallet-2",
                ..binding
            },
            Binding {
                class: SecretClass::PrivateKey,
                ..binding
            },
            Binding {
                item: "overrides",
                ..binding
            },
            Binding {
                layer: Layer::Password,
                ..binding
            },
            Binding {
                item: "seedwallet",
                wallet_id: "-1",
                ..binding
            },
        ];
        for other in others {
            assert_eq!(
                open(&sealed, &key, &other).unwrap_err(),
                EnvelopeError::Decrypt,
                "{other:?}"
            );
        }
    }

    /// The version is part of what an envelope is: neither form opens the
    /// other, as written or with the version changed to match.
    #[test]
    fn a_bound_and_an_unbound_envelope_do_not_open_each_other() {
        let key = [7; 32];
        let binding = Binding {
            layer: Layer::Device,
            class: SecretClass::Seed,
            item: "seed",
            wallet_id: "wallet-1",
        };
        let relabelled = |data: &[u8], version| {
            let mut envelope: Envelope = serde_json::from_slice(data).unwrap();
            envelope.version = version;
            serde_json::to_vec(&envelope).unwrap()
        };
        let bound = seal(b"fixture", &key, &binding).unwrap();
        assert!(matches!(
            decrypt(&bound, &key),
            Err(EnvelopeError::Malformed(_))
        ));
        assert_eq!(
            decrypt(&relabelled(&bound, UNBOUND), &key).unwrap_err(),
            EnvelopeError::Decrypt
        );
        let unbound = encrypt(b"fixture", &key).unwrap();
        assert!(matches!(
            open(&unbound, &key, &binding),
            Err(EnvelopeError::Malformed(_))
        ));
        assert_eq!(
            open(&relabelled(&unbound, BOUND), &key, &binding).unwrap_err(),
            EnvelopeError::Decrypt
        );
    }

    #[test]
    fn invalid_key_length_rejected() {
        assert!(encrypt(b"test", &[0u8; 16]).is_err());
        assert!(decrypt(b"{}", &[0u8; 16]).is_err());
    }
}
