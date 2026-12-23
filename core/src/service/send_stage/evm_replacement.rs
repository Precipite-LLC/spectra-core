//! Settling a wallet's EVM sends that share a nonce. A speed-up or a cancel
//! is a second transaction at the nonce of the send it replaces, and a
//! network includes one transaction of an account at each nonce: one of them
//! can be mined, or a transaction from outside the wallet, and never two.

use super::*;
use crate::send::flow::EvmReceiptClassification;
use crate::send::stages::{PreparedPayload, StoredSend, SubmissionOutcome};
use crate::store::TransactionStatusChange;
use crate::store::persistence_models::{TransactionFailure, TransactionRecord};
use crate::store::wallet_domain::TransactionStatus;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// One of a wallet's submitted EVM transactions.
#[derive(Debug, Clone)]
struct EvmSend {
    /// Lowercase, `0x`-prefixed.
    hash: String,
    /// The max fee a gas it was signed with. `None` for one signed
    /// elsewhere.
    max_fee: Option<u128>,
    /// Whether a node accepted it from here.
    accepted: bool,
    created_at: f64,
}

/// A wallet's sends from one address at one nonce.
#[derive(Debug, Clone)]
struct NonceGroup {
    wallet: String,
    /// The address and the nonce. `None` for a send signed elsewhere whose
    /// nonce no signed bytes have proven, which is alone in its group.
    at: Option<(String, u64)>,
    sends: Vec<EvmSend>,
}

/// Which groups a settlement weighs, and which it reads from the network.
#[derive(Clone, Copy)]
enum Scope<'a> {
    /// Every group of a wallet with a pending send, from the store alone.
    Stored,
    /// The same, reading each group that has a record among these, the ids
    /// the pending poll found due and has read.
    Due(&'a HashSet<String>),
    /// The one group holding this record, whose receipt was just read.
    Record(&'a TransactionRecord, Option<&'a EvmReceiptClassification>),
}

impl WalletService {
    /// Settle the wallet's EVM sends on `chain` that share a nonce
    /// ([`settle_group`]), for the pending poll: after it has written what it
    /// read, with the further reads a group with a due record needs. `None`
    /// reads nothing: after a broadcast or a history merge.
    pub(in crate::service) async fn settle_evm_sends(
        &self,
        chain: Chain,
        due: Option<&HashSet<String>>,
    ) -> Result<Vec<TransactionStatusChange>, SpectraBridgeError> {
        self.settle_nonces(chain, due.map_or(Scope::Stored, Scope::Due))
            .await
    }

    /// An explicit recheck of `record` where it is an EVM send: its receipt
    /// is read, and the sends at its nonce settled ([`settle_group`]).
    /// `None` on any other network. A failed read of its receipt leaves
    /// everything as it was; while it is pending its polling resumes.
    pub(in crate::service) async fn recheck_evm_send(
        &self,
        record: &TransactionRecord,
    ) -> Result<Option<TransactionStatusChange>, SpectraBridgeError> {
        let chain = record.chain_id;
        let (true, Some(hash)) = (chain.is_evm(), record.transaction_hash.clone()) else {
            return Ok(None);
        };
        let receipt = self
            .evm_send_status(chain, record.wallet_id.as_deref(), &hash)
            .await?;
        let changes = self
            .settle_nonces(chain, Scope::Record(record, receipt.as_ref()))
            .await?;
        let after = self
            .history_record(&record.id)
            .await?
            .ok_or_else(|| SpectraBridgeError::failure("Transaction not found."))?;
        if after.status == TransactionStatus::Pending {
            self.record_status_poll(
                record.id.clone(),
                crate::service::StatusPollOutcome::Pending,
            )
            .await;
        }
        Ok(Some(
            changes
                .into_iter()
                .find(|change| change.id == record.id)
                .unwrap_or_else(|| TransactionStatusChange {
                    id: record.id.clone(),
                    chain_id: chain,
                    transaction_hash: after.transaction_hash.clone(),
                    old_status: record.status,
                    new_status: after.status,
                    status_changed: record.status != after.status,
                    notify: false,
                }),
        ))
    }

