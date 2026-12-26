use super::send_key::SendKey;
use super::*;
use crate::send::reservation::Reservation;
use crate::send::stages::StoredSend;
use crate::wallet_db::error::DbError;
use rusqlite::OptionalExtension;

/// A row of `send_artifacts`, `a`, that nothing was ever submitted of: no
/// attempt recorded, no history record, and no earlier step of it on chain.
/// It reads the row's JSON alone, so it answers for a row that does not
/// decode too, and a row that does not say is not one.
const UNSUBMITTED: &str = "(json_type(a.payload, '$.view.attempts') IS 'array'
    AND json_array_length(a.payload, '$.view.attempts') = 0
    AND coalesce(json_array_length(a.payload, '$.icp_staking_receipts'), 0) = 0
    AND coalesce(json_array_length(a.payload, '$.prepared.IcpStaking.prior_calls'), 0) = 0
    AND NOT EXISTS (SELECT 1 FROM history_records h WHERE h.id = a.id))";

const CHANGED: &str = "Transaction changed concurrently; reload it before continuing";

/// The columns of `send_artifacts`, `a`, a [`Row`] reads.
const ROW: &str = "a.id, a.revision, a.payload,
    (SELECT m.mac FROM send_macs m WHERE m.artifact_id = a.id)";

/// A stored send as its row holds it, not vouched for yet.
struct Row {
    id: String,
    revision: u64,
    payload: String,
    mac: Option<String>,
}

impl Row {
    /// The row whose first columns are [`ROW`].
    fn of(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            revision: row.get(1)?,
            payload: row.get(2)?,
            mac: row.get(3)?,
        })
    }

    fn load(conn: &rusqlite::Connection, id: &str) -> rusqlite::Result<Self> {
        conn.query_row(
            &format!("SELECT {ROW} FROM send_artifacts a WHERE a.id=?1"),
            [id],
            Self::of,
        )
    }

    /// The send as this device stored it: one altered since, or that another
    /// device stored, has not the MAC of what it says.
    fn decode(&self, key: &SendKey) -> Result<StoredSend, DbError> {
        if !key.verifies(&self.id, self.revision, &self.payload, self.mac.as_deref()) {
            return Err(DbError::Corrupt(
                "Prepared transaction was altered; build and review again".into(),
            ));
        }
        StoredSend::decode(&self.payload).map_err(DbError::from)
    }

    /// The send as the row states it, whoever stored it.
    fn stated(&self) -> Result<StoredSend, DbError> {
        let stored = StoredSend::decode(&self.payload).map_err(DbError::from)?;
        stored
            .validate()
            .map_err(|e| DbError::Corrupt(e.to_string()))?;
        Ok(stored)
    }

    /// The send, which this device stored and this build vouches for.
    fn read(&self, key: &SendKey) -> Result<StoredSend, DbError> {
        let stored = self.decode(key)?;
        stored
            .validate()
            .map_err(|e| DbError::Corrupt(e.to_string()))?;
        Ok(stored)
    }
}

/// Store the MAC of the row `id`, which holds `payload` at `revision`.
fn write_mac(
    conn: &rusqlite::Connection,
    key: &SendKey,
    (id, revision, payload): (&str, u64, &str),
) -> Result<(), DbError> {
    conn.execute(
        "INSERT INTO send_macs(artifact_id,mac) VALUES(?1,?2)
         ON CONFLICT(artifact_id) DO UPDATE SET mac=excluded.mac",
        [id, &key.seal(id, revision, payload)?],
    )
    .map_err(DbError::from)?;
    Ok(())
}

/// Take the writer before reading: a deferred WAL snapshot cannot upgrade
/// after another process commits, even with a busy timeout.
fn immediate(conn: &rusqlite::Connection) -> Result<rusqlite::Transaction<'_>, DbError> {
    rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
        .map_err(DbError::from)
}

pub(crate) fn send_load(database: &WalletDatabase, id: &str) -> Result<StoredSend, DbError> {
    let key = database.send_keys.reading()?;
    with_conn(database, |conn| {
        Row::load(conn, id)
            .map_err(|e| DbError::Invalid(format!("Transaction artifact not found: {e}")))?
            .read(&key)
    })
}

/// `id`'s send as its row states it, whether or not this device stored it: no
/// row of a store moved to another device verifies there. For reading what
/// became of a submitted send, and for nothing else. Such a reading moves the
/// send's history record, which is as plain a row as this one: whoever could
/// write this one to have a send called failed could write that. What is
/// signed, submitted or shown as reviewed comes from [`send_load`], and
/// [`send_save`] writes over no row that fails its authentication.
pub(crate) fn send_load_stated(database: &WalletDatabase, id: &str) -> Result<StoredSend, DbError> {
    with_conn(database, |conn| {
        Row::load(conn, id)
            .map_err(|e| DbError::Invalid(format!("Transaction artifact not found: {e}")))?
            .stated()
    })
}

/// The last finalized block that was read for the Substrate send `id`, where
/// one was.
pub(crate) fn send_scanned_through(
    database: &WalletDatabase,
    id: &str,
) -> Result<Option<u64>, DbError> {
    with_conn(database, |conn| {
        conn.query_row(
            "SELECT through FROM send_scans WHERE artifact_id=?1",
            [id],
            |row| row.get(0),
        )
        .optional()
        .map_err(DbError::from)
    })
}

/// Store that every finalized block up to `through` was read for the
/// Substrate send `id`.
pub(crate) fn send_scanned(
    database: &WalletDatabase,
    id: &str,
    through: u64,
) -> Result<(), DbError> {
    with_conn(database, |conn| {
        conn.execute(
            "INSERT INTO send_scans(artifact_id,through) VALUES(?1,?2)
             ON CONFLICT(artifact_id) DO UPDATE SET through=max(through,excluded.through)",
            params![id, through],
        )
        .map_err(DbError::from)?;
        Ok(())
    })
}

