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

/// The send a row holds, which this build reads and vouches for.
fn read_send(payload: &str) -> Result<StoredSend, DbError> {
    let stored = StoredSend::decode(payload).map_err(DbError::from)?;
    stored
        .validate()
        .map_err(|e| DbError::Corrupt(e.to_string()))?;
    Ok(stored)
}

/// Take the writer before reading: a deferred WAL snapshot cannot upgrade
/// after another process commits, even with a busy timeout.
fn immediate(conn: &rusqlite::Connection) -> Result<rusqlite::Transaction<'_>, DbError> {
    rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
        .map_err(DbError::from)
}

pub(crate) fn send_load(database: &WalletDatabase, id: &str) -> Result<StoredSend, DbError> {
    with_conn(database, |conn| {
        let payload: String = conn
            .query_row(
                "SELECT payload FROM send_artifacts WHERE id=?1",
                [id],
                |r| r.get(0),
            )
            .map_err(|e| DbError::Invalid(format!("Transaction artifact not found: {e}")))?;
        read_send(&payload)
    })
}

/// Write `stored` over the revision before it, or as a new row, with the
/// receipts that arrived for it since. A row another process moved on, or
/// deleted, is refused.
fn write_send(conn: &rusqlite::Connection, stored: &StoredSend) -> Result<(), DbError> {
    let mut stored = stored.clone();
    let previous: Option<String> = conn
        .query_row(
            "SELECT payload FROM send_artifacts WHERE id=?1",
            [&stored.view.id],
            |r| r.get(0),
        )
        .optional()
        .map_err(DbError::from)?;
    if let Some(previous) = previous {
        let previous = StoredSend::decode(&previous).map_err(DbError::from)?;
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
fn holder_of(conn: &rusqlite::Connection, resource: &str) -> Result<Option<Holder>, DbError> {
    let row: Option<(String, String, bool)> = conn
        .prepare_cached(&format!(
            "SELECT a.id, a.payload, {UNSUBMITTED} FROM send_reservations r
             JOIN send_artifacts a ON a.id=r.artifact_id WHERE r.resource=?1"
        ))
        .map_err(DbError::from)?
        .query_row([resource], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .optional()
        .map_err(DbError::from)?;
    let Some((id, payload, unsubmitted)) = row else {
        return Ok(None);
    };
    match read_send(&payload) {
        Ok(stored) => Ok(Some(Holder::Send(Box::new(stored)))),
        Err(_) if unsubmitted => {
            release(conn, &id)?;
            Ok(None)
        }
        Err(_) => Ok(Some(Holder::Unreadable(id))),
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
    with_conn(database, |conn| {
        let tx = immediate(conn)?;
        write_send(&tx, stored)?;
        for resource in reservations
            .iter()
            .map(|reservation| reservation.key(stored.view.chain_id))
        {
            let free = match holder_of(&tx, &resource)? {
                None => true,
                Some(Holder::Send(previous)) => {
                    previous.view.id == stored.view.id
                        || permits_evm_replacement(stored, &previous)
                        || permits_utxo_replacement(stored, &previous)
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
        write_send(conn, stored)?;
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
    with_conn(database, |conn| {
        let tx = immediate(conn)?;
        let payload: Option<String> = tx
            .query_row(
                &format!(
                    "SELECT a.payload FROM send_artifacts a
                     WHERE a.id=?1 AND a.revision=?2 AND (?3 OR {UNSUBMITTED})"
                ),
                params![id, revision, cannot_land],
                |row| row.get(0),
            )
            .optional()
            .map_err(DbError::from)?;
        let discarded = read_send(&payload.ok_or_else(|| DbError::Invalid(CHANGED.into()))?)?;
        let mut held: std::collections::HashSet<String> = tx
            .prepare("SELECT resource FROM send_reservations WHERE artifact_id=?1")
            .map_err(DbError::from)?
            .query_map([id], |row| row.get(0))
            .map_err(DbError::from)?
            .collect::<Result<_, _>>()
            .map_err(DbError::from)?;
        release(&tx, id)?;
        tx.execute("DELETE FROM send_artifacts WHERE id=?1", [id])
            .map_err(DbError::from)?;
        if !held.is_empty() {
            let mut others = tx
                .prepare(
                    "SELECT a.payload FROM send_artifacts a
                     LEFT JOIN history_records h ON h.id = a.id
                     WHERE json_extract(a.payload, '$.view.wallet_id') = ?1
                       AND json_extract(a.payload, '$.view.chain_id') = ?2
                       AND json_extract(a.payload, '$.view.stage') = 'Signed'
                       AND coalesce(json_extract(h.payload, '$.status'), 'pending') <> 'failed'
                     ORDER BY a.rowid DESC",
                )
                .map_err(DbError::from)?;
            let others = others
                .query_map(
                    params![discarded.view.wallet_id, discarded.view.chain_id],
                    |row| row.get::<_, String>(0),
                )
                .map_err(DbError::from)?;
            for payload in others {
                // A row this build cannot read says nothing of what it
                // consumes, and cannot be sent from here.
                let Ok(other) = read_send(&payload.map_err(DbError::from)?) else {
                    continue;
                };
                for reservation in other.reservations().unwrap_or_default() {
                    let resource = reservation.key(other.view.chain_id);
                    if held.remove(&resource) {
                        reserve(&tx, &resource, &other.view.id)?;
                    }
                }
            }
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
    with_conn(database, |conn| {
        let mut holders = std::collections::HashMap::new();
        for resource in resources {
            let id = match holder_of(conn, resource)? {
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
            if sequence >= from && holder_of(conn, &resource)?.is_some() {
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
    with_conn(database, |conn| {
        let mut stmt = conn
            .prepare(
                "SELECT a.payload FROM send_artifacts a
                 LEFT JOIN history_records h ON h.id = a.id
                 WHERE json_extract(a.payload, '$.view.wallet_id') = ?1
                   AND json_extract(a.payload, '$.view.chain_id') = ?2
                   AND json_extract(a.payload, '$.view.stage') = 'Signed'
                   AND json_array_length(a.payload, '$.view.attempts') > 0
                   AND NOT EXISTS (
                       SELECT 1 FROM json_each(a.payload, '$.view.attempts')
                       WHERE json_extract(value, '$.outcome') = 'Accepted')
                   AND coalesce(json_extract(h.payload, '$.status'), 'pending') = 'pending'
                 ORDER BY a.rowid DESC",
            )
            .map_err(DbError::from)?;
        let rows = stmt
            .query_map(params![wallet, chain], |row| row.get::<_, String>(0))
            .map_err(DbError::from)?;
        let mut sends = Vec::new();
        for row in rows {
            if let Ok(stored) = read_send(&row.map_err(DbError::from)?) {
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
    with_conn(database, |conn| {
        let tx = immediate(conn)?;
        let payload: String = tx
            .query_row(
                "SELECT payload FROM send_artifacts WHERE id=?1",
                [id],
                |r| r.get(0),
            )
            .map_err(DbError::from)?;
        let mut stored = StoredSend::decode(&payload).map_err(DbError::from)?;
        merge_receipts(&mut stored.icp_staking_receipts, &[receipt])?;
        stored
            .validate()
            .map_err(|e| DbError::Invalid(e.to_string()))?;
        tx.execute(
            "UPDATE send_artifacts SET payload=?2 WHERE id=?1",
            params![id, serde_json::to_string(&stored).map_err(DbError::from)?],
        )
        .map_err(DbError::from)?;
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
/// good one. It stays on disk. What it reserves stays reserved only while
/// it may be on the network ([`holder_of`]).
pub(crate) fn send_list(database: &WalletDatabase) -> Result<Vec<StoredSend>, DbError> {
    with_conn(database, |conn| {
        let mut stmt = conn
            .prepare("SELECT payload FROM send_artifacts ORDER BY rowid DESC")
            .map_err(DbError::from)?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(DbError::from)?;
        let mut sends = Vec::new();
        for row in rows {
            if let Ok(stored) = read_send(&row.map_err(DbError::from)?) {
                sends.push(stored);
            }
        }
        Ok(sends)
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

/// The wallet's signed sends on `chain`, which decide what it can still
/// spend. A row this build cannot read fails the read, unless nothing was
/// submitted of it: it can never be sent from here, so it spends nothing.
pub(crate) fn signed_sends_for_wallet(
    database: &WalletDatabase,
    chain: crate::registry::Chain,
    wallet: &str,
) -> Result<Vec<StoredSend>, DbError> {
    with_conn(database, |conn| {
        let mut stmt = conn
            .prepare(&format!(
                "SELECT a.payload, {UNSUBMITTED} FROM send_artifacts a
                 WHERE json_extract(a.payload, '$.view.chain_id') = ?1
                   AND json_extract(a.payload, '$.view.wallet_id') = ?2
                   AND json_extract(a.payload, '$.view.stage') = 'Signed'"
            ))
            .map_err(DbError::from)?;
        let rows = stmt
            .query_map(params![chain, wallet], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?))
            })
            .map_err(DbError::from)?;
        let mut sends = Vec::new();
        for row in rows {
            let (payload, unsubmitted) = row.map_err(DbError::from)?;
            match read_send(&payload) {
                Ok(stored) => sends.push(stored),
                Err(_) if unsubmitted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(sends)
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

/// A Bitcoin replacement takes over the outpoints of the transaction its
/// operation names: of the same wallet and network, spending every input
/// it spent, for a higher fee.
fn permits_utxo_replacement(next: &StoredSend, prior: &StoredSend) -> bool {
    use crate::send::stages::{PreparedPayload, WalletOperation};
    let (PreparedPayload::AccountTransfer(next_tx), PreparedPayload::AccountTransfer(prior_tx)) =
        (&next.prepared, &prior.prepared)
    else {
        return false;
    };
    let Some(WalletOperation::ReplaceTransaction { replaced, .. }) = &next.view.operation else {
        return false;
    };
    let outpoints = |tx: &crate::send::account_utxo::PreparedAccountTransfer| {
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
        && outpoints(prior_tx).is_subset(&outpoints(next_tx))
        && next_tx.fee > prior_tx.fee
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
            },
            prepared: PreparedPayload::IcpStaking(prepared),
            submission: None,
            signed_digest: None,
            substrate_verified_through: None,
            icp_staking_receipts: vec![],
        };
        fn refresh(stored: &mut StoredSend) {
            stored.view.prepared_fields =
                crate::send::prepared_fields::prepared_fields(&stored.prepared).unwrap();
            stored.view.review_digest = stored.digest().unwrap();
            stored.signed_digest = stored.submission_digest().unwrap();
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
        // say, and passed over when it says nothing was.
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
        }
    }
}