    /// Settle the groups `scope` names: the reads it asks first, then every
    /// group's records in one write against the store as it is then.
    async fn settle_nonces(
        &self,
        chain: Chain,
        scope: Scope<'_>,
    ) -> Result<Vec<TransactionStatusChange>, SpectraBridgeError> {
        if !chain.is_evm() {
            return Ok(Vec::new());
        }
        let records: Vec<TransactionRecord> = self
            .fetch_all_history_records()
            .await?
            .into_iter()
            .filter(|record| record.chain_id == chain)
            .collect();
        let wallets: BTreeSet<String> = match scope {
            Scope::Record(record, _) => record.wallet_id.iter().cloned().collect(),
            Scope::Stored | Scope::Due(_) => records
                .iter()
                .filter(|record| {
                    record.kind.is_submitted() && record.status == TransactionStatus::Pending
                })
                .filter_map(|record| record.wallet_id.clone())
                .collect(),
        };
        let mut groups = Vec::new();
        for wallet in wallets {
            groups.extend(self.nonce_groups(chain, wallet, &records).await?);
        }
        if let Scope::Record(record, _) = scope {
            groups.retain(|group| group.sends.iter().any(|send| is_of(record, group, send)));
            if groups.is_empty() {
                groups.extend(unproven_group(record));
            }
        }
        if groups.is_empty() {
            return Ok(Vec::new());
        }

        let mut receipts: BTreeMap<String, EvmReceiptClassification> = BTreeMap::new();
        let mut used_elsewhere = BTreeSet::new();
        if let Scope::Record(record, Some(receipt)) = scope {
            receipts.insert(hash_of(record), receipt.clone());
        }
        // One read of each sender's nonce says whether any of its sends can
        // have been mined, before any receipt is read.
        let mut used: HashMap<String, Option<u64>> = HashMap::new();
        for (index, group) in groups.iter().enumerate() {
            let Some((sender, nonce)) = &group.at else {
                continue;
            };
            let rows = || {
                records
                    .iter()
                    .filter(|record| group.sends.iter().any(|send| is_of(record, group, send)))
            };
            let asked = match scope {
                Scope::Stored => false,
                Scope::Due(due) => rows().any(|record| due.contains(&record.id)),
                Scope::Record(_, receipt) => receipt.is_none(),
            };
            if !asked || rows().any(is_mined) {
                continue;
            }
            let client = EvmClient::new(
                self.endpoints_for(chain, &[EndpointCapability::Verification])
                    .await?,
                chain.evm_chain_id()?,
            );
            let next = match used.get(sender) {
                Some(next) => *next,
                None => {
                    let next = client.fetch_latest_nonce(sender).await.ok();
                    used.insert(sender.clone(), next);
                    next
                }
            };
            if next.is_none_or(|next| next <= *nonce) {
                continue;
            }
            let mut unread = false;
            for send in &group.sends {
                match self
                    .evm_send_status(chain, Some(&group.wallet), &send.hash)
                    .await
                {
                    Ok(Some(receipt)) => {
                        receipts.insert(send.hash.clone(), receipt);
                        break;
                    }
                    Ok(None) => {}
                    Err(_) => unread = true,
                }
            }
            if unread
                || group
                    .sends
                    .iter()
                    .any(|send| receipts.contains_key(&send.hash))
            {
                continue;
            }
            let hashes: Vec<String> = group.sends.iter().map(|send| send.hash.clone()).collect();
            // Two nodes have to say so, where the network has two.
            let configured = self
                .configured_chain_endpoints(chain, &[EndpointCapability::Verification])
                .await;
            let Ok(agreeing) = self.network_checks.admit_agreeing(chain, configured).await else {
                continue;
            };
            let nodes = agreeing.into_iter().map(|node| node.url).collect();
            if EvmClient::new(Arc::new(nodes), chain.evm_chain_id()?)
                .nonce_used_by_another(sender, *nonce, &hashes)
                .await
                .is_ok_and(|used| used)
            {
                used_elsewhere.insert(index);
            }
        }

        let database = self.bound_database().await?;
        let mut changes = tokio::task::spawn_blocking(move || {
            crate::wallet_db::history_update_chain(&database, chain, |mut rows| {
                let mut writes = Vec::new();
                let mut changes = Vec::new();
                for (index, group) in groups.iter().enumerate() {
                    let outcome =
                        settle_group(group, &rows, &receipts, used_elsewhere.contains(&index));
                    for row in &mut rows {
                        let Some(settled) = outcome.apply(group, row) else {
                            continue;
                        };
                        if outcome.is_final() && settled.status != row.status {
                            changes.push(TransactionStatusChange {
                                id: row.id.clone(),
                                chain_id: chain,
                                transaction_hash: row.transaction_hash.clone(),
                                old_status: row.status,
                                new_status: settled.status,
                                status_changed: true,
                                notify: false,
                            });
                        }
                        writes.push(settled.clone());
                        *row = settled;
                    }
                }
                Ok::<_, SpectraBridgeError>((writes, changes))
            })
        })
        .await??;
        self.record_status_changes(&mut changes).await;
        Ok(changes)
    }