/// Write `stored` over the revision before it, or as a new row, with the
/// receipts that arrived for it since. A row another process moved on, or
/// deleted, is refused.
fn write_send(
    conn: &rusqlite::Connection,
    key: &SendKey,
    stored: &StoredSend,
) -> Result<(), DbError> {
    let mut stored = stored.clone();
    let previous = Row::load(conn, &stored.view.id)
        .optional()
        .map_err(DbError::from)?;
    if let Some(previous) = previous {
        let previous = previous.decode(key)?;
        merge_receipts(
            &mut stored.icp_staking_receipts,
            &previous.icp_staking_receipts,
        )?;
    }
    stored
        .validate()
        .map_err(|e| DbError::Invalid(e.to_string()))?;
    let payload = serde_json::to_string(&stored).map_err(DbError::from)?;
    let changed = if stored.view.revision == 0 {
        conn.execute(
            "INSERT INTO send_artifacts(id,revision,payload) VALUES(?1,0,?2)",
            params![stored.view.id, payload],
        )
    } else {
        conn.execute(
            "UPDATE send_artifacts SET revision=?2,payload=?3 WHERE id=?1 AND revision=?4",
            params![
                stored.view.id,
                stored.view.revision,
                payload,
                stored.view.revision - 1
            ],
        )
    }
    .map_err(DbError::from)?;
    if changed != 1 {
        return Err(DbError::Invalid(CHANGED.into()));
    }
    write_mac(conn, key, (&stored.view.id, stored.view.revision, &payload))
}

/// Delete the wallet's unsigned transactions that do what `stored`, a newly
/// built one, does: the same operation, built again, takes the place of the
/// draft it was. Never one that something was submitted of, as a repaired
/// staking action.
fn replace_drafts(conn: &rusqlite::Connection, stored: &StoredSend) -> Result<(), DbError> {
    let Some(operation) = &stored.view.operation else {
        return Ok(());
    };
    conn.execute(
        &format!(
            "DELETE FROM send_artifacts AS a
             WHERE a.id <> ?1
               AND json_extract(a.payload, '$.view.wallet_id') = ?2
               AND json_extract(a.payload, '$.view.chain_id') = ?3
               AND json_extract(a.payload, '$.view.stage') = 'Prepared'
               AND json_extract(a.payload, '$.view.operation') = json(?4)
               AND NOT EXISTS (SELECT 1 FROM send_reservations r WHERE r.artifact_id = a.id)
               AND {UNSUBMITTED}"
        ),
        params![
            stored.view.id,
            stored.view.wallet_id,
            stored.view.chain_id,
            serde_json::to_string(operation).map_err(DbError::from)?
        ],
    )
    .map_err(DbError::from)?;
    Ok(())
}

/// The signed send a resource is reserved by.
enum Holder {
    Send(Box<StoredSend>),
    /// By its id: a row this build cannot read, and so cannot replace.
    Unreadable(String),
}

/// Who holds `resource`. A row this build cannot read can never be sent
/// from here: it holds what it reserves only when something was submitted
/// of it, or it does not say. One nothing was submitted of gives its
/// reservations back here, where they are in the way.
fn holder_of(
    conn: &rusqlite::Connection,
    key: &SendKey,
    resource: &str,
) -> Result<Option<Holder>, DbError> {
    let row: Option<(Row, bool)> = conn
        .prepare_cached(&format!(
            "SELECT {ROW}, {UNSUBMITTED} FROM send_reservations r
             JOIN send_artifacts a ON a.id=r.artifact_id WHERE r.resource=?1"
        ))
        .map_err(DbError::from)?
        .query_row([resource], |row| Ok((Row::of(row)?, row.get(4)?)))
        .optional()
        .map_err(DbError::from)?;
    let Some((row, unsubmitted)) = row else {
        return Ok(None);
    };
    match row.read(key) {
        Ok(stored) => Ok(Some(Holder::Send(Box::new(stored)))),
        Err(_) if unsubmitted => {
            release(conn, &row.id)?;
            Ok(None)
        }
        Err(_) => Ok(Some(Holder::Unreadable(row.id))),
    }
}

/// Free everything `artifact_id` reserves.
fn release(conn: &rusqlite::Connection, artifact_id: &str) -> Result<(), DbError> {
    conn.execute(
        "DELETE FROM send_reservations WHERE artifact_id=?1",
        [artifact_id],
    )
    .map_err(DbError::from)?;
    Ok(())
}

fn reserve(conn: &rusqlite::Connection, resource: &str, artifact_id: &str) -> Result<(), DbError> {
    conn.execute(
        "INSERT INTO send_reservations(resource,artifact_id) VALUES(?1,?2)
         ON CONFLICT(resource) DO UPDATE SET artifact_id=excluded.artifact_id",
        [resource, artifact_id],
    )
    .map_err(DbError::from)?;
    Ok(())
}

/// Compare-and-swap protects against another process signing the same artifact.
/// Reservations and the signed bytes commit together, before broadcast; each
/// is keyed on the artifact's own chain.
pub(crate) fn send_save(
    database: &WalletDatabase,
    stored: &StoredSend,
    reservations: &[Reservation],
) -> Result<(), DbError> {
    stored
        .validate()
        .map_err(|e| DbError::Invalid(e.to_string()))?;
    let key = database.send_keys.writing()?;
    with_conn(database, |conn| {
        let tx = immediate(conn)?;
        write_send(&tx, &key, stored)?;
        if stored.view.revision == 0 {
            replace_drafts(&tx, stored)?;
        }
        for resource in reservations
            .iter()
            .map(|reservation| reservation.key(stored.view.chain_id))
        {
            let free = match holder_of(&tx, &key, &resource)? {
                None => true,
                Some(Holder::Send(previous)) => {
                    previous.view.id == stored.view.id
                        || permits_evm_replacement(stored, &previous)
                        || permits_nonce_replacement(stored, &previous)
                        || permits_utxo_replacement(stored, &previous)
                        || permits_sui_cancel(stored, &previous)
                        || permits_monero_cancel(stored, &previous)
                }
                Some(Holder::Unreadable(id)) => id == stored.view.id,
            };
            if !free {
                return Err(DbError::Invalid("Transaction input is already reserved by another signed transaction; a replacement names the transaction it replaces and pays a higher fee".into()));
            }
            reserve(&tx, &resource, &stored.view.id)?;
        }
        tx.commit().map_err(DbError::from)
    })
}

/// Store that `stored` is about to be submitted, before anything is sent:
/// the attempts it now lists, as its next revision, and `record`, the
/// history row that follows it from here, in one transaction. So a send with
/// no attempt recorded is one no node was given, whatever interrupts it. A
/// send deleted or moved on since it was read is refused, and so is one a
/// receipt settled meanwhile.
pub(crate) fn send_begin_submission(
    database: &WalletDatabase,
    stored: &StoredSend,
    record: &crate::store::persistence_models::TransactionRecord,
) -> Result<(), DbError> {
    let key = database.send_keys.writing()?;
    history_update_chain_checked(database, stored.view.chain_id, |conn, rows| {
        let present: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM wallets WHERE id = ?1)",
                [&stored.view.wallet_id],
                |row| row.get(0),
            )
            .map_err(DbError::from)?;
        if !present {
            return Err(DbError::Invalid("wallet removed during submission".into()));
        }
        if rows.iter().any(|row| {
            row.id == record.id
                && row.status == crate::store::wallet_domain::TransactionStatus::Confirmed
        }) {
            return Err(DbError::Invalid("Transaction is already confirmed".into()));
        }
        write_send(conn, &key, stored)?;
        Ok((vec![record.clone()], ()))
    })
}

