//! What a store this build cannot read still says of its wallets.
//!
//! Every read here opens the file read-only, so it creates, adds and repairs
//! nothing, and goes as far as the file lets it: a part that does not read is
//! absent. A failure that may pass — a lock, a withheld file — is an error
//! instead, so a wallet it hides is never taken for one that is not there.
use super::error::DbError;
use crate::registry::Chain;
use rusqlite::{Connection, OpenFlags, OptionalExtension};

/// What `error` says is wrong with what the file holds, damaged or in another
/// build's shape; `None` for one that may pass.
///
/// `SQLITE_ERROR`, which `SqlInputError` also is, is SQLite refusing a
/// statement. Core's are fixed text, so it refuses one for a table or column
/// the file lacks, or for JSON that does not parse, and does so each time.
pub(crate) fn content_fault(error: &rusqlite::Error) -> Option<String> {
    use rusqlite::{Error, ffi};
    match error {
        // Without the statement, which its own words repeat in full.
        Error::SqlInputError { msg, .. } => Some(msg.clone()),
        Error::FromSqlConversionFailure(..)
        | Error::IntegralValueOutOfRange(..)
        | Error::InvalidColumnType(..)
        | Error::Utf8Error(..) => Some(error.to_string()),
        Error::SqliteFailure(code, _) => matches!(
            code.extended_code & 0xff,
            ffi::SQLITE_ERROR | ffi::SQLITE_CORRUPT | ffi::SQLITE_NOTADB
        )
        .then(|| error.to_string()),
        _ => None,
    }
}

/// A wallet's row, each part absent where the row does not say it.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct StoredWallet {
    pub id: String,
    pub name: Option<String>,
    pub chain_id: Option<Chain>,
    pub address: Option<String>,
    pub derivation_path: Option<String>,
}

/// The wallets a store names.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct StoredWallets {
    /// The rows of `wallets` that read.
    pub wallets: Vec<StoredWallet>,
    /// Whether those are all of them.
    pub complete: bool,
    /// Wallets another table names and `wallets` does not: ones whose row is
    /// lost, or removed ones that left something behind.
    pub mentioned: Vec<String>,
    /// Wallets removed, or cut off while importing, whose secrets are still
    /// due for deletion.
    pub removed: Vec<String>,
}

/// The table, then its index: damage to one leaves the other readable, and
/// they name the same wallets in a table that is whole.
const WALLETS: [&str; 2] = ["wallets NOT INDEXED", "wallets"];

pub(crate) fn stored_wallets(path: &str) -> Result<StoredWallets, DbError> {
    let conn = open_read_only(path)?;
    // The first is not sorted: a sort returns nothing until it has read all.
    let (mut ids, table_whole) = texts(&conn, "SELECT id FROM wallets NOT INDEXED")?;
    let (indexed, index_whole) = texts(&conn, "SELECT id FROM wallets ORDER BY id")?;
    let complete = table_whole
        && index_whole
        && ids.len() == indexed.len()
        && indexed.iter().all(|id| ids.contains(id));
    ids.extend(indexed);
    let mut seen = std::collections::HashSet::new();
    ids.retain(|id| seen.insert(id.clone()));
    let (removed, _) = texts(&conn, "SELECT wallet_id FROM wallet_secret_deletions")?;
    let (tables, _) = texts(
        &conn,
        "SELECT DISTINCT entry.name FROM sqlite_schema AS entry
         JOIN pragma_table_info(entry.name) AS field
         WHERE entry.type = 'table' AND field.name = 'wallet_id'",
    )?;
    let mut mentioned: Vec<String> = Vec::new();
    for table in tables {
        let query = format!(
            "SELECT DISTINCT wallet_id FROM \"{}\" WHERE wallet_id IS NOT NULL",
            table.replace('"', "\"\"")
        );
        mentioned.extend(texts(&conn, &query)?.0);
    }
    mentioned.sort();
    mentioned.dedup();
    mentioned.retain(|id| !ids.contains(id) && !removed.contains(id));
    let wallets = ids
        .iter()
        .map(|id| row(&conn, id))
        .collect::<Result<_, _>>()?;
    Ok(StoredWallets {
        wallets,
        complete,
        mentioned,
        removed,
    })
}

/// What the store at `path` says of the wallet `id`.
pub(crate) fn stored_wallet(path: &str, id: &str) -> Result<StoredWallet, DbError> {
    row(&open_read_only(path)?, id)
}

fn open_read_only(path: &str) -> Result<Connection, DbError> {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(|source| {
        DbError::Open {
            path: path.to_string(),
            source,
        }
    })
}

/// The texts `query` returns, up to where the file stops it, and whether that
/// is all of them.
fn texts(conn: &Connection, query: &str) -> Result<(Vec<String>, bool), DbError> {
    let mut found = Vec::new();
    let mut whole = true;
    let read = (|| {
        let mut statement = conn.prepare(query)?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            match row.get(0) {
                Ok(text) => found.push(text),
                Err(_) => whole = false,
            }
        }
        Ok(())
    })();
    match read {
        Ok(()) => Ok((found, whole)),
        Err(error) if content_fault(&error).is_some() => Ok((found, false)),
        Err(error) => Err(error.into()),
    }
}

fn row(conn: &Connection, id: &str) -> Result<StoredWallet, DbError> {
    let payload: serde_json::Value = column(conn, "payload", id)?
        .and_then(|payload| serde_json::from_str(&payload).ok())
        .unwrap_or_default();
    let text = |field: &str| payload[field].as_str().map(str::to_string);
    let said = |text: Option<String>| text.filter(|text| !text.trim().is_empty());
    Ok(StoredWallet {
        id: id.to_string(),
        name: said(column(conn, "name", id)?).or_else(|| said(text("name"))),
        chain_id: serde_json::from_value(payload["chainId"].clone()).ok(),
        address: said(text("address")),
        derivation_path: said(text("derivationPath")),
    })
}

/// One column of a wallet's row, read apart from the others: a long payload
/// runs over onto pages of its own, and damage there leaves the name.
fn column(conn: &Connection, column: &str, id: &str) -> Result<Option<String>, DbError> {
    for source in WALLETS {
        let query = format!("SELECT {column} FROM {source} WHERE id = ?1");
        match conn.query_row(&query, [id], |row| row.get(0)).optional() {
            Ok(Some(text)) => return Ok(Some(text)),
            Ok(None) => {}
            Err(error) if content_fault(&error).is_some() => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(None)
}