    /// `wallet`'s sends on `chain` that have a record among `records`, by
    /// sender and nonce. Both come from the bytes this wallet signed, stored
    /// with the send, or for a send signed elsewhere from its record, which
    /// has them only once its signed bytes proved them
    /// (`record_proven_nonce`).
    async fn nonce_groups(
        &self,
        chain: Chain,
        wallet: String,
        records: &[TransactionRecord],
    ) -> Result<Vec<NonceGroup>, SpectraBridgeError> {
        let chain_id = chain.evm_chain_id()?;
        let records: Vec<TransactionRecord> = records
            .iter()
            .filter(|record| {
                record.wallet_id.as_deref() == Some(&wallet)
                    && record.kind.is_submitted()
                    && !hash_of(record).is_empty()
            })
            .cloned()
            .collect();
        let database = self.bound_database().await?;
        tokio::task::spawn_blocking(move || {
            let mut sends: BTreeMap<(String, u64), Vec<EvmSend>> = BTreeMap::new();
            let mut signed_here = HashSet::new();
            for stored in crate::wallet_db::signed_sends_for_wallet(&database, chain, &wallet)? {
                let Some((at, send)) = signed_send(&stored, chain_id) else {
                    continue;
                };
                signed_here.insert(send.hash.clone());
                if records.iter().any(|record| hash_of(record) == send.hash) {
                    sends.entry(at).or_default().push(send);
                }
            }
            for record in &records {
                let (Some(sender), Some(nonce)) = (
                    record.source_address.as_deref(),
                    record.nonce.and_then(|nonce| u64::try_from(nonce).ok()),
                ) else {
                    continue;
                };
                // Two records can be of one transaction.
                if signed_here.insert(hash_of(record)) {
                    sends
                        .entry((sender.to_ascii_lowercase(), nonce))
                        .or_default()
                        .push(foreign_send(record));
                }
            }
            Ok(sends
                .into_iter()
                .map(|(at, sends)| NonceGroup {
                    wallet: wallet.clone(),
                    at: Some(at),
                    sends,
                })
                .collect())
        })
        .await?
    }
}