/// Delete the send `id` as it stands at `revision`, and give back what it
/// reserves, in one transaction: it can never be submitted from here again.
/// Only one that nothing was submitted of, unless the caller proved that the
/// network can no longer include it (`cannot_land`).
///
/// A replacement took over what the send it replaces reserved, and that
/// send may still be sent: each resource goes to the newest of the wallet's
/// other signed sends that consumes it and has not failed, or is freed.
pub(crate) fn send_discard(
    database: &WalletDatabase,
    id: &str,
    revision: u64,
    cannot_land: bool,
) -> Result<(), DbError> {
    let key = database.send_keys.reading()?;
    with_conn(database, |conn| {
        let tx = immediate(conn)?;
        tx.query_row(
            &format!(
                "SELECT {ROW} FROM send_artifacts a
                 WHERE a.id=?1 AND a.revision=?2 AND (?3 OR {UNSUBMITTED})"
            ),
            params![id, revision, cannot_land],
            Row::of,
        )
        .optional()
        .map_err(DbError::from)?
        .ok_or_else(|| DbError::Invalid(CHANGED.into()))?
        .read(&key)?;
        delete_send(&tx, &key, id)?;
        tx.commit().map_err(DbError::from)
    })
}

/// Delete the row `id`, which this build cannot read ([`UnreadableRow`]),
/// and give back what it reserves. `false`, and nothing deleted, when
/// something was submitted of it that has not settled.
pub(crate) fn send_discard_unreadable(
    database: &WalletDatabase,
    id: &str,
) -> Result<bool, DbError> {
    let key = database.send_keys.reading()?;
    with_conn(database, |conn| {
        let tx = immediate(conn)?;
        let (row, discardable) = tx
            .query_row(
                &format!(
                    "SELECT {ROW}, {UNSUBMITTED} OR {} FROM send_artifacts a WHERE a.id=?1",
                    settled("a")
                ),
                [id],
                |row| Ok((Row::of(row)?, row.get::<_, bool>(4)?)),
            )
            .map_err(|e| DbError::Invalid(format!("Transaction artifact not found: {e}")))?;
        if row.read(&key).is_ok() {
            return Err(DbError::Invalid(CHANGED.into()));
        }
        if discardable {
            delete_send(&tx, &key, id)?;
            tx.commit().map_err(DbError::from)?;
        }
        Ok(discardable)
    })
}

/// Delete the row `id`. Each resource it reserves goes to the newest of its
/// wallet's other signed sends on its network that consumes it and has not
/// failed, or is freed.
fn delete_send(conn: &rusqlite::Connection, key: &SendKey, id: &str) -> Result<(), DbError> {
    let mut held: std::collections::HashSet<String> = conn
        .prepare("SELECT resource FROM send_reservations WHERE artifact_id=?1")
        .map_err(DbError::from)?
        .query_map([id], |row| row.get(0))
        .map_err(DbError::from)?
        .collect::<Result<_, _>>()
        .map_err(DbError::from)?;
    if !held.is_empty() {
        let mut others = conn
            .prepare(&format!(
                "SELECT {ROW} FROM send_artifacts a
                 JOIN send_artifacts gone ON gone.id = ?1
                 LEFT JOIN history_records h ON h.id = a.id
                 WHERE a.id <> gone.id
                   AND json_extract(a.payload, '$.view.wallet_id')
                       = json_extract(gone.payload, '$.view.wallet_id')
                   AND json_extract(a.payload, '$.view.chain_id')
                       = json_extract(gone.payload, '$.view.chain_id')
                   AND json_extract(a.payload, '$.view.stage') = 'Signed'
                   AND coalesce(json_extract(h.payload, '$.status'), 'pending') <> 'failed'
                 ORDER BY a.rowid DESC"
            ))
            .map_err(DbError::from)?;
        let others = others.query_map([id], Row::of).map_err(DbError::from)?;
        for row in others {
            // A row this build cannot read says nothing of what it consumes,
            // and cannot be sent from here.
            let Ok(other) = row.map_err(DbError::from)?.read(key) else {
                continue;
            };
            for reservation in other.reservations().unwrap_or_default() {
                let resource = reservation.key(other.view.chain_id);
                if held.remove(&resource) {
                    reserve(conn, &resource, &other.view.id)?;
                }
            }
        }
    }
    release(conn, id)?;
    conn.execute("DELETE FROM send_artifacts WHERE id=?1", [id])
        .map_err(DbError::from)?;
    Ok(())
}

/// Whether the network is done with the send of the row `alias` of
/// `send_artifacts`, as its history record says: it confirmed, or it failed
/// for a reason that lets no block include it any more, which for one that
/// another transaction took the place of is that one confirming.
fn settled(alias: &str) -> String {
    format!(
        "coalesce((SELECT CASE json_extract(h.payload, '$.status')
             WHEN 'confirmed' THEN 1
             WHEN 'failed' THEN
                 json_extract(h.payload, '$.failureReason.kind')
                     IN ('executionFailed', 'expired', 'nonceUsedElsewhere')
                 OR EXISTS (SELECT 1 FROM history_records w
                     WHERE w.wallet_id = h.wallet_id AND w.chain_id = h.chain_id
                       AND lower(w.tx_hash)
                           = lower(json_extract(h.payload, '$.failureReason.transactionHash'))
                       AND json_extract(w.payload, '$.status') = 'confirmed')
             END FROM history_records h WHERE h.id = {alias}.id), 0)"
    )
}

/// How long a finished send is kept after its last submission, in seconds:
/// a week, past which no node still offers a coin it spent, and nobody has
/// the page that sent it open.
const KEEP_FINISHED: f64 = 7.0 * 86_400.0;

