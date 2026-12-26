//! Each Zcash wallet's shielded state: a librustzcash wallet database of its
//! own (zcash_client_sqlite), in `zcash/` beside Spectra's database. It holds
//! the account's viewing keys, scanned notes and note commitment trees —
//! never a spending key — and is deleted with the wallet.

use std::path::{Path, PathBuf};
use std::sync::{PoisonError, RwLock, RwLockReadGuard};

use getrandom::{SysRng, rand_core::UnwrapErr};
use rusqlite::OpenFlags;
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

/// Held for reading while a step runs on a shielded database and for writing
/// while one is deleted. SQLite keeps writing to a file deleted under it, with
/// a journal beside the path that a new database there would take for its own.
static FILES: RwLock<()> = RwLock::new(());

/// Keep every shielded database's file where it is until the guard is
/// dropped. Not taken twice by one thread.
pub(crate) fn keep_zcash_files() -> RwLockReadGuard<'static, ()> {
    FILES.read().unwrap_or_else(PoisonError::into_inner)
}

/// Delete the shielded database at `path`, once no step is running on one.
pub(crate) fn delete_zcash_db(path: &Path) -> Result<(), DbError> {
    let _alone = FILES.write().unwrap_or_else(PoisonError::into_inner);
    crate::wallet_db::delete_sqlite_files(path)
}

/// Which file is at `path`, where there is one: a file made after another was
/// deleted is another, while something still has the first open.
pub(crate) fn file_at(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let file = std::fs::metadata(path).ok()?;
    Some((file.dev(), file.ino()))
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

/// A transaction as an account's history shows it. Amounts are zatoshis.
pub(crate) struct ShieldedTransaction {
    pub txid: [u8; 32],
    pub mined_height: Option<i64>,
    pub block_time: Option<i64>,
    /// It moves the account's own transparent funds into a shielded pool.
    pub shielding: bool,
    /// It expired before a block held it.
    pub expired: bool,
    /// What the account's shielded pools received of it, its change left
    /// out, and with its change.
    pub received: i64,
    pub received_with_change: i64,
    /// What the account paid, and the first address it paid.
    pub sent: i64,
    pub recipient: Option<String>,
    /// The memo of the first note received, and of the first one paid, that
    /// has one.
    pub received_memo: Option<Vec<u8>>,
    pub sent_memo: Option<Vec<u8>>,
}

/// zcash_client_sqlite's `key_scope` of an ephemeral transparent address
/// (`KeyScope::Ephemeral`).
pub(crate) const EPHEMERAL_KEY_SCOPE: i64 = 2;

/// Every transaction of the accounts in the shielded database at `path`.
///
/// zcash_client_sqlite has no call that lists them; it publishes the views
/// `v_transactions` and `v_tx_outputs` for reading them instead, over a
/// connection of the caller's own.
pub(crate) fn shielded_transactions(path: &Path) -> Result<Vec<ShieldedTransaction>, DbError> {
    let conn = rusqlite::Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|source| DbError::Open {
            path: path.display().to_string(),
            source,
        })?;
    // A TEX payment's hop to the account's own ephemeral address moves
    // nothing out of the wallet: the second transaction is the payment.
    let mut statement = conn.prepare(
        "SELECT t.txid, t.mined_height, t.block_time, t.is_shielding, t.expired_unmined,
            (SELECT IFNULL(SUM(o.value), 0) FROM v_tx_outputs o
              WHERE o.txid = t.txid AND o.to_account_uuid = t.account_uuid
                AND o.output_pool != 0 AND IFNULL(o.is_change, 0) = 0),
            (SELECT IFNULL(SUM(o.value), 0) FROM v_tx_outputs o
              WHERE o.txid = t.txid AND o.to_account_uuid = t.account_uuid
                AND o.output_pool != 0),
            (SELECT IFNULL(SUM(o.value), 0) FROM v_tx_outputs o
              WHERE o.txid = t.txid AND o.from_account_uuid = t.account_uuid
                AND (o.to_account_uuid IS NULL OR o.to_account_uuid != t.account_uuid
                     OR o.output_pool = 0)
                AND IFNULL(o.is_change, 0) = 0
                AND IFNULL(o.recipient_key_scope, -1) != ?1),
            (SELECT o.to_address FROM v_tx_outputs o
              WHERE o.txid = t.txid AND o.from_account_uuid = t.account_uuid
                AND (o.to_account_uuid IS NULL OR o.to_account_uuid != t.account_uuid
                     OR o.output_pool = 0)
                AND IFNULL(o.is_change, 0) = 0
                AND IFNULL(o.recipient_key_scope, -1) != ?1
              ORDER BY o.output_index LIMIT 1),
            (SELECT o.memo FROM v_tx_outputs o
              WHERE o.txid = t.txid AND o.to_account_uuid = t.account_uuid
                AND o.output_pool != 0 AND IFNULL(o.is_change, 0) = 0
                AND substr(o.memo, 1, 1) < x'F5'
              ORDER BY o.output_index LIMIT 1),
            (SELECT o.memo FROM v_tx_outputs o
              WHERE o.txid = t.txid AND o.from_account_uuid = t.account_uuid
                AND (o.to_account_uuid IS NULL OR o.to_account_uuid != t.account_uuid)
                AND o.output_pool != 0 AND IFNULL(o.is_change, 0) = 0
                AND substr(o.memo, 1, 1) < x'F5'
              ORDER BY o.output_index LIMIT 1)
         FROM v_transactions t",
    )?;
    let rows = statement.query_map([EPHEMERAL_KEY_SCOPE], |row| {
        Ok(ShieldedTransaction {
            txid: row.get(0)?,
            mined_height: row.get(1)?,
            block_time: row.get(2)?,
            shielding: row.get::<_, Option<bool>>(3)?.unwrap_or(false),
            expired: row.get::<_, Option<bool>>(4)?.unwrap_or(false),
            received: row.get(5)?,
            received_with_change: row.get(6)?,
            sent: row.get(7)?,
            recipient: row.get(8)?,
            received_memo: row.get(9)?,
            sent_memo: row.get(10)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}