/// A stored EVM send's sender and nonce, and what a settlement weighs of it,
/// from its signed bytes. `None` for any other send, or bytes that are not
/// a transaction of its hash on its network.
fn signed_send(stored: &StoredSend, chain_id: u64) -> Option<((String, u64), EvmSend)> {
    if !matches!(stored.prepared, PreparedPayload::Evm(_)) {
        return None;
    }
    let hash = stored.view.transaction_hash.as_deref()?;
    let raw = crate::service::owned_send::signed_evm_bytes(stored, hash).ok()?;
    let signed =
        crate::send::evm_signed::decode(&raw).filter(|signed| signed.chain_id == chain_id)?;
    Some((
        (format!("0x{}", hex::encode(signed.sender)), signed.nonce),
        EvmSend {
            hash: hash.to_ascii_lowercase(),
            max_fee: Some(signed.fees.max_fee_per_gas_wei),
            accepted: stored
                .view
                .attempts
                .iter()
                .any(|attempt| attempt.outcome == SubmissionOutcome::Accepted),
            created_at: stored.view.created_at,
        },
    ))
}

fn foreign_send(record: &TransactionRecord) -> EvmSend {
    EvmSend {
        hash: hash_of(record),
        max_fee: None,
        accepted: false,
        created_at: record.created_at_unix,
    }
}

/// `record` alone, for one whose nonce is not proven.
fn unproven_group(record: &TransactionRecord) -> Option<NonceGroup> {
    Some(NonceGroup {
        wallet: record.wallet_id.clone()?,
        at: None,
        sends: vec![foreign_send(record)],
    })
}