/// Delete the sends nothing needs any more, with what they reserve; their
/// history records stay. A send is needed until the network is done with it
/// ([`settled`]) and [`KEEP_FINISHED`] has passed, and longer when:
///
/// - another submitted send of its wallet on its network is open, which may
///   be settled by what this one spent;
/// - it staked: the wallet's positions and a stake's repair are read from
///   it;
/// - it is a Monero payment, whose proof takes its keys, or an MWEB one,
///   whose coins a scan from the start finds unspent until it catches up;
/// - it executed a Safe transaction, and the wallet still holds a multisig
///   session that says so by it.
pub(crate) fn sends_prune(database: &WalletDatabase, now: f64) -> Result<(), DbError> {
    with_conn(database, |conn| {
        let tx = immediate(conn)?;
        let finished: Vec<String> = tx
            .prepare(&format!(
                "SELECT a.id FROM send_artifacts a
                 WHERE {}
                   AND json_extract(a.payload, '$.view.staking') IS NULL
                   AND json_type(a.payload, '$.prepared.Monero') IS NULL
                   AND json_type(a.payload, '$.prepared.LitecoinMweb') IS NULL
                   AND coalesce(
                       (SELECT max(json_extract(value, '$.attempted_at'))
                        FROM json_each(a.payload, '$.view.attempts')),
                       json_extract(a.payload, '$.view.created_at')) < ?1
                   AND NOT (coalesce(json_extract(a.payload, '$.view.operation.kind'), '')
                                = 'execute_safe'
                            AND EXISTS (SELECT 1 FROM multisig_sessions s
                                WHERE s.wallet_id = json_extract(a.payload, '$.view.wallet_id')))
                   AND NOT EXISTS (SELECT 1 FROM send_artifacts open
                       WHERE json_extract(open.payload, '$.view.wallet_id')
                                 = json_extract(a.payload, '$.view.wallet_id')
                         AND json_extract(open.payload, '$.view.chain_id')
                                 = json_extract(a.payload, '$.view.chain_id')
                         AND json_extract(open.payload, '$.view.stage') = 'Signed'
                         AND json_array_length(open.payload, '$.view.attempts') > 0
                         AND NOT {})",
                settled("a"),
                settled("open")
            ))
            .map_err(DbError::from)?
            .query_map([now - KEEP_FINISHED], |row| row.get(0))
            .map_err(DbError::from)?
            .collect::<Result<_, _>>()
            .map_err(DbError::from)?;
        for id in finished {
            release(&tx, &id)?;
            tx.execute("DELETE FROM send_artifacts WHERE id=?1", [&id])
                .map_err(DbError::from)?;
        }
        tx.commit().map_err(DbError::from)
    })
}

/// Which signed send holds each of `resources`, by its id; one nothing
/// holds is not in the answer.
pub(crate) fn send_reservation_holders(
    database: &WalletDatabase,
    resources: &[String],
) -> Result<std::collections::HashMap<String, String>, DbError> {
    let key = database.send_keys.reading()?;
    with_conn(database, |conn| {
        let mut holders = std::collections::HashMap::new();
        for resource in resources {
            let id = match holder_of(conn, &key, resource)? {
                None => continue,
                Some(Holder::Send(stored)) => stored.view.id,
                Some(Holder::Unreadable(id)) => id,
            };
            holders.insert(resource.clone(), id);
        }
        Ok(holders)
    })
}

/// The sequence numbers from `from` on that signed sends of `sender` on
/// `chain` reserve.
pub(crate) fn send_held_sequences(
    database: &WalletDatabase,
    chain: crate::registry::Chain,
    sender: &str,
    from: u64,
) -> Result<Vec<u64>, DbError> {
    let prefix = Reservation::sequences_of(chain, sender);
    let key = database.send_keys.reading()?;
    with_conn(database, |conn| {
        let resources: Vec<String> = conn
            .prepare_cached(
                "SELECT resource FROM send_reservations
                 WHERE resource > ?1 AND substr(resource, 1, length(?1)) = ?1",
            )
            .map_err(DbError::from)?
            .query_map([&prefix], |row| row.get(0))
            .map_err(DbError::from)?
            .collect::<Result<_, _>>()
            .map_err(DbError::from)?;
        let mut held = Vec::new();
        for resource in resources {
            let sequence: u64 = resource[prefix.len()..]
                .parse()
                .map_err(|_| DbError::Corrupt(format!("reserved sequence {resource}")))?;
            if sequence >= from && holder_of(conn, &key, &resource)?.is_some() {
                held.push(sequence);
            }
        }
        Ok(held)
    })
}

/// The wallet's signed sends on `chain` that were submitted and whose fate
/// nobody knows: no node said it took one, and its record has not settled.
/// A row this build cannot read is left out; it says nothing of what it
/// paid.
pub(crate) fn sends_of_unknown_outcome(
    database: &WalletDatabase,
    chain: crate::registry::Chain,
    wallet: &str,
) -> Result<Vec<StoredSend>, DbError> {
    let key = database.send_keys.reading()?;
    with_conn(database, |conn| {
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {ROW} FROM send_artifacts a
                 LEFT JOIN history_records h ON h.id = a.id
                 WHERE json_extract(a.payload, '$.view.wallet_id') = ?1
                   AND json_extract(a.payload, '$.view.chain_id') = ?2
                   AND json_extract(a.payload, '$.view.stage') = 'Signed'
                   AND json_array_length(a.payload, '$.view.attempts') > 0
                   AND NOT EXISTS (
                       SELECT 1 FROM json_each(a.payload, '$.view.attempts')
                       WHERE json_extract(value, '$.outcome') = 'Accepted')
                   AND coalesce(json_extract(h.payload, '$.status'), 'pending') = 'pending'
                 ORDER BY a.rowid DESC"
            ))
            .map_err(DbError::from)?;
        let rows = stmt
            .query_map(params![wallet, chain], Row::of)
            .map_err(DbError::from)?;
        let mut sends = Vec::new();
        for row in rows {
            if let Ok(stored) = row.map_err(DbError::from)?.read(&key) {
                sends.push(stored);
            }
        }
        Ok(sends)
    })
}

/// Free everything `artifact_id` reserves. The artifact itself stays.
pub(crate) fn send_release_reservations(
    database: &WalletDatabase,
    artifact_id: &str,
) -> Result<(), DbError> {
    with_conn(database, |conn| release(conn, artifact_id))
}

