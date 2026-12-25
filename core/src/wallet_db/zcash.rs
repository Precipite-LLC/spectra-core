//! Each Zcash wallet's shielded state: a librustzcash wallet database of its
//! own (zcash_client_sqlite), in `zcash/` beside Spectra's database. It holds
//! the account's viewing keys, scanned notes and note commitment trees —
//! never a spending key — and is deleted with the wallet.

use std::path::{Path, PathBuf};

use getrandom::{SysRng, rand_core::UnwrapErr};
use zcash_client_sqlite::{WalletDb, util::SystemClock};
use zcash_protocol::consensus::Network;

use crate::wallet_db::WalletDatabase;
use crate::wallet_db::error::DbError;

pub(crate) type ZcashDb = WalletDb<rusqlite::Connection, Network, SystemClock, ZcashRng>;

/// The operating system's RNG, which librustzcash builds, proves and signs
/// with.
pub(crate) type ZcashRng = UnwrapErr<SysRng>;

pub(crate) fn zcash_rng() -> ZcashRng {
    UnwrapErr(SysRng)
}

/// The directory of the shielded databases kept beside the store at
/// `database_path`, or `None` for a store not on disk. They are not
/// encrypted, and a rescan finds what is in them again, so a front end keeps
/// this directory out of any copy its device makes of the app's files.
#[uniffi::export]
pub fn shielded_state_directory(database_path: String) -> Option<String> {
    let directory = shielded_directory(&database_path)?;
    Some(directory.to_string_lossy().into_owned())
}

fn shielded_directory(database_path: &str) -> Option<PathBuf> {
    Path::new(database_path)
        .parent()
        .filter(|_| database_path != ":memory:")
        .map(|directory| directory.join("zcash"))
}

/// Where `wallet_id`'s shielded database lives.
pub(crate) fn zcash_db_path(
    database: &WalletDatabase,
    wallet_id: &str,
) -> Result<PathBuf, DbError> {
    if wallet_id.is_empty()
        || !wallet_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(DbError::Invalid("invalid wallet id".into()));
    }
    let directory = shielded_directory(database.path())
        .ok_or_else(|| DbError::Invalid("Shielded funds need a database on disk".into()))?;
    Ok(directory.join(format!("{wallet_id}.sqlite")))
}

/// Open (creating or migrating) the shielded database at `path`.
pub(crate) fn open_zcash_db(path: &Path, network: Network) -> Result<ZcashDb, DbError> {
    if let Some(directory) = path.parent() {
        std::fs::create_dir_all(directory)
            .map_err(|error| DbError::Invalid(format!("zcash database directory: {error}")))?;
    }
    let mut db = WalletDb::for_path(path, network, SystemClock, zcash_rng()).map_err(|source| {
        DbError::Open {
            path: path.display().to_string(),
            source,
        }
    })?;
    zcash_client_sqlite::wallet::init::init_wallet_db(&mut db, None)
        .map_err(|error| DbError::Corrupt(format!("zcash database migration: {error}")))?;
    Ok(db)
}