fn hash_of(record: &TransactionRecord) -> String {
    record
        .transaction_hash
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

/// Whether `record` is one of `send`, of `group`. A self-transfer's receive
/// is not.
fn is_of(record: &TransactionRecord, group: &NonceGroup, send: &EvmSend) -> bool {
    record.wallet_id.as_deref() == Some(&group.wallet)
        && record.kind.is_submitted()
        && hash_of(record) == send.hash
}

/// Whether `record` says a block includes its transaction: confirmed, or
/// failed when it ran, which uses its nonce all the same.
fn is_mined(record: &TransactionRecord) -> bool {
    match record.status {
        TransactionStatus::Confirmed => true,
        TransactionStatus::Failed => {
            record.failure_reason == Some(TransactionFailure::ExecutionFailed)
                || record.receipt_block_number.is_some()
        }
        TransactionStatus::Pending => false,
    }
}

/// What a group comes to.
enum Outcome {
    /// Nothing the store does not say already.
    Open,
    /// The send of this hash is mined, by its record or this receipt.
    Mined {
        winner: String,
        receipt: Option<EvmReceiptClassification>,
    },
    /// A transaction outside the wallet took the nonce.
    UsedElsewhere,
    /// None is mined, and a node accepted `standing` in place of `replaced`.
    Replaced {
        standing: String,
        replaced: BTreeSet<String>,
    },
}

/// Settle `group`, whose records are among `rows`.
///
/// - One is mined, by its record or a receipt: it is confirmed, or failed
///   when it ran, and every other is failed, replaced by it.
/// - None is, and `used_elsewhere`: every one is failed.
/// - None is, and the nonce is not used: the one a node accepted at the
///   highest fee stands, since a node's pool takes a transaction in another's
///   place only at a higher one, and each it outbids reads failed, replaced
///   by it. That is not final: the poll goes on reading them all while it is
///   pending.
/// - More than one is mined, which a network cannot hold: nothing changes.
fn settle_group(
    group: &NonceGroup,
    rows: &[TransactionRecord],
    receipts: &BTreeMap<String, EvmReceiptClassification>,
    used_elsewhere: bool,
) -> Outcome {
    let of = |send: &EvmSend| {
        rows.iter()
            .filter(|row| is_of(row, group, send))
            .collect::<Vec<_>>()
    };
    let mined: Vec<&EvmSend> = group
        .sends
        .iter()
        .filter(|send| receipts.contains_key(&send.hash) || of(send).into_iter().any(is_mined))
        .collect();
    match mined.as_slice() {
        [winner] => Outcome::Mined {
            winner: winner.hash.clone(),
            receipt: receipts.get(&winner.hash).cloned(),
        },
        [] if used_elsewhere => Outcome::UsedElsewhere,
        [] => {
            let closed = Some(TransactionFailure::NonceUsedElsewhere);
            if group
                .sends
                .iter()
                .flat_map(of)
                .any(|row| row.failure_reason == closed)
            {
                return Outcome::Open;
            }
            let Some(standing) =
                group
                    .sends
                    .iter()
                    .filter(|send| send.accepted)
                    .max_by(|one, other| {
                        one.max_fee
                            .cmp(&other.max_fee)
                            .then(one.created_at.total_cmp(&other.created_at))
                    })
            else {
                return Outcome::Open;
            };
            Outcome::Replaced {
                standing: standing.hash.clone(),
                replaced: group
                    .sends
                    .iter()
                    .filter(|send| send.hash != standing.hash)
                    .filter(|send| match send.max_fee {
                        Some(_) => send.max_fee <= standing.max_fee,
                        // Its fee is not known here; only a later send can
                        // have replaced it.
                        None => send.created_at < standing.created_at,
                    })
                    .map(|send| send.hash.clone())
                    .collect(),
            }
        }
        _ => Outcome::Open,
    }
}

impl Outcome {
    /// Whether it is the network's last word, which a front end reports.
    fn is_final(&self) -> bool {
        matches!(self, Self::Mined { .. } | Self::UsedElsewhere)
    }

    /// `row` as this outcome leaves it, where it is of `group` and changes.
    fn apply(&self, group: &NonceGroup, row: &TransactionRecord) -> Option<TransactionRecord> {
        let send = group.sends.iter().find(|send| is_of(row, group, send))?;
        let mut settled = row.clone();
        let mut fail = |reason: TransactionFailure| {
            settled.status = TransactionStatus::Failed;
            settled.failure_reason = Some(reason);
        };
        let replaced_by = |hash: &String| TransactionFailure::Replaced {
            transaction_hash: hash.clone(),
        };
        match self {
            Self::Open => return None,
            Self::Mined { winner, receipt } if send.hash == *winner => match receipt {
                Some(receipt) => apply_receipt(&mut settled, receipt),
                None if row.status == TransactionStatus::Confirmed => {
                    settled.failure_reason = None;
                }
                None if row.status == TransactionStatus::Failed => {
                    settled.failure_reason = Some(TransactionFailure::ExecutionFailed);
                }
                None => return None,
            },
            Self::Mined { winner, .. } => fail(replaced_by(winner)),
            Self::UsedElsewhere => fail(TransactionFailure::NonceUsedElsewhere),
            Self::Replaced { standing, replaced } if replaced.contains(&send.hash) => {
                fail(replaced_by(standing));
            }
            Self::Replaced { .. } => return None,
        }
        (settled != *row).then_some(settled)
    }
}

/// Write what `receipt` says to its send's record, as the pending poll does.
fn apply_receipt(row: &mut TransactionRecord, receipt: &EvmReceiptClassification) {
    row.status = TransactionStatus::executed(!receipt.is_failed);
    row.failure_reason = receipt
        .is_failed
        .then_some(TransactionFailure::ExecutionFailed);
    row.receipt_block_number = receipt.block_number.or(row.receipt_block_number);
    let cost = receipt
        .cost
        .as_ref()
        .and_then(|cost| cost.validated_for_chain(row.chain_id));
    // A rollup's cost is whole or unknown, never its execution part alone.
    if cost.is_some() || row.chain_id.evm_rollup_fee_model().is_some() {
        row.receipt_gas_used = cost.as_ref().map(|cost| cost.gas_used.clone());
        row.receipt_effective_gas_price_gwei = cost
            .as_ref()
            .map(|cost| cost.effective_gas_price_gwei.clone());
        row.receipt_network_fee = cost.as_ref().map(|cost| cost.network_fee.clone());
        row.confirmed_network_fee = cost.map(|cost| cost.network_fee);
    }
}

#[cfg(test)]
#[path = "../tests/send_stage_evm_replacement.rs"]
mod tests;