/// Free what sends that can no longer confirm reserve, in the caller's
/// transaction: the `resources` the confirmed send `winner` spends pass to
/// it from whichever of `lost` holds them, and everything else `lost`
/// holds is freed. The artifacts themselves stay.
pub(crate) fn send_release_lost(
    conn: &rusqlite::Connection,
    winner: &str,
    resources: &[String],
    lost: &[String],
) -> Result<(), DbError> {
    let mut keep = conn
        .prepare_cached(
            "UPDATE send_reservations SET artifact_id=?1 WHERE resource=?2 AND artifact_id=?3",
        )
        .map_err(DbError::from)?;
    let mut free = conn
        .prepare_cached("DELETE FROM send_reservations WHERE artifact_id=?1")
        .map_err(DbError::from)?;
    for id in lost {
        for resource in resources {
            keep.execute(params![winner, resource, id])
                .map_err(DbError::from)?;
        }
        free.execute([id]).map_err(DbError::from)?;
    }
    Ok(())
}

/// The wallets on `chain` with a signed send that reserves something and
/// whose history record is not confirmed, or that has none.
pub(crate) fn send_wallets_with_unconfirmed_reservations(
    database: &WalletDatabase,
    chain: crate::registry::Chain,
) -> Result<Vec<String>, DbError> {
    with_conn(database, |conn| {
        let mut stmt = conn
            .prepare(
                "SELECT DISTINCT json_extract(a.payload, '$.view.wallet_id')
                 FROM send_reservations r
                 JOIN send_artifacts a ON a.id = r.artifact_id
                 LEFT JOIN history_records h ON h.id = a.id
                 WHERE json_extract(a.payload, '$.view.chain_id') = ?1
                   AND (h.id IS NULL OR json_extract(h.payload, '$.status') <> 'confirmed')",
            )
            .map_err(DbError::from)?;
        stmt.query_map(params![chain], |row| row.get(0))
            .map_err(DbError::from)?
            .collect::<Result<_, _>>()
            .map_err(DbError::from)
    })
}

/// Execution proofs merge in their own atomic transaction without changing the
/// immutable review revision. A later ordinary artifact save also merges them,
/// so parallel endpoint responses cannot overwrite one another's checkpoints.
pub(crate) fn send_record_icp_receipt(
    database: &WalletDatabase,
    id: &str,
    receipt: crate::send::icp_staking::IcpStakingReceipt,
) -> Result<(), DbError> {
    receipt
        .validate()
        .map_err(|e| DbError::Invalid(e.to_string()))?;
    let key = database.send_keys.writing()?;
    with_conn(database, |conn| {
        let tx = immediate(conn)?;
        let row = Row::load(&tx, id).map_err(DbError::from)?;
        let mut stored = row.decode(&key)?;
        merge_receipts(&mut stored.icp_staking_receipts, &[receipt])?;
        stored
            .validate()
            .map_err(|e| DbError::Invalid(e.to_string()))?;
        let payload = serde_json::to_string(&stored).map_err(DbError::from)?;
        tx.execute(
            "UPDATE send_artifacts SET payload=?2 WHERE id=?1",
            [id, &payload],
        )
        .map_err(DbError::from)?;
        write_mac(&tx, &key, (id, row.revision, &payload))?;
        tx.commit().map_err(DbError::from)
    })
}
fn merge_receipts(
    into: &mut Vec<crate::send::icp_staking::IcpStakingReceipt>,
    incoming: &[crate::send::icp_staking::IcpStakingReceipt],
) -> Result<(), DbError> {
    for receipt in incoming {
        if let Some(existing) = into.iter().find(|r| r.request_id == receipt.request_id) {
            if existing.canister != receipt.canister
                || existing.kind != receipt.kind
                || existing.reply_hex != receipt.reply_hex
            {
                return Err(DbError::Corrupt(
                    "Conflicting certified ICP execution proofs".into(),
                ));
            }
        } else {
            into.push(receipt.clone());
        }
    }
    Ok(())
}

/// Every stored send this build can read and vouch for, newest first.
///
/// A row that does not decode, or fails its integrity check — written by
/// another build, or altered — is left out rather than failing the list: it
/// is never offered to resume or sign, and one bad row does not hide every
/// good one. It stays on disk, and [`sends_unreadable`] names it. What it
/// reserves stays reserved only while it may be on the network
/// ([`holder_of`]).
pub(crate) fn send_list(database: &WalletDatabase) -> Result<Vec<StoredSend>, DbError> {
    let key = database.send_keys.reading()?;
    with_conn(database, |conn| {
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {ROW} FROM send_artifacts a ORDER BY a.rowid DESC"
            ))
            .map_err(DbError::from)?;
        let rows = stmt.query_map([], Row::of).map_err(DbError::from)?;
        let mut sends = Vec::new();
        for row in rows {
            if let Ok(stored) = row.map_err(DbError::from)?.read(&key) {
                sends.push(stored);
            }
        }
        Ok(sends)
    })
}

/// A stored send this build cannot read or vouch for. Its wallet and network
/// are what the row says, which nothing vouches for.
#[derive(Debug, PartialEq)]
pub(crate) struct UnreadableRow {
    pub id: String,
    pub wallet_id: Option<String>,
    pub chain_id: Option<String>,
    /// It reserves a coin, a nonce or a sequence no other send may use.
    pub holds: bool,
    /// Nothing was submitted of it, or the network is done with it
    /// ([`settled`]), so [`send_discard_unreadable`] deletes it.
    pub discardable: bool,
}

/// The stored sends [`send_list`] leaves out, newest first.
pub(crate) fn sends_unreadable(database: &WalletDatabase) -> Result<Vec<UnreadableRow>, DbError> {
    let key = database.send_keys.reading()?;
    with_conn(database, |conn| {
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {ROW},
                    CASE json_type(a.payload, '$.view.wallet_id')
                        WHEN 'text' THEN json_extract(a.payload, '$.view.wallet_id') END,
                    CASE json_type(a.payload, '$.view.chain_id')
                        WHEN 'text' THEN json_extract(a.payload, '$.view.chain_id') END,
                    EXISTS (SELECT 1 FROM send_reservations r WHERE r.artifact_id = a.id),
                    {UNSUBMITTED} OR {}
                 FROM send_artifacts a ORDER BY a.rowid DESC",
                settled("a")
            ))
            .map_err(DbError::from)?;
        let rows = stmt
            .query_map([], |row| {
                let unreadable = UnreadableRow {
                    id: row.get(0)?,
                    wallet_id: row.get(4)?,
                    chain_id: row.get(5)?,
                    holds: row.get(6)?,
                    discardable: row.get(7)?,
                };
                Ok((Row::of(row)?, unreadable))
            })
            .map_err(DbError::from)?;
        let mut unreadable = Vec::new();
        for row in rows {
            let (row, described) = row.map_err(DbError::from)?;
            if row.read(&key).is_err() {
                unreadable.push(described);
            }
        }
        Ok(unreadable)
    })
}

