//! What authenticates a stored send. Its row says what is signed and
//! broadcast, and SQLite vouches for none of it: whatever can write the file
//! can rewrite a row's view, request and payload together, digest included.
//! So each row is stored with a MAC under a key derived from the device key,
//! which the platform store holds and the file does not.
//!
//! The MAC covers the row's id, revision and payload as stored. It does not
//! say that a row is the newest: an earlier copy of the same send, with the
//! MAC it was stored with, still verifies.

use std::sync::{Arc, OnceLock, RwLock};

use hmac::Mac;
use zeroize::Zeroizing;

use super::error::DbError;
use crate::secrets::device_key;
use crate::secrets::store::SecretStore;
use crate::secrets::wallet::WalletSecretError;

/// What the device key derives the send key for.
const PURPOSE: &str = "spectra/stored-send/v1";

/// The service's platform secret store, empty until the app registers one.
pub(crate) type SecretSlot = Arc<RwLock<Option<Arc<dyn SecretStore>>>>;

/// The key stored sends are authenticated under.
pub(crate) struct SendKey(Option<Zeroizing<[u8; 32]>>);

impl SendKey {
    /// The MAC of the row `id` at `revision` holding `payload`. The id is
    /// written with its length, so no two rows are one message.
    fn mac(&self, id: &str, revision: u64, payload: &str) -> Option<hmac::Hmac<sha2::Sha256>> {
        let key = self.0.as_ref()?;
        let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(&key[..])
            .expect("HMAC takes a key of any length");
        mac.update(&(id.len() as u64).to_be_bytes());
        mac.update(id.as_bytes());
        mac.update(&revision.to_be_bytes());
        mac.update(payload.as_bytes());
        Some(mac)
    }

    /// The MAC to store beside a row.
    pub(super) fn seal(&self, id: &str, revision: u64, payload: &str) -> Result<String, DbError> {
        self.mac(id, revision, payload)
            .map(|mac| hex::encode(mac.finalize().into_bytes()))
            .ok_or_else(|| DbError::Invalid("no key authenticates stored sends".into()))
    }

    /// Whether `stored` is the MAC this device gave the row. Without a device
    /// key it gave none.
    pub(super) fn verifies(
        &self,
        id: &str,
        revision: u64,
        payload: &str,
        stored: Option<&str>,
    ) -> bool {
        let (Some(mac), Some(stored)) = (
            self.mac(id, revision, payload),
            stored.and_then(|stored| hex::decode(stored).ok()),
        ) else {
            return false;
        };
        mac.verify_slice(&stored).is_ok()
    }
}

/// Where a database's [`SendKey`] comes from. The key is read once and kept:
/// a list of sends asks for it at every row, and nothing replaces it.
pub(super) struct SendKeys {
    secrets: SecretSlot,
    key: OnceLock<Arc<SendKey>>,
}

impl SendKeys {
    pub(super) fn new(secrets: SecretSlot) -> Self {
        Self {
            secrets,
            key: OnceLock::new(),
        }
    }

    fn store(&self) -> Result<Arc<dyn SecretStore>, DbError> {
        let registered = self.secrets.read().ok().and_then(|slot| slot.clone());
        #[cfg(test)]
        let registered = registered.or_else(|| Some(tests_store()));
        registered.ok_or_else(|| {
            DbError::Secrets(WalletSecretError::Backend {
                message: "secret store not registered".into(),
            })
        })
    }

    /// The key to read rows with. A key that cannot be read is an error, not
    /// a row that fails to verify; a device key never minted authenticated
    /// nothing, so with none no row verifies.
    pub(super) fn reading(&self) -> Result<Arc<SendKey>, DbError> {
        if let Some(key) = self.key.get() {
            return Ok(key.clone());
        }
        match device_key::derived(&*self.store()?, PURPOSE)? {
            Some(key) => Ok(self.keep(key)),
            None => Ok(Arc::new(SendKey(None))),
        }
    }

    /// The key to write a row with, minting the device key on first use.
    pub(super) fn writing(&self) -> Result<Arc<SendKey>, DbError> {
        if let Some(key) = self.key.get() {
            return Ok(key.clone());
        }
        let key = device_key::derived_for_writing(&*self.store()?, PURPOSE)?;
        Ok(self.keep(key))
    }

    fn keep(&self, key: Zeroizing<[u8; 32]>) -> Arc<SendKey> {
        let key = Arc::new(SendKey(Some(key)));
        // A test registers its store after it opened the database.
        #[cfg(test)]
        if self.secrets.read().is_ok_and(|slot| slot.is_none()) {
            return key;
        }
        self.key.get_or_init(|| key).clone()
    }
}

/// The store of every test that registers none.
#[cfg(test)]
fn tests_store() -> Arc<dyn SecretStore> {
    static STORE: OnceLock<Arc<crate::secrets::backends::InMemorySecretStore>> = OnceLock::new();
    STORE
        .get_or_init(|| Arc::new(crate::secrets::backends::InMemorySecretStore::new()))
        .clone()
}
