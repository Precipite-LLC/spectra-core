//! Settling a wallet's sends that share a nonce, on the EVM networks,
//! Filecoin and Starknet. A speed-up or a cancel is a second transaction at
//! the nonce of the send it replaces, and a network includes one transaction
//! of an account at each nonce: one of them can be mined, or a transaction
//! from outside the wallet, and never two.

use super::*;
use crate::api::lotus_json_rpc::LotusClient;
use crate::api::starknet_json_rpc::StarknetClient;
use crate::registry::PendingStatusPoll;
use crate::send::flow::EvmReceiptClassification;
use crate::send::stages::{PreparedPayload, StoredSend, SubmissionOutcome};
use crate::store::TransactionStatusChange;
use crate::store::persistence_models::{TransactionFailure, TransactionRecord};
use crate::store::wallet_domain::TransactionStatus;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// One of a wallet's submitted transactions.
#[derive(Debug, Clone)]
struct NonceSend {
    /// Lowercase: `0x`-prefixed, or a Filecoin message's CID.
    hash: String,
    /// What a node's pool compares it by with another at its nonce: the max
    /// fee a gas it was signed with, on Filecoin the premium, on Starknet the
    /// L2 gas price. `None` for one signed elsewhere.
    bid: Option<u128>,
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
    sends: Vec<NonceSend>,
}