/// A submitted send that executes a Safe transaction.
#[derive(Debug, PartialEq)]
pub(crate) struct SafeExecution {
    /// The send's id.
    pub id: String,
    /// The hash of the Safe transaction it executes.
    pub executed: String,
    /// The hash of the transaction executing it.
    pub hash: String,
}

/// The submitted sends that execute Safe transactions, newest first. Read
/// from the row's own fields, so one this build cannot decode still counts:
/// left out, its Safe transaction would be executed again.
pub(crate) fn safe_executions(database: &WalletDatabase) -> Result<Vec<SafeExecution>, DbError> {
    with_conn(database, |conn| {
        conn.prepare(&format!(
            "SELECT a.id, json_extract(a.payload, '$.view.operation.transaction'),
                    json_extract(a.payload, '$.view.transaction_hash')
             FROM send_artifacts a
             WHERE json_extract(a.payload, '$.view.operation.kind') = 'execute_safe'
               AND NOT {UNSUBMITTED}
             ORDER BY a.rowid DESC"
        ))
        .map_err(DbError::from)?
        .query_map([], |r| {
            Ok(SafeExecution {
                id: r.get(0)?,
                executed: r.get(1)?,
                hash: r.get(2)?,
            })
        })
        .map_err(DbError::from)?
        .collect::<Result<_, _>>()
        .map_err(DbError::from)
    })
}

/// A submitted send that cancels a multisig's pending operation.
#[derive(Debug, PartialEq)]
pub(crate) struct MultisigCancellation {
    /// The send's id.
    pub id: String,
    /// The multisig session whose operation it ends.
    pub session_id: String,
    /// That operation's timepoint, `height-index`.
    pub timepoint: String,
}

/// The submitted sends that cancel multisig operations, newest first. Read
/// from the row's own fields as [`safe_executions`] is: left out, the
/// operation would be cancelled again.
pub(crate) fn multisig_cancellations(
    database: &WalletDatabase,
) -> Result<Vec<MultisigCancellation>, DbError> {
    with_conn(database, |conn| {
        conn.prepare(&format!(
            "SELECT a.id, json_extract(a.payload, '$.view.operation.session_id'),
                    json_extract(a.payload, '$.view.operation.timepoint')
             FROM send_artifacts a
             WHERE json_extract(a.payload, '$.view.operation.kind') = 'cancel_multisig'
               AND NOT {UNSUBMITTED}
             ORDER BY a.rowid DESC"
        ))
        .map_err(DbError::from)?
        .query_map([], |r| {
            Ok(MultisigCancellation {
                id: r.get(0)?,
                session_id: r.get(1)?,
                timepoint: r.get(2)?,
            })
        })
        .map_err(DbError::from)?
        .collect::<Result<_, _>>()
        .map_err(DbError::from)
    })
}

/// The wallet's signed sends on `chain`, which decide what it can still
/// spend. A row this build cannot read fails the read, unless nothing was
/// submitted of it, as it can never be sent from here and spends nothing, or
/// its outcome is final and the network says what it spent.
pub(crate) fn signed_sends_for_wallet(
    database: &WalletDatabase,
    chain: crate::registry::Chain,
    wallet: &str,
) -> Result<Vec<StoredSend>, DbError> {
    let key = database.send_keys.reading()?;
    let mut sends = Vec::new();
    for (row, decides_nothing) in signed_rows(database, chain, wallet)? {
        match row.read(&key) {
            Ok(stored) => sends.push(stored),
            Err(_) if decides_nothing => {}
            Err(error) => return Err(error),
        }
    }
    Ok(sends)
}

/// The wallet's signed sends on `chain` as their rows state them, for
/// settling what the network says of them, as [`send_load_stated`] reads one.
/// One that does not decode does not keep the others from settling, and is
/// followed by its history record alone.
pub(crate) fn stated_signed_sends_for_wallet(
    database: &WalletDatabase,
    chain: crate::registry::Chain,
    wallet: &str,
) -> Result<Vec<StoredSend>, DbError> {
    Ok(signed_rows(database, chain, wallet)?
        .iter()
        .filter_map(|(row, _)| row.stated().ok())
        .collect())
}

/// The rows of the wallet's signed sends on `chain`, each with whether it
/// decides nothing: nothing was submitted of it, or it is settled.
fn signed_rows(
    database: &WalletDatabase,
    chain: crate::registry::Chain,
    wallet: &str,
) -> Result<Vec<(Row, bool)>, DbError> {
    with_conn(database, |conn| {
        conn.prepare(&format!(
            "SELECT {ROW}, {UNSUBMITTED} OR {} FROM send_artifacts a
             WHERE json_extract(a.payload, '$.view.chain_id') = ?1
               AND json_extract(a.payload, '$.view.wallet_id') = ?2
               AND json_extract(a.payload, '$.view.stage') = 'Signed'",
            settled("a")
        ))
        .map_err(DbError::from)?
        .query_map(params![chain, wallet], |row| {
            Ok((Row::of(row)?, row.get::<_, bool>(4)?))
        })
        .map_err(DbError::from)?
        .collect::<Result<_, _>>()
        .map_err(DbError::from)
    })
}

pub(crate) fn send_exists(database: &WalletDatabase, id: &str) -> Result<bool, DbError> {
    with_conn(database, |conn| {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM send_artifacts WHERE id=?1)",
            [id],
            |r| r.get(0),
        )
        .map_err(DbError::from)
    })
}

/// Which of `ids` have a send record: the transactions this device signed.
pub(crate) fn send_ids_among(
    database: &WalletDatabase,
    ids: &[&str],
) -> Result<std::collections::HashSet<String>, DbError> {
    with_conn(database, |conn| {
        let mut statement = conn
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM send_artifacts WHERE id=?1)")
            .map_err(DbError::from)?;
        let mut found = std::collections::HashSet::new();
        for id in ids {
            if statement
                .query_row([id], |row| row.get::<_, bool>(0))
                .map_err(DbError::from)?
            {
                found.insert((*id).to_string());
            }
        }
        Ok(found)
    })
}

