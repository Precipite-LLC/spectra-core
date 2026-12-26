//! The sites a wallet is connected to: each page origin the user let read
//! the wallet and ask it to sign, when, the CIP-30 extensions the user let
//! it use, and the Babylon Genesis wallet the user picked beside a Bitcoin
//! wallet. An extension is kept only as long as its connection.
use rusqlite::params;

use super::WalletDatabase;
use super::connection::{now_secs, with_conn};
use super::error::DbError;

/// A connected origin, as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DappConnectionRow {
    pub origin: String,
    pub connected_at: i64,
    /// The CIP each extension it was given is, lowest first.
    pub extensions: Vec<u32>,
}

/// The Babylon Genesis wallet an origin has beside the wallet it is
/// connected to, as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DappGenesisRow {
    pub origin: String,
    pub genesis_wallet_id: String,
    /// The compressed key of the Genesis wallet's address, which the page
    /// reads.
    pub public_key: Vec<u8>,
    pub connected_at: i64,
}

/// Give `origin` the Genesis wallet of `public_key` beside `wallet_id`, in
/// place of any other.
pub(crate) fn dapp_genesis_save(
    database: &WalletDatabase,
    wallet_id: &str,
    origin: &str,
    genesis_wallet_id: &str,
    public_key: &[u8],
) -> Result<(), DbError> {
    with_conn(database, |conn| {
        conn.execute(
            "INSERT OR REPLACE INTO dapp_genesis_wallets
                 (wallet_id, origin, genesis_wallet_id, public_key, connected_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![wallet_id, origin, genesis_wallet_id, public_key, now_secs()],
        )
        .map_err(DbError::from)?;
        Ok(())
    })
}

/// The Genesis wallet each origin has beside `wallet_id`, the latest first.
pub(crate) fn dapp_genesis_for_wallet(
    database: &WalletDatabase,
    wallet_id: &str,
) -> Result<Vec<DappGenesisRow>, DbError> {
    with_conn(database, |conn| {
        let mut statement = conn
            .prepare(
                "SELECT origin, genesis_wallet_id, public_key, connected_at
                 FROM dapp_genesis_wallets
                 WHERE wallet_id = ?1
                 ORDER BY connected_at DESC, origin",
            )
            .map_err(DbError::from)?;
        statement
            .query_map(params![wallet_id], |row| {
                Ok(DappGenesisRow {
                    origin: row.get(0)?,
                    genesis_wallet_id: row.get(1)?,
                    public_key: row.get(2)?,
                    connected_at: row.get(3)?,
                })
            })
            .map_err(DbError::from)?
            .collect::<Result<_, _>>()
            .map_err(DbError::from)
    })
}

/// Connect `origin` to `wallet_id` with `extensions` and no others, keeping
/// when it first connected.
pub(crate) fn dapp_connection_save(
    database: &WalletDatabase,
    wallet_id: &str,
    origin: &str,
    extensions: &[u32],
) -> Result<(), DbError> {
    with_conn(database, |conn| {
        let tx = conn.unchecked_transaction().map_err(DbError::from)?;
        tx.execute(
            "INSERT OR IGNORE INTO dapp_connections (wallet_id, origin, connected_at)
             VALUES (?1, ?2, ?3)",
            params![wallet_id, origin, now_secs()],
        )
        .map_err(DbError::from)?;
        tx.execute(
            "DELETE FROM dapp_extensions WHERE wallet_id = ?1 AND origin = ?2",
            params![wallet_id, origin],
        )
        .map_err(DbError::from)?;
        for cip in extensions {
            tx.execute(
                "INSERT INTO dapp_extensions (wallet_id, origin, cip) VALUES (?1, ?2, ?3)",
                params![wallet_id, origin, cip],
            )
            .map_err(DbError::from)?;
        }
        tx.commit().map_err(DbError::from)
    })
}

/// The origins `wallet_id` is connected to, the latest first.
pub(crate) fn dapp_connections_for_wallet(
    database: &WalletDatabase,
    wallet_id: &str,
) -> Result<Vec<DappConnectionRow>, DbError> {
    with_conn(database, |conn| {
        let mut statement = conn
            .prepare(
                "SELECT c.origin, c.connected_at, e.cip
                 FROM dapp_connections AS c
                 LEFT JOIN dapp_extensions AS e
                     ON e.wallet_id = c.wallet_id AND e.origin = c.origin
                 WHERE c.wallet_id = ?1
                 ORDER BY c.connected_at DESC, c.origin, e.cip",
            )
            .map_err(DbError::from)?;
        let rows = statement
            .query_map(params![wallet_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<u32>>(2)?,
                ))
            })
            .map_err(DbError::from)?;
        let mut connections: Vec<DappConnectionRow> = Vec::new();
        for row in rows {
            let (origin, connected_at, cip) = row.map_err(DbError::from)?;
            match connections.last_mut() {
                Some(last) if last.origin == origin => last.extensions.extend(cip),
                _ => connections.push(DappConnectionRow {
                    origin,
                    connected_at,
                    extensions: cip.into_iter().collect(),
                }),
            }
        }
        Ok(connections)
    })
}

/// Disconnect `origin` from `wallet_id`, its extensions and its Genesis
/// wallet with it.
pub(crate) fn dapp_connection_delete(
    database: &WalletDatabase,
    wallet_id: &str,
    origin: &str,
) -> Result<(), DbError> {
    with_conn(database, |conn| {
        let tx = conn.unchecked_transaction().map_err(DbError::from)?;
        for table in [
            "dapp_extensions",
            "dapp_genesis_wallets",
            "dapp_connections",
        ] {
            tx.execute(
                &format!("DELETE FROM {table} WHERE wallet_id = ?1 AND origin = ?2"),
                params![wallet_id, origin],
            )
            .map_err(DbError::from)?;
        }
        tx.commit().map_err(DbError::from)
    })
}