/// What one server says used a group's nonce.
#[derive(Debug, Clone)]
enum NonceUse {
    /// Nothing, in any block of its that no longer changes.
    Unsettled,
    /// The send of this hash, which ran as this receipt says.
    Sent(String, EvmReceiptClassification),
    /// A transaction that is none of the group's sends.
    Elsewhere,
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
    /// Settle the wallets' sends on `chain` that share a nonce
    /// ([`settle_group`]), for the pending poll: after it has written what it
    /// read, with the further reads a group with a due record needs. `None`
    /// reads nothing: after a broadcast or a history merge.
    pub(in crate::service) async fn settle_nonce_sends(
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
        if !chain.is_evm() && !chain.replaces_at_nonce() {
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
            let next = match used.get(sender) {
                Some(next) => *next,
                None => {
                    let next = self.next_mined_nonce(chain, sender).await.ok();
                    used.insert(sender.clone(), next);
                    next
                }
            };
            if next.is_none_or(|next| next <= *nonce) {
                continue;
            }
            for send in &group.sends {
                if let Ok(Some(receipt)) =
                    self.nonce_send_status(chain, group, send, &records).await
                {
                    receipts.insert(send.hash.clone(), receipt);
                    break;
                }
            }
            if group
                .sends
                .iter()
                .any(|send| receipts.contains_key(&send.hash))
            {
                continue;
            }
            // None was read as mined, or servers do not agree on one: the
            // nonce itself says what became of them, once it is settled.
            match self.agreed_nonce_use(chain, group, sender, *nonce).await {
                Some(NonceUse::Sent(hash, receipt)) => _ = receipts.insert(hash, receipt),
                Some(NonceUse::Elsewhere) => _ = used_elsewhere.insert(index),
                Some(NonceUse::Unsettled) | None => {}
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

    /// The nonce `sender`'s next transaction takes, counting only those a
    /// block holds.
    async fn next_mined_nonce(
        &self,
        chain: Chain,
        sender: &str,
    ) -> Result<u64, SpectraBridgeError> {
        let endpoints = self
            .endpoints_for(chain, &[EndpointCapability::Verification])
            .await?;
        Ok(match chain.mainnet_counterpart() {
            Chain::Filecoin => LotusClient::new(endpoints)
                .fetch_actor(sender)
                .await?
                .map_or(0, |actor| actor.nonce),
            Chain::Starknet => {
                let sender = crate::derivation::starknet::decode_address(chain, sender)?;
                StarknetClient::new(endpoints).fetch_nonce(&sender).await?
            }
            _ => {
                EvmClient::new(endpoints, chain.evm_chain_id()?)
                    .fetch_latest_nonce(sender)
                    .await?
            }
        })
    }

    /// What became of `send`, of `group`, as the pending poll reads it, in
    /// the shape of an EVM receipt: `None` while no block holds it.
    async fn nonce_send_status(
        &self,
        chain: Chain,
        group: &NonceGroup,
        send: &NonceSend,
        records: &[TransactionRecord],
    ) -> Result<Option<EvmReceiptClassification>, SpectraBridgeError> {
        let PendingStatusPoll::TransactionStatus(api) = chain.pending_status_poll() else {
            return self
                .evm_send_status(chain, Some(&group.wallet), &send.hash)
                .await;
        };
        let record = records
            .iter()
            .find(|record| is_of(record, group, send))
            .ok_or_else(|| SpectraBridgeError::failure("Transaction not found."))?;
        Ok(as_receipt(
            self.fetch_pending_transaction_status(chain, api, record)
                .await?,
        ))
    }

    /// What `chain`'s servers agree used `nonce` of `sender`, the one
    /// `group`'s sends share ([`agreed_use`]). `None` while they do not, or
    /// too few of them answer.
    async fn agreed_nonce_use(
        &self,
        chain: Chain,
        group: &NonceGroup,
        sender: &str,
        nonce: u64,
    ) -> Option<NonceUse> {
        use crate::api::http::{server, servers};
        let configured = self
            .configured_chain_endpoints(chain, &[EndpointCapability::Verification])
            .await;
        let nodes: Vec<String> = self
            .network_checks
            .admit_agreeing(chain, configured)
            .await
            .ok()?
            .into_iter()
            .map(|node| node.url)
            .collect();
        let said = futures::future::join_all(nodes.iter().map(|node| async move {
            let used = nonce_use_at(chain, node.clone(), group, sender, nonce)
                .await
                .ok()?;
            Some((server(node), used))
        }))
        .await;
        agreed_use(
            &said.into_iter().flatten().collect::<Vec<_>>(),
            servers(&nodes).clamp(1, 2),
            group.sends.len() > 1,
        )
    }

    /// `wallet`'s sends on `chain` that have a record among `records`, by
    /// sender and nonce. Both come from what this wallet signed, stored with
    /// the send, or for an EVM send signed elsewhere from its record,
    /// which has them only once its signed bytes proved them
    /// (`record_proven_nonce`).
    async fn nonce_groups(
        &self,
        chain: Chain,
        wallet: String,
        records: &[TransactionRecord],
    ) -> Result<Vec<NonceGroup>, SpectraBridgeError> {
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
            let mut sends: BTreeMap<(String, u64), Vec<NonceSend>> = BTreeMap::new();
            let mut signed_here = HashSet::new();
            for stored in
                crate::wallet_db::readable_signed_sends_for_wallet(&database, chain, &wallet)?
            {
                let Some((at, send)) = signed_send(&stored) else {
                    continue;
                };
                signed_here.insert(send.hash.clone());
                if records.iter().any(|record| hash_of(record) == send.hash) {
                    sends.entry(at).or_default().push(send);
                }
            }
            // A row that fails its authentication, as in a store moved to
            // another device, is grouped by what its id vouches for. What it
            // says a node accepted is not that.
            for stored in crate::wallet_db::unauthenticated_signed_sends_for_wallet(
                &database, chain, &wallet,
            )? {
                let vouched = records.iter().any(|record| {
                    crate::service::pending_status::is_the_transaction_of(&stored, record)
                });
                let Some((at, send)) = signed_send(&stored).filter(|_| vouched) else {
                    continue;
                };
                signed_here.insert(send.hash.clone());
                sends.entry(at).or_default().push(NonceSend {
                    bid: None,
                    accepted: false,
                    ..send
                });
            }
            for record in records.iter().filter(|_| chain.is_evm()) {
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

/// What the one server `node` says used `nonce` of `sender`, for good. An
/// EVM node or a Starknet one that counts the nonce used and has none of
/// `group`'s sends says another transaction did. A Filecoin one names the
/// message, since not every one that lacks a message says it was not mined.
async fn nonce_use_at(
    chain: Chain,
    node: String,
    group: &NonceGroup,
    sender: &str,
    nonce: u64,
) -> Result<NonceUse, SpectraBridgeError> {
    let node = Arc::new(vec![node]);
    match chain.mainnet_counterpart() {
        Chain::Filecoin => {
            let node = LotusClient::new(node);
            let first = group
                .sends
                .iter()
                .map(|send| send.created_at)
                .fold(f64::INFINITY, f64::min);
            let Some(cid) = node
                .fetch_message_at_nonce(sender, nonce, first as u64)
                .await?
            else {
                return Ok(NonceUse::Unsettled);
            };
            if group.sends.iter().all(|send| send.hash != cid) {
                return Ok(NonceUse::Elsewhere);
            }
            let receipt = as_receipt(node.fetch_transaction_status(&cid).await?)
                .ok_or_else(|| SpectraBridgeError::failure("Message has no receipt here"))?;
            Ok(NonceUse::Sent(cid, receipt))
        }
        Chain::Starknet => {
            let node = StarknetClient::new(node);
            let sender = crate::derivation::starknet::decode_address(chain, sender)?;
            if node.fetch_settled_nonce(&sender).await? <= nonce {
                return Ok(NonceUse::Unsettled);
            }
            for send in &group.sends {
                let hash = crate::derivation::starknet::parse_felt(&send.hash)
                    .ok_or_else(|| SpectraBridgeError::failure("Invalid transaction hash"))?;
                if let Some(receipt) = as_receipt(node.fetch_transaction_status(&hash).await?) {
                    return Ok(NonceUse::Sent(send.hash.clone(), receipt));
                }
            }
            Ok(NonceUse::Elsewhere)
        }
        _ => {
            let node = EvmClient::new(node, chain.evm_chain_id()?);
            if node.fetch_settled_nonce(sender).await? <= nonce {
                return Ok(NonceUse::Unsettled);
            }
            for send in &group.sends {
                match node.fetch_receipt(&send.hash).await? {
                    Some(receipt) if receipt.is_confirmed => {
                        let receipt = crate::service::pending_status::evm_receipt_classification(
                            chain, receipt,
                        );
                        return Ok(NonceUse::Sent(send.hash.clone(), receipt));
                    }
                    Some(_) => return Ok(NonceUse::Unsettled),
                    None => {}
                }
            }
            Ok(NonceUse::Elsewhere)
        }
    }
}

/// What became of a group whose nonce `said`, one answer a server, was used
/// by; `None` keeps its sends as they are.
///
/// - A send that ran and paid is confirmed on one server's word, unless it is
///   `contested`: then it fails the others, which takes `needed` servers and
///   none that says otherwise.
/// - One that ran and failed, and a nonce another transaction used, both say
///   that none of the sends paid. `needed` servers saying either close them,
///   as the failed send where only one is named, once no server says that
///   one paid or that the nonce is unsettled.
fn agreed_use(said: &[(String, NonceUse)], needed: usize, contested: bool) -> Option<NonceUse> {
    let paid: Vec<(&String, &NonceUse)> = said
        .iter()
        .filter_map(|(_, used)| match used {
            NonceUse::Sent(hash, receipt) if !receipt.is_failed => Some((hash, used)),
            _ => None,
        })
        .collect();
    let agreed = said
        .iter()
        .map(|(server, _)| server)
        .collect::<BTreeSet<_>>()
        .len()
        >= needed;
    if let [(hash, used), others @ ..] = paid.as_slice() {
        let only = paid.len() == said.len() && others.iter().all(|(other, _)| other == hash);
        return (!contested || agreed && only).then(|| (*used).clone());
    }
    if !agreed
        || said
            .iter()
            .any(|(_, used)| matches!(used, NonceUse::Unsettled))
    {
        return None;
    }
    let failed: BTreeMap<&String, &NonceUse> = said
        .iter()
        .filter_map(|(_, used)| match used {
            NonceUse::Sent(hash, _) => Some((hash, used)),
            _ => None,
        })
        .collect();
    Some(match failed.into_values().collect::<Vec<_>>().as_slice() {
        [failed] => (*failed).clone(),
        _ => NonceUse::Elsewhere,
    })
}

/// A transaction's status in the shape of an EVM receipt: `None` while no
/// block holds it.
fn as_receipt(
    status: crate::api::transaction_status::TransactionStatus,
) -> Option<EvmReceiptClassification> {
    use crate::api::transaction_status::TransactionStatus as Sent;
    match status {
        Sent::Pending => None,
        Sent::Confirmed { succeeded, block } => Some(EvmReceiptClassification {
            is_confirmed: true,
            is_failed: !succeeded,
            block_number: block.and_then(|block| i64::try_from(block).ok()),
            cost: None,
        }),
    }
}

/// A stored send's sender and nonce, and what a settlement weighs of it. An
/// EVM send's are read from its signed bytes. `None` for a send of any other
/// kind, or EVM bytes that are not a transaction of its hash on its network.
fn signed_send(stored: &StoredSend) -> Option<((String, u64), NonceSend)> {
    let hash = stored.view.transaction_hash.as_deref()?;
    let (at, bid) = match &stored.prepared {
        PreparedPayload::Evm(_) => {
            let chain_id = stored.view.chain_id.evm_chain_id().ok()?;
            let raw = crate::service::owned_send::signed_evm_bytes(stored, hash).ok()?;
            let signed = crate::send::evm_signed::decode(&raw)
                .filter(|signed| signed.chain_id == chain_id)?;
            (
                (format!("0x{}", hex::encode(signed.sender)), signed.nonce),
                signed.fees.max_fee_per_gas_wei,
            )
        }
        PreparedPayload::Filecoin(message) => {
            ((message.sender.clone(), message.nonce), message.gas_premium)
        }
        PreparedPayload::Starknet(transfer) => (
            (
                crate::derivation::starknet::felt_hex(&transfer.sender),
                transfer.nonce,
            ),
            transfer.resource_bounds.l2_gas.max_price_per_unit,
        ),
        _ => return None,
    };
    Some((
        at,
        NonceSend {
            hash: hash.to_ascii_lowercase(),
            bid: Some(bid),
            accepted: stored
                .view
                .attempts
                .iter()
                .any(|attempt| attempt.outcome == SubmissionOutcome::Accepted),
            created_at: stored.view.created_at,
        },
    ))
}

fn foreign_send(record: &TransactionRecord) -> NonceSend {
    NonceSend {
        hash: hash_of(record),
        bid: None,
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
fn is_of(record: &TransactionRecord, group: &NonceGroup, send: &NonceSend) -> bool {
    record.wallet_id.as_deref() == Some(&group.wallet)
        && record.kind.is_submitted()
        && hash_of(record) == send.hash
}

/// Whether `record` says a block includes its transaction: confirmed, or
/// failed when it ran, which uses its nonce all the same.
pub(super) fn is_mined(record: &TransactionRecord) -> bool {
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
/// - None is, and `used_elsewhere`, by a transaction that is none of them:
///   every one is failed.
/// - None is, and the nonce is not used: the one a node accepted at the
///   highest bid stands, since a node's pool takes a transaction in another's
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
    let of = |send: &NonceSend| {
        rows.iter()
            .filter(|row| is_of(row, group, send))
            .collect::<Vec<_>>()
    };
    let mined: Vec<&NonceSend> = group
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
                        one.bid
                            .cmp(&other.bid)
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
                    .filter(|send| match send.bid {
                        Some(_) => send.bid <= standing.bid,
                        // Its bid is not known here; only a later send can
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