fn permits_evm_replacement(next: &StoredSend, prior: &StoredSend) -> bool {
    use crate::send::stages::PreparedPayload;
    let (PreparedPayload::Evm(next_tx), PreparedPayload::Evm(prior_tx)) =
        (&next.prepared, &prior.prepared)
    else {
        return false;
    };
    let bumped = |new: u128, old: u128| {
        old.checked_add(old.div_ceil(10).max(1))
            .is_some_and(|minimum| new >= minimum)
    };
    next.request
        .evm_overrides
        .as_ref()
        .and_then(|o| o.nonce)
        .and_then(|n| u64::try_from(n).ok())
        == Some(next_tx.nonce)
        && next.view.wallet_id == prior.view.wallet_id
        && next.view.chain_id == prior.view.chain_id
        && next.view.sender.eq_ignore_ascii_case(&prior.view.sender)
        && next_tx.chain_id == prior_tx.chain_id
        && next_tx.nonce == prior_tx.nonce
        && bumped(next_tx.max_fee_per_gas, prior_tx.max_fee_per_gas)
        && bumped(
            next_tx.max_priority_fee_per_gas,
            prior_tx.max_priority_fee_per_gas,
        )
}

/// A Filecoin or Starknet replacement takes over the nonce of the send it
/// stands in for: of the same wallet and network, from the same account, at
/// the bid a node's pool takes it in the other's place at.
fn permits_nonce_replacement(next: &StoredSend, prior: &StoredSend) -> bool {
    use crate::send::stages::PreparedPayload;
    next.replaces_transaction()
        && next.view.wallet_id == prior.view.wallet_id
        && next.view.chain_id == prior.view.chain_id
        && match (&next.prepared, &prior.prepared) {
            (PreparedPayload::Filecoin(next), PreparedPayload::Filecoin(prior)) => {
                next.outbids(prior)
            }
            (PreparedPayload::Starknet(next), PreparedPayload::Starknet(prior)) => {
                next.outbids(prior)
            }
            _ => false,
        }
}

/// A replacement on a network of Bitcoin's family takes over the outpoints
/// of the transaction its operation names: of the same wallet and network,
/// spending every input it spent, and for a higher fee where nodes replace
/// by fee. Where they keep the first transaction they saw, no fee puts one
/// in another's place, and Kaspa's weigh the fee of each gram
/// ([`crate::send::kaspa::replacement_fee`]), of which a cancel has fewer.
fn permits_utxo_replacement(next: &StoredSend, prior: &StoredSend) -> bool {
    use crate::send::stages::{SpentCoins, WalletOperation};
    let (Some(next_tx), Some(prior_tx)) =
        (next.prepared.spent_coins(), prior.prepared.spent_coins())
    else {
        return false;
    };
    let Some(WalletOperation::ReplaceTransaction { replaced, .. }) = &next.view.operation else {
        return false;
    };
    let outpoints = |tx: &SpentCoins<'_>| {
        tx.inputs
            .iter()
            .map(|input| (input.utxo.txid, input.utxo.vout))
            .collect::<std::collections::BTreeSet<_>>()
    };
    prior
        .view
        .transaction_hash
        .as_deref()
        .is_some_and(|hash| hash.eq_ignore_ascii_case(replaced))
        && next.view.wallet_id == prior.view.wallet_id
        && next.view.chain_id == prior.view.chain_id
        && outpoints(&prior_tx).is_subset(&outpoints(&next_tx))
        && (next_tx.fee > prior_tx.fee || !next.view.chain_id.replaces_by_fee())
}

/// The cancel of a Sui send takes over the coins that pay the send's gas: of
/// the same wallet and network, paid with all of them and using nothing
/// else.
fn permits_sui_cancel(next: &StoredSend, prior: &StoredSend) -> bool {
    use crate::send::stages::{PreparedPayload, WalletOperation};
    let (
        PreparedPayload::SuiMerge(cancel),
        Some(WalletOperation::ReplaceTransaction {
            replaced,
            cancel: true,
            ..
        }),
    ) = (&next.prepared, &next.view.operation)
    else {
        return false;
    };
    prior.view.transaction_hash.as_ref() == Some(replaced)
        && next.view.wallet_id == prior.view.wallet_id
        && next.view.chain_id == prior.view.chain_id
        && cancel.merged.is_empty()
        && prior.prepared.sui_gas() == Some(cancel.gas.as_slice())
}

/// The cancel of a Monero send takes over the key images of the outputs the
/// send spends: of the same wallet and network, spending each of them and no
/// other.
fn permits_monero_cancel(next: &StoredSend, prior: &StoredSend) -> bool {
    use crate::send::stages::{PreparedPayload, WalletOperation};
    let (
        PreparedPayload::Monero(cancel),
        PreparedPayload::Monero(send),
        Some(WalletOperation::ReplaceTransaction {
            replaced,
            cancel: true,
            ..
        }),
    ) = (&next.prepared, &prior.prepared, &next.view.operation)
    else {
        return false;
    };
    let images = |spent: &[String]| {
        spent
            .iter()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
    };
    prior.view.transaction_hash.as_ref() == Some(replaced)
        && next.view.wallet_id == prior.view.wallet_id
        && next.view.chain_id == prior.view.chain_id
        && images(&cancel.input_key_images) == images(&send.input_key_images)
}

#[cfg(test)]
mod query_tests {
    use super::*;

