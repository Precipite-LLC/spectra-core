//! The wallets of a store this build cannot read, and the way to their keys.
//!
//! The secrets are sealed apart from the store and stay whole when it is
//! damaged or another build's, and only the store says which wallets they
//! are. So before a front end discards it, core lists what it still names, and
//! `reveal_seed_phrase`, `reveal_passphrase` or `export_unreadable_wallet_key`
//! gives each one's phrase, passphrase or key.
use super::*;
use crate::store::state::WalletSigning;

/// A wallet of an unreadable store. What its row does not say is absent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct UnreadableWallet {
    pub id: String,
    pub name: Option<String>,
    pub chain_id: Option<Chain>,
    pub address: Option<String>,
    /// The path its phrase derives it on, a profile's or a custom one. The
    /// phrase restored on another path gives another wallet, empty, so a
    /// front end shows this beside the phrase.
    ///
    /// Absent where the wallet derives without one, and where its row is
    /// lost, which leaves `chain_id` absent too. For a phrase wallet a front
    /// end then says that the path is lost: restored elsewhere, the phrase
    /// may show another address and no funds until the wallet's own path is
    /// given, and scanning the phrase for funds tries only the usual paths.
    pub derivation_path: Option<String>,
    /// What the secret store holds for it, read there and not from the row:
    /// a phrase, which `reveal_seed_phrase` gives, a key, which
    /// `export_unreadable_wallet_key` gives, or nothing.
    pub signing: WalletSigning,
    /// Whether a passphrase or custom HMAC key is sealed with the phrase,
    /// which `reveal_passphrase` gives. The phrase alone then restores
    /// another wallet.
    pub has_passphrase: bool,
}

/// What an unreadable store still names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct UnreadableStore {
    pub wallets: Vec<UnreadableWallet>,
    /// Whether those are all the wallets it held. When not, one that is
    /// missing here cannot be reached once the store is discarded, and
    /// `discard_state` asks for that to be accepted.
    pub complete: bool,
}

#[uniffi::export(async_runtime = "tokio")]
impl WalletService {
    /// The wallets a store `open_state` reported unreadable still names.
    /// Changes nothing in the file. Fails, rather than listing fewer, where
    /// the file or the secret store cannot be read for now.
    pub async fn unreadable_store(
        &self,
        database_path: String,
    ) -> Result<UnreadableStore, SpectraBridgeError> {
        let secrets = self.secrets()?;
        crate::service::worker::run(async move {
            tokio::task::spawn_blocking(move || named_wallets(&*secrets, &database_path))
                .await
                .map_err(SpectraBridgeError::failure)?
                .map(|named| named.store)
        })
        .await
    }

    /// The key an unreadable store's wallet was imported from, as its
    /// network's wallets import it: `export_wallet_key` for a wallet whose
    /// store does not open, under the same password. Where the row does not
    /// say the network, the key is in hex.
    pub async fn export_unreadable_wallet_key(
        &self,
        database_path: String,
        wallet_id: String,
        password: Option<String>,
    ) -> Result<wallet_keys::WalletKeyExport, SpectraBridgeError> {
        let password = password.map(zeroize::Zeroizing::new);
        let secrets = self.secrets()?;
        crate::service::worker::run(async move {
            tokio::task::spawn_blocking(move || {
                let wallet = crate::wallet_db::stored_wallet(&database_path, &wallet_id)?;
                wallet_keys::export_stored_key(
                    &*secrets,
                    &wallet_id,
                    wallet.chain_id,
                    password.as_deref().map(String::as_str),
                )
            })
            .await
            .map_err(SpectraBridgeError::failure)?
        })
        .await
    }
}

/// What a store names: its wallets, and the removed ones whose secrets are
/// still due for deletion.
pub(super) struct NamedWallets {
    pub store: UnreadableStore,
    pub removed: Vec<String>,
}

pub(super) fn named_wallets(
    secrets: &dyn SecretStore,
    path: &str,
) -> Result<NamedWallets, SpectraBridgeError> {
    use crate::secrets::wallet::{has_overrides, stored_signing};
    let stored = crate::wallet_db::stored_wallets(path)?;
    let mut wallets = Vec::new();
    // A wallet only another table names is one whose row is lost where its
    // secrets are still there; removing a wallet deletes them.
    let mentioned = stored
        .mentioned
        .into_iter()
        .map(|id| crate::wallet_db::StoredWallet {
            id,
            ..Default::default()
        });
    let rows = stored.wallets.into_iter().map(|wallet| (wallet, true));
    for (wallet, has_row) in rows.chain(mentioned.map(|wallet| (wallet, false))) {
        let signing = stored_signing(secrets, &wallet.id)?;
        if !has_row && signing.is_watch_only() {
            continue;
        }
        wallets.push(UnreadableWallet {
            has_passphrase: has_overrides(secrets, &wallet.id)?,
            signing,
            id: wallet.id,
            name: wallet.name,
            chain_id: wallet.chain_id,
            address: wallet.address,
            derivation_path: wallet.derivation_path,
        });
    }
    Ok(NamedWallets {
        store: UnreadableStore {
            wallets,
            complete: stored.complete,
        },
        removed: stored.removed,
    })
}