    #[test]
    fn repaired_artifact_retains_its_reservation_while_other_artifacts_are_refused() {
        use crate::send::stages::{PreparedPayload, SendArtifact, SendArtifactReview, SendStage};
        let db = WalletDatabase::new(":memory:");
        let (key, prepared) = crate::send::icp_staking::tests::new_neuron_fixture();
        let recipient = prepared.funding.as_ref().unwrap().recipient.clone();
        let mut stored = StoredSend {
            view: SendArtifact {
                id: "repair".into(),
                revision: 0,
                stage: SendStage::Prepared,
                wallet_id: "wallet".into(),
                chain_id: crate::registry::Chain::Icp,
                sender: prepared.sender.clone(),
                recipient: recipient.clone(),
                amount: "1".into(),
                asset: "ICP".into(),
                symbol: "ICP".into(),
                staking: None,
                operation: None,
                created_at: 1.0,
                review_digest: String::new(),
                review: SendArtifactReview::default(),
                prepared_fields: Vec::new(),
                signing_payload_hex: String::new(),
                signed_payload: None,
                transaction_hash: None,
                attempts: vec![],
                selected_endpoints: vec![],
                memo: None,
                additional_payments: Vec::new(),
            },
            request: crate::send::SendExecutionRequest {
                chain_id: crate::registry::Chain::Icp,
                wallet_id: "wallet".into(),
                to_address: recipient,
                amount_str: "1".into(),
                contract_address: None,
                token_standard: None,
                token_decimals: None,
                fee_rate_svb: None,
                fee_sat: None,
                gas_budget: None,
                fee_amount: None,
                evm_overrides: None,
                memo: None,
                coins: Vec::new(),
                additional_payments: Vec::new(),
                fee_priority: None,
                expires_at: None,
                references: Vec::new(),
            },
            prepared: PreparedPayload::IcpStaking(prepared),
            submission: None,
            icp_staking_receipts: vec![],
        };
        fn refresh(stored: &mut StoredSend) {
            stored.view.prepared_fields =
                crate::send::prepared_fields::prepared_fields(&stored.prepared).unwrap();
            stored.view.review_digest = stored.digest().unwrap();
        }
        fn sign(stored: &mut StoredSend, key: &crate::send::keys::Secp256k1Key) {
            let PreparedPayload::IcpStaking(prepared) = &stored.prepared else {
                panic!("ICP")
            };
            let calls = prepared.sign(key).unwrap();
            let hash = calls.last().map(|call| call.request_id.clone());
            let payload = crate::send::payload::SignedPayload::IcpStaking(calls);
            stored.view.signed_payload = Some(payload.to_string());
            stored.submission = Some(crate::send::payload::PreparedSubmission {
                payload,
                transaction_hash: hash.clone(),
                nonce: None,
            });
            stored.view.stage = SendStage::Signed;
            stored.view.transaction_hash = hash;
            refresh(stored);
        }
        refresh(&mut stored);
        let reservations = stored.reservations().unwrap();
        assert!(matches!(reservations[..], [Reservation::IcpNeuron { .. }]));
        send_save(&db, &stored, &[]).unwrap();
        stored.view.revision = 1;
        sign(&mut stored, &key);
        send_save(&db, &stored, &reservations).unwrap();
        let Some(crate::send::payload::SignedPayload::IcpStaking(first)) =
            stored.submission.as_ref().map(|s| s.payload.clone())
        else {
            panic!("ICP staking signs ingress calls")
        };
        let PreparedPayload::IcpStaking(prepared) = &mut stored.prepared else {
            panic!("ICP")
        };
        prepared.completed_calls.push(first[0].clone());
        prepared.prior_calls = first;
        prepared.calls.remove(0);
        prepared.ingress_expiry_ns += 1;
        prepared.fee = 0;
        prepared.funding_confirmed_by_ledger = true;
        stored.view.revision = 2;
        stored.view.stage = SendStage::Prepared;
        stored.view.signed_payload = None;
        stored.view.transaction_hash = None;
        stored.submission = None;
        refresh(&mut stored);
        send_save(&db, &stored, &[]).unwrap();
        stored = send_load(&db, "repair").unwrap();
        stored.view.revision = 3;
        sign(&mut stored, &key);
        send_save(&db, &stored, &reservations).unwrap();
        assert_eq!(send_load(&db, "repair").unwrap().view.revision, 3);
        let mut conflicting = stored.clone();
        conflicting.view.id = "another-artifact".into();
        conflicting.view.revision = 0;
        refresh(&mut conflicting);
        assert!(send_save(&db, &conflicting, &conflicting.reservations().unwrap()).is_err());
        assert!(!send_exists(&db, "another-artifact").unwrap());

        // A row that is not a send, and a send altered after its review, are
        // left out of the list rather than failing it: the good one stays.
        let mut altered = stored.clone();
        altered.view.id = "altered".into();
        altered.view.amount = "2".into();
        with_conn(&db, |conn| {
            conn.execute("INSERT INTO send_artifacts VALUES ('garbage', 0, '{}')", [])
                .unwrap();
            conn.execute(
                "INSERT INTO send_artifacts VALUES ('altered', 0, ?1)",
                params![serde_json::to_string(&altered).unwrap()],
            )
            .unwrap();
            Ok::<_, DbError>(())
        })
        .unwrap();
        let listed: Vec<String> = send_list(&db)
            .unwrap()
            .into_iter()
            .map(|send| send.view.id)
            .collect();
        assert_eq!(listed, vec!["repair".to_string()]);
    }

    #[test]
    fn a_wallets_signed_sends_skip_unrelated_rows_and_refuse_an_unreadable_submitted_one() {
        let db = WalletDatabase::new(":memory:");
        with_conn(&db, |conn| {
            for (id, chain, sender, wallet, stage) in [
                ("other-chain", "base", "0xabc", "w", "Signed"),
                ("other-owner", "ethereum", "0xdef", "other", "Signed"),
                ("unsigned", "ethereum", "0xabc", "w", "Prepared"),
            ] {
                // Valid JSON but deliberately not a valid StoredSend: irrelevant
                // artifacts must not be deserialized or validated by a scoped read.
                let payload = serde_json::json!({"view": {
                    "chain_id": chain, "sender": sender, "wallet_id": wallet, "stage": stage,
                }}).to_string();
                conn.execute("INSERT INTO send_artifacts VALUES (?1, 0, ?2)", params![id, payload]).unwrap();
            }
            let plan: Vec<String> = conn.prepare("EXPLAIN QUERY PLAN SELECT a.payload FROM send_artifacts a WHERE json_extract(a.payload, '$.view.wallet_id') = 'w' AND json_extract(a.payload, '$.view.chain_id') = 'ethereum' AND json_extract(a.payload, '$.view.stage') = 'Signed'")
                .unwrap().query_map([], |r| r.get(3)).unwrap().map(Result::unwrap).collect();
            assert!(plan.iter().any(|line| line.contains("idx_send_wallet")), "{plan:?}");
            Ok::<_, DbError>(())
        }).unwrap();
        assert!(
            signed_sends_for_wallet(&db, crate::registry::Chain::Ethereum, "w")
                .unwrap()
                .is_empty()
        );
        // Signed, and unreadable: refused when it was submitted or does not
        // say, and passed over when it says nothing was. A settlement passes
        // over each.
        for (attempts, readable) in [("null", false), ("[{}]", false), ("[]", true)] {
            with_conn(&db, |conn| {
                conn.execute("UPDATE send_artifacts SET payload = json_set(payload, '$.view.stage', 'Signed', '$.view.attempts', json(?1)) WHERE id = 'unsigned'", [attempts]).unwrap();
                Ok::<_, DbError>(())
            }).unwrap();
            assert_eq!(
                signed_sends_for_wallet(&db, crate::registry::Chain::Ethereum, "w").is_ok(),
                readable,
                "{attempts}"
            );
            assert!(
                stated_signed_sends_for_wallet(&db, crate::registry::Chain::Ethereum, "w")
                    .unwrap()
                    .is_empty(),
                "{attempts}"
            );
        }
    }
}
