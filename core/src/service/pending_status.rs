//! Polling a chain's pending transactions for a final status.
//!
//! How a chain resolves pending transactions is a registry fact, and it takes
//! a UTXO status endpoint, an exact transaction execution result, an EVM
//! receipt or finalized Substrate events. Core owns the store, the schedule and the
//! fetch, so it owns the loop; what comes back is what changed, which is what
//! a front end needs to write an event and a notification.

use crate::api::endpoint::{Endpoint, EndpointApi, EndpointCapability};
use crate::api::error::ApiError;
use crate::error::SpectraBridgeError;
use crate::registry::{Chain, PendingStatusPoll};
use crate::service::WalletService;
use crate::store::wallet_domain::TransactionStatus;
use crate::store::{ResolvedPendingStatus, TransactionStatusChange};

/// The stored records this chain's poll shape tracks.
///
/// A receive confirms on its own where `require_send_kind` says so.
/// Confirmed records never need automatic status polling.
fn tracked(
    records: &[crate::store::persistence_models::TransactionRecord],
    chain: Chain,
    poll: PendingStatusPoll,
) -> Vec<crate::store::persistence_models::TransactionRecord> {
    records
        .iter()
        .filter(|r| r.chain_id == chain)
        .filter(|r| needs_status_poll(r.kind, r.status, r.transaction_hash.as_deref(), poll))
        .cloned()
        .collect()
}

/// Shared by polling and pruning: a tracker lives as long as its transaction is tracked.
pub(super) fn needs_status_poll(
    kind: crate::store::wallet_domain::TransactionKind,
    status: crate::store::wallet_domain::TransactionStatus,
    hash: Option<&str>,
    poll: PendingStatusPoll,
) -> bool {
    use crate::store::wallet_domain::TransactionStatus as S;
    let sends_only = match poll {
        PendingStatusPoll::Utxo { require_send_kind } => require_send_kind,
        PendingStatusPoll::EvmReceipt
        | PendingStatusPoll::TransactionStatus(_)
        | PendingStatusPoll::SubstrateFinality => true,
        PendingStatusPoll::None => return false,
    };
    hash.is_some_and(|h| !h.trim().is_empty())
        && (!sends_only || kind.is_submitted())
        && status == S::Pending
}

/// What a UTXO status read says about one stored transaction, for the poll
/// and an explicit recheck alike. Confirmation depth and block height are
/// metadata of a confirmed transaction, not a polling threshold; a pending
/// one has neither, and an answer about another hash is no answer.
pub(super) fn utxo_resolution(
    record: &crate::store::persistence_models::TransactionRecord,
    status: crate::api::utxo::UtxoTxStatus,
) -> Result<ResolvedPendingStatus, SpectraBridgeError> {
    if record
        .transaction_hash
        .as_deref()
        .is_none_or(|hash| !status.txid.eq_ignore_ascii_case(hash))
    {
        return Err(SpectraBridgeError::failure(
            "Provider returned a different transaction hash.",
        ));
    }
    let (confirmations, receipt_block_number) = if status.confirmed {
        (
            status
                .confirmations
                .map(u32::try_from)
                .transpose()
                .map_err(|_| SpectraBridgeError::failure("Confirmation count is out of range."))?,
            status
                .block_height
                .map(i64::try_from)
                .transpose()
                .map_err(|_| SpectraBridgeError::failure("Block height is out of range."))?,
        )
    } else {
        (None, None)
    };
    Ok(ResolvedPendingStatus {
        id: record.id.clone(),
        status: if status.confirmed {
            TransactionStatus::Confirmed
        } else {
            TransactionStatus::Pending
        },
        confirmations,
        receipt_block_number,
        evm_receipt_cost: None,
    })
}

/// What a signed send's validity window says of a transaction its status
/// read did not find.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UnlandedSend {
    /// It may still land, or that it cannot is not yet proved.
    Open,
    /// Its window has passed, and a read made after that proves it never
    /// landed.
    Expired,
    /// A read made after its window found it after all.
    Landed(crate::api::transaction_status::TransactionStatus),
}

impl UnlandedSend {
    /// What `read` proves at one of `endpoints`: the first that finds the
    /// send landed and succeeded answers. That it never landed, or landed
    /// and failed, says a payment can be made again, so it takes two servers
    /// that say one or the other
    /// ([`race_agreed`](crate::api::http::race_agreed)).
    pub(super) async fn prove<F, Fut, E>(endpoints: &[String], read: F) -> Result<Self, E>
    where
        F: Fn(String) -> Fut,
        Fut: std::future::Future<Output = Result<Self, E>>,
        E: From<crate::api::error::ApiError>,
    {
        crate::api::http::race_agreed(endpoints, Self::unpaid, read).await
    }

    /// Whether it says that the payment was not made.
    fn unpaid(&self) -> bool {
        use crate::api::transaction_status::TransactionStatus;
        matches!(
            self,
            Self::Expired
                | Self::Landed(TransactionStatus::Confirmed {
                    succeeded: false,
                    ..
                })
        )
    }
}

#[derive(Debug, Clone, serde::Serialize, uniffi::Record)]
pub struct PendingMaintenanceFailure {
    pub chain_id: crate::registry::Chain,
    pub message: String,
}

#[derive(Debug, Clone, serde::Serialize, uniffi::Record)]
pub struct PendingMaintenanceResult {
    pub chains: Vec<Chain>,
    pub changes: Vec<TransactionStatusChange>,
    pub failures: Vec<PendingMaintenanceFailure>,
}

impl WalletService {
    /// The registry decides which stored records still need maintenance.
    pub async fn pending_maintenance_chains(&self) -> Result<Vec<Chain>, SpectraBridgeError> {
        let rows = self.fetch_all_history_records().await?;
        let mut chains = std::collections::BTreeSet::new();
        for r in rows {
            let chain = r.chain_id;
            if needs_status_poll(
                r.kind,
                r.status,
                r.transaction_hash.as_deref(),
                chain.pending_status_poll(),
            ) {
                chains.insert(chain);
            }
        }
        Ok(chains.into_iter().collect())
    }
}

impl WalletService {
    /// Run maintenance for the exact networks of stored transactions, independent
    /// of a front end's visible chain catalog. Keep successful changes when a
    /// different chain fails; provider failures retain their per-record backoff.
    pub async fn refresh_pending_transactions(
        &self,
    ) -> Result<PendingMaintenanceResult, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let this = &this;
            this.prune_status_trackers().await?;
            let chains = this.pending_maintenance_chains().await?;
            let outcomes = futures::future::join_all(
                chains
                    .iter()
                    .map(|&chain| this.poll_pending_transactions(chain)),
            )
            .await;
            let mut changes = Vec::new();
            let mut failures = Vec::new();
            for (chain_id, outcome) in chains.iter().zip(outcomes) {
                match outcome {
                    Ok(updated) => changes.extend(updated),
                    Err(error) => failures.push(PendingMaintenanceFailure {
                        chain_id: *chain_id,
                        message: error.to_string(),
                    }),
                }
            }
            Ok(PendingMaintenanceResult {
                chains,
                changes,
                failures,
            })
        })
        .await
    }

    /// Poll one chain's pending transactions and apply what came back.
    ///
    /// Returns what changed: enough for a caller to write an operational event
    /// and send a notification, which is the part that is genuinely a
    /// platform's. A transaction that is not due yet is skipped, a provider
    /// failure is recorded against the poll schedule rather than raised, and a
    /// chain the registry does not poll does nothing.
    pub async fn poll_pending_transactions(
        &self,
        chain: crate::registry::Chain,
    ) -> Result<Vec<TransactionStatusChange>, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let this = &this;
            let poll = chain.pending_status_poll();
            if matches!(poll, PendingStatusPoll::None) {
                return Ok(Vec::new());
            }
            // Trackers for records nothing polls any more go first: the set is read
            // from the store here rather than computed by a caller and sent over.
            this.prune_status_trackers().await?;

            let records = {
                let stored = this.fetch_all_history_records().await?;
                tracked(&stored, chain, poll)
            };
            if records.is_empty() {
                return Ok(Vec::new());
            }

            let due: std::collections::HashSet<String> = this
                .transactions_due_for_status_poll(
                    records.iter().map(|record| record.id.clone()).collect(),
                )
                .await
                .into_iter()
                .collect();

            // `tracked` selected records for this exact stored network. Settings
            // may have changed since submission and must not redirect old hashes.

            let mut resolutions = Vec::new();
            let mut unlanded = Vec::new();
            match poll {
                PendingStatusPoll::Utxo { .. } => {
                    for record in records.iter().filter(|r| due.contains(&r.id)) {
                        let resolved = this
                            .utxo_send_status(chain, record)
                            .await
                            .and_then(|status| utxo_resolution(record, status));
                        // Not found, or not read: a Zcash send whose expiry
                        // height has passed may be proved never to land, or
                        // be found by a server the status read does not ask.
                        let resolved = match resolved {
                            Err(error) => match this
                                .agreed_unlanded(chain, EndpointApi::Blockbook, record)
                                .await
                            {
                                Ok(UnlandedSend::Expired) => {
                                    unlanded.push(record.clone());
                                    continue;
                                }
                                Ok(UnlandedSend::Landed(
                                    crate::api::transaction_status::TransactionStatus::Confirmed {
                                        succeeded: true,
                                        block,
                                    },
                                )) => Ok(ResolvedPendingStatus {
                                    id: record.id.clone(),
                                    status: TransactionStatus::Confirmed,
                                    confirmations: None,
                                    receipt_block_number: block
                                        .and_then(|block| i64::try_from(block).ok()),
                                    evm_receipt_cost: None,
                                }),
                                _ => Err(error),
                            },
                            resolved => resolved,
                        };
                        match resolved {
                            Ok(resolution) => {
                                this.record_status_poll(
                                    record.id.clone(),
                                    if resolution.status == TransactionStatus::Confirmed {
                                        crate::service::StatusPollOutcome::Confirmed
                                    } else {
                                        crate::service::StatusPollOutcome::Pending
                                    },
                                )
                                .await;
                                resolutions.push(resolution);
                            }
                            Err(_) => {
                                this.record_status_poll(
                                    record.id.clone(),
                                    crate::service::StatusPollOutcome::Failed,
                                )
                                .await
                            }
                        }
                    }
                }
                PendingStatusPoll::EvmReceipt => {
                    for record in records.iter().filter(|r| due.contains(&r.id)) {
                        let Some(hash) = record.transaction_hash.clone() else {
                            continue;
                        };
                        match this
                            .evm_send_status(chain, record.wallet_id.as_deref(), &hash)
                            .await
                        {
                            // A node that answered "no receipt yet" is a pending
                            // poll, not a failed one.
                            Ok(None) => {
                                this.record_status_poll(
                                    record.id.clone(),
                                    crate::service::StatusPollOutcome::Pending,
                                )
                                .await
                            }
                            Ok(Some(classification)) => {
                                // A reverted receipt is a failure, not a
                                // confirmation: the history summary the other arm
                                // reads cannot tell the two apart.
                                let status = TransactionStatus::executed(!classification.is_failed);
                                this.record_status_poll(
                                    record.id.clone(),
                                    crate::service::StatusPollOutcome::Confirmed,
                                )
                                .await;
                                resolutions.push(ResolvedPendingStatus {
                                    id: record.id.clone(),
                                    status,
                                    confirmations: None,
                                    receipt_block_number: classification.block_number,
                                    evm_receipt_cost: classification.cost,
                                });
                            }
                            Err(_) => {
                                this.record_status_poll(
                                    record.id.clone(),
                                    crate::service::StatusPollOutcome::Failed,
                                )
                                .await
                            }
                        }
                    }
                }
                PendingStatusPoll::SubstrateFinality => {
                    for record in records.iter().filter(|r| due.contains(&r.id)) {
                        let Some(hash) = record.transaction_hash.as_deref() else {
                            continue;
                        };
                        match this.poll_substrate_artifact(chain, &record.id, hash).await {
                            Ok(Some(outcome)) => {
                                let Ok(block) = i64::try_from(outcome.block_number) else {
                                    this.record_status_poll(
                                        record.id.clone(),
                                        crate::service::StatusPollOutcome::Failed,
                                    )
                                    .await;
                                    continue;
                                };
                                this.record_status_poll(
                                    record.id.clone(),
                                    crate::service::StatusPollOutcome::Confirmed,
                                )
                                .await;
                                resolutions.push(ResolvedPendingStatus {
                                    id: record.id.clone(),
                                    status: TransactionStatus::executed(outcome.succeeded),
                                    confirmations: None,
                                    receipt_block_number: Some(block),
                                    evm_receipt_cost: None,
                                });
                            }
                            // Not found in any block the scan has covered:
                            // once that is every block its era allows, it
                            // may be proved never to land.
                            Ok(None) => {
                                use crate::api::transaction_status::TransactionStatus as Found;
                                let polled = match this
                                    .agreed_unlanded(chain, EndpointApi::SubstrateJsonRpc, record)
                                    .await
                                {
                                    Ok(UnlandedSend::Expired) => {
                                        unlanded.push(record.clone());
                                        continue;
                                    }
                                    Ok(UnlandedSend::Landed(Found::Confirmed {
                                        succeeded,
                                        block,
                                    })) => {
                                        resolutions.push(ResolvedPendingStatus {
                                            id: record.id.clone(),
                                            status: TransactionStatus::executed(succeeded),
                                            confirmations: None,
                                            receipt_block_number: block
                                                .and_then(|block| i64::try_from(block).ok()),
                                            evm_receipt_cost: None,
                                        });
                                        crate::service::StatusPollOutcome::Confirmed
                                    }
                                    _ => crate::service::StatusPollOutcome::Pending,
                                };
                                this.record_status_poll(record.id.clone(), polled).await
                            }
                            Err(_) => {
                                this.record_status_poll(
                                    record.id.clone(),
                                    crate::service::StatusPollOutcome::Failed,
                                )
                                .await
                            }
                        }
                    }
                }
                PendingStatusPoll::TransactionStatus(api) => {
                    for record in records.iter().filter(|record| due.contains(&record.id)) {
                        let outcome = match this
                            .fetch_pending_transaction_status(chain, api, record)
                            .await
                        {
                            // Not found: a send whose window has passed may
                            // be proved never to land. A failed proof leaves
                            // it pending, as the read that did succeed says.
                            Ok(crate::api::transaction_status::TransactionStatus::Pending) => {
                                match this.agreed_unlanded(chain, api, record).await {
                                    Ok(UnlandedSend::Expired) => {
                                        unlanded.push(record.clone());
                                        continue;
                                    }
                                    Ok(UnlandedSend::Landed(status)) => Ok(status),
                                    Ok(UnlandedSend::Open) | Err(_) => Ok(
                                        crate::api::transaction_status::TransactionStatus::Pending,
                                    ),
                                }
                            }
                            outcome => outcome,
                        };
                        match outcome {
                            Ok(crate::api::transaction_status::TransactionStatus::Pending) => {
                                this.record_status_poll(
                                    record.id.clone(),
                                    crate::service::StatusPollOutcome::Pending,
                                )
                                .await;
                            }
                            Ok(crate::api::transaction_status::TransactionStatus::Confirmed {
                                succeeded,
                                block,
                            }) => {
                                let Ok(block) = block.map(i64::try_from).transpose() else {
                                    this.record_status_poll(
                                        record.id.clone(),
                                        crate::service::StatusPollOutcome::Failed,
                                    )
                                    .await;
                                    continue;
                                };
                                this.record_status_poll(
                                    record.id.clone(),
                                    crate::service::StatusPollOutcome::Confirmed,
                                )
                                .await;
                                resolutions.push(ResolvedPendingStatus {
                                    id: record.id.clone(),
                                    status: TransactionStatus::executed(succeeded),
                                    confirmations: None,
                                    receipt_block_number: block,
                                    evm_receipt_cost: None,
                                });
                            }
                            Err(_) => {
                                this.record_status_poll(
                                    record.id.clone(),
                                    crate::service::StatusPollOutcome::Failed,
                                )
                                .await;
                            }
                        }
                    }
                }
                PendingStatusPoll::None => {}
            }

            let mut changes = this
                .apply_polled_pending_statuses(chain, resolutions, Some(records))
                .await?;
            changes.extend(this.close_unlanded(chain, unlanded).await?);
            changes.extend(this.settle_replacements(chain, Some(&due)).await?);
            changes.extend(this.settle_nonce_sends(chain, Some(&due)).await?);
            changes.extend(this.settle_sui_cancels(chain).await?);
            changes.extend(this.settle_monero_cancels(chain).await?);
            Ok(changes)
        })
        .await
    }

    /// `record`'s signed send, to prove by it that the transaction never
    /// landed and for nothing else. A row that fails its authentication, as
    /// every one of a store moved to another device does, is one where the
    /// record's transaction id vouches for what it states
    /// ([`is_the_transaction_of`]), and otherwise the refusal it is to
    /// everything else.
    async fn submitted_send(
        &self,
        record: &crate::store::persistence_models::TransactionRecord,
    ) -> Result<crate::send::stages::StoredSend, SpectraBridgeError> {
        let refusal = match self.load_send_artifact(record.id.clone()).await {
            Ok(stored) => return Ok(stored),
            Err(refusal) => refusal,
        };
        let database = self.bound_database().await?;
        let id = record.id.clone();
        tokio::task::spawn_blocking(move || {
            crate::wallet_db::send_load_unauthenticated(&database, &id)
        })
        .await?
        .ok()
        .filter(|stored| is_the_transaction_of(stored, record))
        .ok_or(refusal)
    }

    /// What `record`'s signed send's validity window says of it, where the
    /// send carries one whose passing can be proved: an Algorand payment's
    /// last valid round, a Hedera transfer's valid start and duration, an
    /// XRP Ledger transaction's last ledger, a Stellar transaction's time
    /// bounds, a Substrate transaction's era, an Aptos transaction's
    /// expiration, a Cosmos transaction's timeout height, a Tezos batch's
    /// branch, a NEAR transaction's reference block, a TON message's
    /// `valid_until`, a Solana transaction's recent blockhash, a Cardano
    /// transaction's `ttl`, a transparent Zcash transaction's expiry height,
    /// a Tron transaction's expiration, a VeChainThor transaction's block
    /// reference and expiration, an Internet Computer transfer's ingress
    /// expiry, a Sui transaction's last epoch. Two servers have to prove it, where the network's endpoints
    /// are on two; one that finds the send is enough.
    /// Open for every other send, and for a record whose artifact is gone or
    /// names another transaction.
    async fn unlanded_send(
        &self,
        chain: Chain,
        api: EndpointApi,
        record: &crate::store::persistence_models::TransactionRecord,
    ) -> Result<UnlandedSend, SpectraBridgeError> {
        if !matches!(
            api,
            EndpointApi::Algod
                | EndpointApi::HederaMirror
                | EndpointApi::XrplJsonRpc
                | EndpointApi::Horizon
                | EndpointApi::SubstrateJsonRpc
                | EndpointApi::AptosRest
                | EndpointApi::CosmosRest
                | EndpointApi::Tzkt
                | EndpointApi::NearJsonRpc
                | EndpointApi::ToncenterV3
                | EndpointApi::SolanaJsonRpc
                | EndpointApi::Koios
                | EndpointApi::TronHttp
                | EndpointApi::ThorRest
                | EndpointApi::IcpRosetta
                | EndpointApi::SuiGraphql
        ) && !(api == EndpointApi::Blockbook && chain.mainnet_counterpart() == Chain::Zcash)
        {
            return Ok(UnlandedSend::Open);
        }
        // A multisig session's transaction is the session's own, and no
        // stored send's.
        if let Some(found) = self.multisig_unlanded(chain, record).await? {
            return Ok(found);
        }
        let stored = self.submitted_send(record).await?;
        if stored.view.chain_id != chain
            || stored.view.transaction_hash.is_none()
            || stored.view.transaction_hash != record.transaction_hash
        {
            return Ok(UnlandedSend::Open);
        }
        match &stored.prepared {
            crate::send::stages::PreparedPayload::Algorand(_) => {
                self.algorand_unlanded(chain, &stored).await
            }
            crate::send::stages::PreparedPayload::Hedera(_) => {
                self.hedera_unlanded(chain, &stored).await
            }
            crate::send::stages::PreparedPayload::Xrp { .. }
            | crate::send::stages::PreparedPayload::XrpIssuedPayment(_)
            | crate::send::stages::PreparedPayload::XrpTrustSet(_)
            | crate::send::stages::PreparedPayload::XrpAccountDelete { .. } => {
                self.xrp_unlanded(chain, &stored).await
            }
            crate::send::stages::PreparedPayload::Stellar { .. }
            | crate::send::stages::PreparedPayload::StellarAssetPayment(_)
            | crate::send::stages::PreparedPayload::StellarChangeTrust(_)
            | crate::send::stages::PreparedPayload::StellarAccountMerge { .. } => {
                self.stellar_unlanded(chain, &stored).await
            }
            crate::send::stages::PreparedPayload::Substrate(_) => {
                self.substrate_unlanded(chain, &stored).await
            }
            crate::send::stages::PreparedPayload::Aptos(_) => {
                self.aptos_unlanded(chain, &stored).await
            }
            crate::send::stages::PreparedPayload::Cosmos(_) => {
                self.cosmos_unlanded(chain, &stored).await
            }
            crate::send::stages::PreparedPayload::Tezos(_) => {
                self.tezos_unlanded(chain, &stored).await
            }
            crate::send::stages::PreparedPayload::Near { .. }
            | crate::send::stages::PreparedPayload::NearFunctionCall(_)
            | crate::send::stages::PreparedPayload::NearDeleteKey(_) => {
                self.near_unlanded(chain, &stored).await
            }
            crate::send::stages::PreparedPayload::Ton { .. } => {
                self.ton_unlanded(chain, &stored).await
            }
            crate::send::stages::PreparedPayload::Solana(_)
            | crate::send::stages::PreparedPayload::SolanaAccountClosure(_) => {
                self.solana_unlanded(chain, &stored).await
            }
            crate::send::stages::PreparedPayload::Cardano(_) => {
                self.cardano_unlanded(chain, &stored).await
            }
            crate::send::stages::PreparedPayload::AccountTransfer(_) => {
                self.zcash_unlanded(chain, &stored).await
            }
            crate::send::stages::PreparedPayload::Tron(_) => {
                self.tron_unlanded(chain, &stored).await
            }
            crate::send::stages::PreparedPayload::Vechain(_) => {
                self.vechain_unlanded(chain, &stored).await
            }
            crate::send::stages::PreparedPayload::Icp(_) => self.icp_unlanded(chain, &stored).await,
            crate::send::stages::PreparedPayload::Sui(_)
            | crate::send::stages::PreparedPayload::SuiMerge(_) => {
                self.sui_unlanded(chain, &stored).await
            }
            _ => Ok(UnlandedSend::Open),
        }
    }

    /// [`Self::unlanded_send`], where that it was not paid is proved with
    /// every server of the network that can be asked: a proof made while
    /// some were not yet known to be on it is made again with them, and
    /// stands only where two servers can be asked, or the only one there is.
    async fn agreed_unlanded(
        &self,
        chain: Chain,
        api: EndpointApi,
        record: &crate::store::persistence_models::TransactionRecord,
    ) -> Result<UnlandedSend, SpectraBridgeError> {
        if chain.mainnet_counterpart() == Chain::Zcash
            && let Some(found) = self.zcash_shielded_unlanded(chain, record).await?
        {
            return Ok(found);
        }
        let found = self.unlanded_send(chain, api, record).await?;
        if !found.unpaid() {
            return Ok(found);
        }
        let servers = match api {
            // An Algorand payment is proved at the indexers.
            EndpointApi::Algod => {
                let (indexer, history) =
                    (EndpointApi::AlgorandIndexer, EndpointCapability::History);
                self.api_servers(chain, indexer, history).await
            }
            _ => {
                self.configured_chain_endpoints(chain, &[EndpointCapability::Verification])
                    .await
            }
        };
        self.network_checks.admit_agreeing(chain, servers).await?;
        self.unlanded_send(chain, api, record).await
    }

    /// Mark each of `records` failed as expired: a send whose window passed
    /// without it landing. A record that changed since it was read is left
    /// as it now is.
    async fn close_unlanded(
        &self,
        chain: Chain,
        records: Vec<crate::store::persistence_models::TransactionRecord>,
    ) -> Result<Vec<TransactionStatusChange>, SpectraBridgeError> {
        if records.is_empty() {
            return Ok(Vec::new());
        }
        let database = self.bound_database().await?;
        let mut changes = tokio::task::spawn_blocking(move || {
            crate::wallet_db::history_update_chain(&database, chain, |rows| {
                let mut writes = Vec::new();
                let mut changes = Vec::new();
                for row in rows {
                    let unchanged = records.iter().any(|old| {
                        old.id == row.id
                            && old.wallet_id == row.wallet_id
                            && old.transaction_hash == row.transaction_hash
                            && old.kind == row.kind
                            && old.status == row.status
                    });
                    if !unchanged || row.status != TransactionStatus::Pending {
                        continue;
                    }
                    let mut closed = row;
                    closed.status = TransactionStatus::Failed;
                    closed.failure_reason =
                        Some(crate::store::persistence_models::TransactionFailure::Expired);
                    changes.push(TransactionStatusChange {
                        id: closed.id.clone(),
                        chain_id: closed.chain_id,
                        transaction_hash: closed.transaction_hash.clone(),
                        old_status: TransactionStatus::Pending,
                        new_status: TransactionStatus::Failed,
                        status_changed: true,
                        notify: false,
                    });
                    writes.push(closed);
                }
                Ok::<_, SpectraBridgeError>((writes, changes))
            })
        })
        .await
        .map_err(|e| SpectraBridgeError::failure(format!("spawn_blocking: {e}")))??;
        for change in &changes {
            self.record_status_poll(
                change.id.clone(),
                crate::service::StatusPollOutcome::Confirmed,
            )
            .await;
        }
        self.record_status_changes(&mut changes).await;
        Ok(changes)
    }
}

/// What a status read needs to know of a send.
struct SentTransaction {
    hash: String,
    sender: String,
    /// What a TON transfer's trace has to show.
    ton: Option<crate::api::toncenter_v3::TonTransferExpectation>,
}

/// What the one server `endpoint`, speaking `api`, says became of `sent`.
async fn transaction_status_at(
    api: EndpointApi,
    endpoint: String,
    sent: &SentTransaction,
) -> Result<crate::api::transaction_status::TransactionStatus, ApiError> {
    use EndpointApi as Api;
    let SentTransaction { hash, sender, ton } = sent;
    let eps = std::sync::Arc::new(vec![endpoint.clone()]);
    match api {
        Api::SolanaJsonRpc => {
            let client = crate::api::solana_json_rpc::SolanaClient::new(eps);
            client.fetch_transaction_status(hash).await
        }
        Api::AptosRest => {
            let client = crate::api::aptos_rest::AptosClient::new(eps);
            client.fetch_transaction_status(hash).await
        }
        Api::StarknetJsonRpc => {
            let client = crate::api::starknet_json_rpc::StarknetClient::new(eps);
            let hash = crate::derivation::starknet::parse_felt(hash)
                .ok_or_else(|| ApiError::invalid("Invalid transaction hash"))?;
            client.fetch_transaction_status(&hash).await
        }
        Api::SuiGraphql => {
            let client = crate::api::sui_graphql::SuiClient::new(eps);
            client.fetch_transaction_status(hash).await
        }
        Api::NearJsonRpc => {
            if sender.is_empty() {
                return Err(ApiError::decode("NEAR status: missing stored sender"));
            }
            let client = crate::api::near_json_rpc::NearClient::new(eps);
            client.fetch_transaction_status(hash, sender).await
        }
        Api::XrplJsonRpc => {
            let client = crate::api::xrpl_json_rpc::XrplClient::new(eps);
            client.fetch_transaction_status(hash).await
        }
        Api::Horizon => {
            let client = crate::api::horizon::HorizonClient::new(eps);
            client.fetch_transaction_status(hash).await
        }
        Api::TronHttp => {
            let client = crate::api::tron_http::TronHttpClient::new(eps);
            client.fetch_transaction_status(hash).await
        }
        Api::Koios => {
            let client = crate::api::koios::KoiosClient::new(eps);
            client.fetch_transaction_status(hash).await
        }
        Api::CosmosRest => {
            let client = crate::api::cosmos_rest::CosmosClient::new(eps);
            client.fetch_transaction_status(hash).await
        }
        Api::ThorRest => {
            let client = crate::api::thor_rest::ThorClient::new(eps);
            client.fetch_transaction_status(hash).await
        }
        Api::LotusJsonRpc => {
            let client = crate::api::lotus_json_rpc::LotusClient::new(eps);
            client.fetch_transaction_status(hash).await
        }
        Api::IcpRosetta => {
            let client = crate::api::icp_rosetta::IcpClient::new(eps);
            client.fetch_transaction_status(hash).await
        }
        Api::Tzkt => {
            let client = crate::api::tzkt::TzktClient::new(eps);
            client.fetch_transaction_status(hash).await
        }
        Api::HederaMirror => {
            let client = crate::api::hedera_mirror::HederaMirrorClient::new(eps);
            client.fetch_transaction_status(hash).await
        }
        Api::MoneroDaemonRpc => {
            crate::api::monero_daemon_rpc::fetch_transaction_status(&endpoint, hash).await
        }
        Api::ToncenterV3 => {
            let expected = ton
                .as_ref()
                .ok_or_else(|| ApiError::decode("TON status: missing transfer artifact"))?;
            crate::api::toncenter_v3::ToncenterV3Client::new(eps)
                .fetch_transaction_status(hash, expected)
                .await
        }
        _ => Err(ApiError::decode(
            "Registry transaction status API is unsupported",
        )),
    }
}

fn urls(endpoints: Vec<Endpoint>) -> Vec<String> {
    endpoints.into_iter().map(|endpoint| endpoint.url).collect()
}

/// An EVM receipt as the store reads one: `status: "0x0"` is a transaction
/// that was mined and reverted, confirmed *and* failed, where a history
/// summary can only say that its hash appeared.
pub(super) fn evm_receipt_classification(
    chain: Chain,
    receipt: crate::api::evm_json_rpc::EvmReceipt,
) -> crate::send::flow::EvmReceiptClassification {
    crate::send::flow::EvmReceiptClassification {
        is_confirmed: receipt.is_confirmed,
        is_failed: receipt.is_failed,
        block_number: receipt.block_number.map(|n| n as i64),
        cost: if chain.evm_rollup_fee_model().is_none() {
            crate::store::EvmReceiptCost::from_receipt(
                receipt.gas_used.as_deref(),
                receipt.effective_gas_price_wei.as_deref(),
                chain.native_decimals(),
            )
        } else {
            crate::store::EvmReceiptCost::from_rollup_receipt(
                receipt.gas_used.as_deref(),
                receipt.effective_gas_price_wei.as_deref(),
                receipt.l1_fee_wei.as_deref(),
                receipt.operator_fee_wei.as_deref(),
                chain.native_decimals(),
            )
        },
    }
}

/// The hashes of `wallet`'s transactions on `chain` of which a block can
/// include one alone: the sends a replacement and what it replaces are, and
/// EVM sends at one nonce of one address. One of them confirmed settles the
/// others as failed, and frees what they hold.
pub(super) fn contested_hashes(
    conn: &rusqlite::Connection,
    chain: Chain,
    wallet: &str,
) -> Result<std::collections::HashSet<String>, crate::wallet_db::error::DbError> {
    use crate::wallet_db::error::DbError;
    let mut contested = std::collections::HashSet::new();
    if !chain.is_evm()
        && chain.utxo_replacement().is_none()
        && !chain.replaces_at_nonce()
        && !chain.cancels_with_gas_coins()
        && !chain.cancels_by_key_images()
    {
        return Ok(contested);
    }
    // Each send's hash, the hash it replaces, its sender and its nonce.
    type Send = (String, Option<String>, Option<String>, Option<i64>);
    let read = |sql: &str| -> Result<Vec<Send>, DbError> {
        Ok(conn
            .prepare_cached(sql)?
            .query_map(rusqlite::params![wallet, chain], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect::<Result<_, _>>()?)
    };
    let mut sends = read(
        "SELECT json_extract(payload, '$.view.transaction_hash'),
                json_extract(payload, '$.view.operation.replaced'),
                json_extract(payload, '$.view.sender'),
                json_extract(payload, '$.prepared.Evm.nonce')
         FROM send_artifacts
         WHERE json_extract(payload, '$.view.wallet_id') = ?1
           AND json_extract(payload, '$.view.chain_id') = ?2
           AND json_extract(payload, '$.view.stage') = 'Signed'
           AND json_extract(payload, '$.view.transaction_hash') IS NOT NULL
           AND coalesce(json_extract(payload, '$.view.operation.replaced'),
                        json_extract(payload, '$.prepared.Evm.nonce')) IS NOT NULL",
    )?;
    if chain.is_evm() {
        sends.extend(read(concat!(
            "SELECT json_extract(payload, '$.transactionHash'), NULL,
                    json_extract(payload, '$.sourceAddress'),
                    json_extract(payload, '$.nonce')
             FROM history_records
             WHERE wallet_id = ?1 AND chain_id = ?2
               AND json_extract(payload, '$.transactionHash') IS NOT NULL
               AND json_extract(payload, '$.nonce') IS NOT NULL
               AND ",
            crate::wallet_db::submitted_kind!()
        ))?);
    }
    let mut at_nonce =
        std::collections::HashMap::<(String, i64), std::collections::HashSet<String>>::new();
    for (hash, replaced, sender, nonce) in sends {
        let hash = folded(&hash);
        if let Some(replaced) = replaced {
            contested.extend([folded(&replaced), hash.clone()]);
        }
        if let (Some(sender), Some(nonce)) = (sender, nonce) {
            let sends = at_nonce.entry((folded(&sender), nonce)).or_default();
            sends.insert(hash);
        }
    }
    contested.extend(
        at_nonce
            .into_values()
            .filter(|sends| sends.len() > 1)
            .flatten(),
    );
    Ok(contested)
}

/// Whether `stored`, a row that fails its authentication, states the
/// transaction `record` follows, so that what became of it can be read by
/// it: the record has its wallet, network, sender, time and id, and the id
/// vouches for the rest ([`vouches_for`](crate::send::signed_id::vouches_for)).
pub(super) fn is_the_transaction_of(
    stored: &crate::send::stages::StoredSend,
    record: &crate::store::persistence_models::TransactionRecord,
) -> bool {
    let view = &stored.view;
    view.id == record.id
        && record.wallet_id.as_ref() == Some(&view.wallet_id)
        && record.chain_id == view.chain_id
        && record.source_address.as_ref() == Some(&view.sender)
        && record.created_at_unix == view.created_at
        && record.transaction_hash == view.transaction_hash
        && crate::send::signed_id::vouches_for(stored)
}

/// A transaction hash or an EVM address as [`contested_hashes`] compares it.
pub(super) fn folded(text: &str) -> String {
    text.trim().to_ascii_lowercase()
}

impl WalletService {
    async fn api_servers(
        &self,
        chain: Chain,
        api: EndpointApi,
        capability: EndpointCapability,
    ) -> Vec<Endpoint> {
        self.configured_api_endpoints(chain, api, &[capability])
            .await
            .into_iter()
            .map(|url| Endpoint { api, url })
            .collect()
    }

    /// Whether another of `wallet`'s sends on `chain` can be mined only
    /// where `hash` is not ([`contested_hashes`]).
    async fn is_contested(
        &self,
        chain: Chain,
        wallet: Option<&str>,
        hash: &str,
    ) -> Result<bool, SpectraBridgeError> {
        let Some(wallet) = wallet.map(str::to_string) else {
            return Ok(false);
        };
        let hash = folded(hash);
        let database = self.bound_database().await?;
        Ok(tokio::task::spawn_blocking(move || {
            database.with_connection(|conn| contested_hashes(conn, chain, &wallet))
        })
        .await??
        .contains(&hash))
    }

    /// `first`, what one server says became of a send, where that may be
    /// taken on its word. That the send `failed` may not: nothing polls it
    /// after, and a person who reads it pays again. Neither may anything
    /// said of a `contested` one, which settles other sends. Such an outcome
    /// takes two of `configured`'s servers, or the only one the network has,
    /// each asked by `read`, which answers `None` where it does not have the
    /// transaction. That it did not fail is still one server's word where
    /// the send is not contested. An error while they do not agree: the
    /// send stays as it was, and is asked again later.
    async fn agreed_outcome<T, F, Fut>(
        &self,
        chain: Chain,
        configured: Vec<Endpoint>,
        first: T,
        contested: bool,
        failed: impl Fn(&T) -> bool,
        read: F,
    ) -> Result<T, SpectraBridgeError>
    where
        F: Fn(String) -> Fut,
        Fut: std::future::Future<Output = Result<Option<T>, ApiError>>,
    {
        let first_failed = failed(&first);
        if !first_failed && !contested {
            return Ok(first);
        }
        let servers = urls(
            self.network_checks
                .admit_agreeing(chain, configured)
                .await?,
        );
        if crate::api::http::servers(&servers) == 1 {
            return Ok(first);
        }
        let (failed, read) = (&failed, &read);
        Ok(crate::api::http::race_agreed(
            &servers,
            |outcome| contested || failed(outcome),
            |endpoint| async move {
                read(endpoint)
                    .await?
                    .filter(|outcome| {
                        failed(outcome) == first_failed || !contested && !failed(outcome)
                    })
                    .ok_or_else(|| ApiError::rejected("Servers do not agree on the transaction"))
            },
        )
        .await?)
    }

    /// The status of a sent transaction of a network that lists coins:
    /// confirmed on one server's word, unless the send is contested, which
    /// takes [`Self::agreed_utxo_status`].
    async fn utxo_send_status(
        &self,
        chain: Chain,
        record: &crate::store::persistence_models::TransactionRecord,
    ) -> Result<crate::api::utxo::UtxoTxStatus, SpectraBridgeError> {
        let hash = record
            .transaction_hash
            .clone()
            .ok_or_else(|| SpectraBridgeError::failure("Missing transaction hash"))?;
        let first = self.fetch_utxo_tx_status(chain, hash.clone()).await?;
        if first.confirmed
            && self
                .is_contested(chain, record.wallet_id.as_deref(), &hash)
                .await?
        {
            return self.agreed_utxo_status(chain, &hash).await;
        }
        Ok(first)
    }

    /// Whether the transaction `txid` is confirmed, by two of the network's
    /// servers, or the only one it has
    /// ([`crate::api::utxo::UtxoClient::fetch_agreed_tx_status`], and
    /// Decred's and Kaspa's clients' own): what one confirms fails the sends
    /// it conflicts with, which nothing polls after, and frees their coins.
    pub(super) async fn agreed_utxo_status(
        &self,
        chain: Chain,
        txid: &str,
    ) -> Result<crate::api::utxo::UtxoTxStatus, SpectraBridgeError> {
        if chain.uses_utxo_client() {
            return Ok(self
                .agreeing_utxo_client(chain)
                .await?
                .fetch_agreed_tx_status(txid)
                .await?);
        }
        let servers = self.agreeing_servers(chain).await?;
        let api = servers.first().map(|endpoint| endpoint.api);
        let servers = std::sync::Arc::new(urls(servers));
        Ok(match api {
            Some(EndpointApi::Insight) => {
                let client = crate::api::insight::InsightClient::new(servers);
                client.fetch_agreed_tx_status(txid).await?
            }
            Some(EndpointApi::KaspaRest) => {
                let client = crate::api::kaspa_rest::KaspaClient::new(servers);
                client.fetch_agreed_tx_status(txid).await?
            }
            _ => return Err(ApiError::NoEndpoint.into()),
        })
    }

    /// The UTXO family's client over the servers that can be asked to agree
    /// ([`Self::agreeing_servers`]).
    pub(super) async fn agreeing_utxo_client(
        &self,
        chain: Chain,
    ) -> Result<crate::api::utxo::UtxoClient, SpectraBridgeError> {
        Ok(crate::api::utxo::UtxoClient::new(
            chain,
            self.agreeing_servers(chain).await?,
        ))
    }

    /// The servers of `chain` that can be asked to agree on a transaction:
    /// two of the network's at least, or the only one it has
    /// ([`crate::api::network::NetworkChecks::admit_agreeing`]).
    async fn agreeing_servers(&self, chain: Chain) -> Result<Vec<Endpoint>, SpectraBridgeError> {
        let configured = self
            .configured_chain_endpoints(chain, &[EndpointCapability::Verification])
            .await;
        Ok(self
            .network_checks
            .admit_agreeing(chain, configured)
            .await?)
    }

    /// Where `wallet`'s EVM send `hash` has got to: `None` while the first
    /// node to answer has no receipt, which is what pending looks like and
    /// no error. A receipt that says it reverted, or any of a send that
    /// shares its nonce with another of the wallet's, is taken as
    /// [`Self::agreed_outcome`] takes it.
    pub(super) async fn evm_send_status(
        &self,
        chain: Chain,
        wallet: Option<&str>,
        hash: &str,
    ) -> Result<Option<crate::send::flow::EvmReceiptClassification>, SpectraBridgeError> {
        let chain_id = chain.evm_chain_id()?;
        let configured = self
            .configured_chain_endpoints(chain, &[EndpointCapability::Verification])
            .await;
        let admitted = urls(self.network_checks.admit(chain, configured.clone()).await?);
        let node = |endpoints: Vec<String>| {
            crate::api::evm_json_rpc::EvmClient::new(std::sync::Arc::new(endpoints), chain_id)
        };
        let Some(first) = node(admitted)
            .fetch_receipt(hash)
            .await?
            .filter(|receipt| receipt.is_confirmed)
        else {
            return Ok(None);
        };
        let contested = self.is_contested(chain, wallet, hash).await?;
        let receipt = self
            .agreed_outcome(
                chain,
                configured,
                first,
                contested,
                |receipt| receipt.is_failed,
                |endpoint| async move {
                    let receipt = node(vec![endpoint]).fetch_receipt(hash).await?;
                    Ok(receipt.filter(|receipt| receipt.is_confirmed))
                },
            )
            .await?;
        Ok(Some(evm_receipt_classification(chain, receipt)))
    }
}

impl WalletService {
    pub(super) async fn fetch_pending_transaction_status(
        &self,
        chain: Chain,
        api: EndpointApi,
        record: &crate::store::persistence_models::TransactionRecord,
    ) -> Result<crate::api::transaction_status::TransactionStatus, SpectraBridgeError> {
        use crate::api::transaction_status::TransactionStatus;
        use EndpointApi as Api;
        if chain == Chain::Icp && record.kind.is_staking() {
            let stored = self.load_send_artifact(record.id.clone()).await?;
            stored.validate()?;
            return self.icp_staking_receipts(&stored, None).await;
        }
        let hash = record
            .transaction_hash
            .clone()
            .ok_or_else(|| SpectraBridgeError::failure("Missing transaction hash"))?;
        if api == Api::Algod {
            return self.algorand_transaction_status(chain, &hash).await;
        }
        let configured = if chain.endpoint_apis().contains(&api) {
            self.configured_chain_endpoints(chain, &[EndpointCapability::Verification])
                .await
        } else {
            self.api_servers(chain, api, EndpointCapability::Verification)
                .await
        };
        let ton = if api == Api::ToncenterV3
            && let Some(execution) = self.ton_session_execution(&record.id, &hash).await?
        {
            // A multisig's order, followed through its contracts.
            Some(execution)
        } else if api == Api::ToncenterV3 {
            let stored = self.load_send_artifact(record.id.clone()).await?;
            stored.validate()?;
            if stored.view.chain_id != chain
                || stored.view.transaction_hash.as_deref() != Some(&hash)
            {
                return Err(SpectraBridgeError::failure(
                    "TON status: stored transaction identity mismatch",
                ));
            }
            let crate::send::stages::PreparedPayload::Ton {
                amount,
                seqno,
                jetton,
                ..
            } = &stored.prepared
            else {
                return Err(SpectraBridgeError::failure(
                    "TON status: missing transfer artifact",
                ));
            };
            let raw = |address: &str| -> Result<String, SpectraBridgeError> {
                let address = crate::derivation::ton::parse_ton_address(address)?
                    .for_network(chain.is_testnet())?;
                Ok(format!(
                    "{}:{}",
                    address.workchain,
                    hex::encode(address.account_id)
                ))
            };
            Some(crate::api::toncenter_v3::TonTransferExpectation {
                owner: raw(&stored.view.sender)?,
                via: Vec::new(),
                recipient: raw(&stored.request.to_address)?,
                amount: *amount,
                jetton: jetton
                    .as_ref()
                    .map(|transfer| {
                        Ok::<_, SpectraBridgeError>(
                            crate::api::toncenter_v3::TonJettonExpectation {
                                master: raw(&transfer.master)?,
                                source_wallet: raw(&transfer.source_wallet)?,
                                query_id: u64::from(*seqno),
                            },
                        )
                    })
                    .transpose()?,
            })
        } else {
            None
        };
        let sent = SentTransaction {
            hash,
            sender: record.source_address.clone().unwrap_or_default(),
            ton,
        };
        let sent = &sent;
        let admitted = urls(self.network_checks.admit(chain, configured.clone()).await?);
        let first = crate::api::http::race(&admitted, |endpoint| {
            transaction_status_at(api, endpoint, sent)
        })
        .await?;
        if first == TransactionStatus::Pending {
            return Ok(first);
        }
        let contested = self
            .is_contested(chain, record.wallet_id.as_deref(), &sent.hash)
            .await?;
        // One server says what became of it and another does not have it:
        // pending, so that its window is asked about once it has passed.
        let unheld = std::sync::atomic::AtomicBool::new(false);
        let unheld = &unheld;
        let agreed = self
            .agreed_outcome(
                chain,
                configured,
                first,
                contested,
                |status| {
                    matches!(
                        status,
                        TransactionStatus::Confirmed {
                            succeeded: false,
                            ..
                        }
                    )
                },
                |endpoint| async move {
                    let status = transaction_status_at(api, endpoint, sent).await?;
                    if status == TransactionStatus::Pending {
                        unheld.store(true, std::sync::atomic::Ordering::Relaxed);
                        return Ok(None);
                    }
                    Ok(Some(status))
                },
            )
            .await;
        match agreed {
            Err(_) if unheld.load(std::sync::atomic::Ordering::Relaxed) => {
                Ok(TransactionStatus::Pending)
            }
            agreed => agreed,
        }
    }

    pub(super) async fn poll_substrate_artifact(
        &self,
        chain: Chain,
        id: &str,
        hash: &str,
    ) -> Result<Option<crate::api::substrate_json_rpc::SubstrateFinalizedOutcome>, SpectraBridgeError>
    {
        // A multisig session follows the approval that executes it itself.
        if let Some(outcome) = self.multisig_execution_outcome(id, hash).await? {
            return Ok(outcome);
        }
        let mut stored = self.load_send_artifact(id.to_string()).await?;
        let finalized_number = match &stored.prepared {
            crate::send::stages::PreparedPayload::Substrate(prepared) => prepared.finalized_number,
            _ => {
                return Err(SpectraBridgeError::failure(
                    "Missing Substrate transaction artifact",
                ));
            }
        };
        if stored.view.chain_id != chain || stored.view.transaction_hash.as_deref() != Some(hash) {
            return Err(SpectraBridgeError::failure(
                "Substrate transaction identity mismatch",
            ));
        }
        let after = stored
            .substrate_verified_through
            .unwrap_or(finalized_number);
        if after < finalized_number {
            return Err(SpectraBridgeError::failure(
                "Invalid Substrate finality cursor",
            ));
        }
        let configured = self
            .configured_chain_endpoints(chain, &[EndpointCapability::Verification])
            .await;
        let scan = |endpoint, after, limit| async move {
            crate::api::substrate_json_rpc::SubstrateClient::new(std::sync::Arc::new(vec![
                endpoint,
            ]))
            .finalized_outcome(chain, hash, after, limit)
            .await
        };
        let admitted = urls(self.network_checks.admit(chain, configured.clone()).await?);
        let (outcome, through) =
            crate::api::http::race(&admitted, |endpoint| scan(endpoint, after, 64)).await?;
        let outcome = match outcome {
            None => None,
            Some(first) => {
                // The others are asked of its block alone. One that finalized
                // it without the transaction disagrees: the scan goes on past
                // it, and what each server's own state proves settles the two
                // once the era has passed ([`Self::unlanded_send`]).
                let block = first.block_number;
                let unheld = std::sync::atomic::AtomicBool::new(false);
                let unheld = &unheld;
                let agreed = self
                    .agreed_outcome(
                        chain,
                        configured,
                        first,
                        false,
                        |outcome| !outcome.succeeded,
                        |endpoint| async move {
                            let (outcome, through) = scan(endpoint, block - 1, 1).await?;
                            if outcome.is_none() && through == block {
                                unheld.store(true, std::sync::atomic::Ordering::Relaxed);
                            }
                            Ok(outcome)
                        },
                    )
                    .await;
                match agreed {
                    Err(_) if unheld.load(std::sync::atomic::Ordering::Relaxed) => None,
                    agreed => Some(agreed?),
                }
            }
        };
        // A found outcome and the history status commit in different writes.
        // Keep its block discoverable until that status is durable.
        if outcome.is_none() && through > after {
            stored.substrate_verified_through = Some(through);
            stored.view.revision = stored
                .view
                .revision
                .checked_add(1)
                .ok_or_else(|| SpectraBridgeError::failure("Transaction revision overflow"))?;
            // Status maintenance follows the artifact's stored network even
            // when the wallet's selected network has changed.
            let _writer = self.state_writer.lock().await;
            let db = self.bound_database().await?;
            tokio::task::spawn_blocking(move || crate::wallet_db::send_save(&db, &stored, &[]))
                .await??;
        }
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::persistence_models::TransactionRecord;
    use serde_json::json;

    #[test]
    fn all_staking_submissions_remain_eligible_for_pending_verification() {
        use crate::store::wallet_domain::{TransactionKind as K, TransactionStatus as S};
        for kind in [K::Stake, K::Unstake, K::Withdraw, K::ClaimRewards] {
            assert!(needs_status_poll(
                kind,
                S::Pending,
                Some("hash"),
                PendingStatusPoll::SubstrateFinality
            ));
            assert!(!needs_status_poll(
                kind,
                S::Confirmed,
                Some("hash"),
                PendingStatusPoll::SubstrateFinality
            ));
            assert!(!needs_status_poll(
                kind,
                S::Pending,
                None,
                PendingStatusPoll::SubstrateFinality
            ));
        }
        assert!(!needs_status_poll(
            K::Receive,
            S::Pending,
            Some("hash"),
            PendingStatusPoll::SubstrateFinality
        ));
    }

    /// Built from the stored JSON shape so a test says only what it is about.
    fn record(id: &str, chain: Chain, overrides: serde_json::Value) -> TransactionRecord {
        let mut value = json!({
            "id": id,
            "walletId": "wallet-1",
            "kind": "send",
            "status": "pending",
            "walletName": "Main",
            "assetDisplayName": chain.str_id(),
            "symbol": chain.coin_symbol(),
            "chainId": chain.str_id(),
            "amount": "1",
            "address": "counterparty",
            "transactionHash": "0xabc",
            "createdAtUnix": 745_200_000.0,
        });
        for (key, patch) in overrides.as_object().expect("overrides object") {
            if patch.is_null() {
                value.as_object_mut().unwrap().remove(key);
            } else {
                value[key] = patch.clone();
            }
        }
        serde_json::from_value(value).expect("stored transaction shape")
    }

    fn ids(records: &[TransactionRecord]) -> Vec<&str> {
        records.iter().map(|record| record.id.as_str()).collect()
    }

    /// What a chain tracks is its poll shape's answer, not a filter each
    /// caller wrote out.
    #[test]
    fn a_shape_decides_which_records_are_polled() {
        let all = vec![
            record("pending-send", Chain::Bitcoin, json!({})),
            record(
                "confirmed-send",
                Chain::Bitcoin,
                json!({"status": "confirmed"}),
            ),
            record(
                "pending-receive",
                Chain::Bitcoin,
                json!({"kind": "receive"}),
            ),
            record("failed-send", Chain::Bitcoin, json!({"status": "failed"})),
            record("no-hash", Chain::Bitcoin, json!({"transactionHash": null})),
            record(
                "blank-hash",
                Chain::Bitcoin,
                json!({"transactionHash": "  "}),
            ),
            record("other-chain", Chain::Litecoin, json!({})),
        ];

        // A send, still pending, with a hash — and only this chain's.
        let plain = tracked(
            &all,
            Chain::Bitcoin,
            PendingStatusPoll::Utxo {
                require_send_kind: true,
            },
        );
        assert_eq!(ids(&plain), vec!["pending-send"]);

        // A chain that tracks receives too.
        let receives = tracked(
            &all,
            Chain::Bitcoin,
            PendingStatusPoll::Utxo {
                require_send_kind: false,
            },
        );
        assert_eq!(ids(&receives), vec!["pending-send", "pending-receive"]);

        // Execution result shapes track pending sends.
        for poll in [
            PendingStatusPoll::EvmReceipt,
            PendingStatusPoll::TransactionStatus(EndpointApi::SolanaJsonRpc),
        ] {
            assert_eq!(
                ids(&tracked(&all, Chain::Bitcoin, poll)),
                vec!["pending-send"]
            );
        }
        assert!(tracked(&all, Chain::Bitcoin, PendingStatusPoll::None).is_empty());
    }

    #[test]
    fn every_send_protocol_has_confirmation_maintenance() {
        for chain in Chain::all() {
            assert!(
                !matches!(chain.pending_status_poll(), PendingStatusPoll::None),
                "{chain}"
            );
        }
    }
    #[tokio::test]
    async fn maintenance_skips_confirmed_records_after_reopening_and_ignores_empty_hashes() {
        let (service, scratch) = stored_service().await;
        let path = scratch.string();
        use crate::store::state::WalletState;
        service
            .upsert_wallet(WalletState::single_address(
                "wallet-1",
                "W",
                crate::registry::Chain::Ethereum,
                "0x1111111111111111111111111111111111111111",
                None,
                true,
            ))
            .await
            .unwrap();
        service
            .upsert_history_records(vec![
                record(
                    "eth-confirmed",
                    Chain::Ethereum,
                    json!({"status":"confirmed"}),
                ),
                record(
                    "doge-confirmed",
                    Chain::Dogecoin,
                    json!({"status":"confirmed"}),
                ),
                record("btc-empty", Chain::Bitcoin, json!({"transactionHash":""})),
            ])
            .await
            .unwrap();
        assert!(
            service
                .pending_maintenance_chains()
                .await
                .unwrap()
                .is_empty()
        );
        let reopened = WalletService::new(vec![]).unwrap();
        reopened.opened(path).await.unwrap();
        assert!(
            reopened
                .pending_maintenance_chains()
                .await
                .unwrap()
                .is_empty()
        );
    }

    async fn stored_service() -> (std::sync::Arc<WalletService>, crate::test_support::TempPath) {
        let service = WalletService::new(vec![]).unwrap();
        let path = crate::test_support::temp_path("spectra-poll.sqlite");
        service.opened(path.string()).await.unwrap();
        (service, path)
    }

    #[tokio::test]
    async fn pruning_preserves_backoff_for_every_poll_shape() {
        let (service, _database) = stored_service().await;
        let chains: Vec<_> = Chain::mainnets()
            .filter(|c| !matches!(c.pending_status_poll(), PendingStatusPoll::None))
            .collect();
        let rows = chains
            .iter()
            .map(|c| record(c.str_id(), *c, json!({})))
            .collect();
        service.upsert_history_records(rows).await.unwrap();
        let ids: Vec<_> = chains.iter().map(|c| c.str_id().to_string()).collect();
        for id in &ids {
            service
                .record_status_poll(id.clone(), crate::service::StatusPollOutcome::Failed)
                .await;
            service
                .record_status_poll(id.clone(), crate::service::StatusPollOutcome::Failed)
                .await;
        }
        service
            .record_status_poll("deleted".into(), crate::service::StatusPollOutcome::Failed)
            .await;
        service.prune_status_trackers().await.unwrap();
        assert!(
            service
                .transactions_due_for_status_poll(ids.clone())
                .await
                .is_empty()
        );
        let trackers = service.status_trackers.read().await;
        assert!(!trackers.contains_key("deleted"));
        for id in ids {
            assert_eq!(trackers[&id].consecutive_failures, 2, "{id}");
        }
    }

    /// A send proved never to land closes as failed for its expiry, stored
    /// as `{"kind": "expired"}`, its uncertain submission settled; a record
    /// that changed after the poll read it is left as it now is.
    #[tokio::test]
    async fn closing_an_unlanded_send_leaves_a_record_that_changed() {
        use crate::store::persistence_models::TransactionFailure;
        let (service, _database) = stored_service().await;
        let uncertain = record(
            "uncertain",
            Chain::Hedera,
            json!({"failureReason": {"kind": "submissionOutcomeUnknown"}}),
        );
        let moved = record("moved", Chain::Hedera, json!({}));
        service
            .upsert_history_records(vec![uncertain.clone(), moved.clone()])
            .await
            .unwrap();
        assert_eq!(
            uncertain.failure_reason,
            Some(TransactionFailure::SubmissionOutcomeUnknown)
        );
        service
            .upsert_history_records(vec![record(
                "moved",
                Chain::Hedera,
                json!({"status": "confirmed"}),
            )])
            .await
            .unwrap();
        let changes = service
            .close_unlanded(Chain::Hedera, vec![uncertain, moved])
            .await
            .unwrap();
        assert_eq!(
            changes.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            ["uncertain"]
        );
        assert_eq!(changes[0].new_status, TransactionStatus::Failed);
        let closed = service
            .transaction("uncertain".into())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(closed.status, TransactionStatus::Failed);
        assert_eq!(closed.failure_reason, Some(TransactionFailure::Expired));
        assert_eq!(
            serde_json::to_value(&closed.failure_reason).unwrap(),
            json!({"kind": "expired"})
        );
        let moved = service.transaction("moved".into()).await.unwrap().unwrap();
        assert_eq!(moved.status, TransactionStatus::Confirmed);
        assert!(service.status_trackers.read().await["uncertain"].polling_complete);
    }

    #[tokio::test]
    async fn six_failed_status_reads_never_fail_an_old_transaction() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::body_partial_json};
        let server = MockServer::start().await;
        Mock::given(body_partial_json(json!({"method":"getGenesisHash"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"jsonrpc":"2.0","id":1,"result":Chain::Solana.solana_genesis_hash().unwrap()})))
            .mount(&server).await;
        Mock::given(body_partial_json(json!({"method":"getSignatureStatuses"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"temporarily unavailable"}})))
            .expect(6).mount(&server).await;
        let service = WalletService::serving(vec![crate::service::ChainEndpoints {
            chain_id: Chain::Solana,
            capabilities: EndpointCapability::ALL.to_vec(),
            endpoints: vec![server.uri()],
        }])
        .unwrap();
        let path = crate::test_support::temp_path("spectra-status-failures.sqlite");
        service
            .opened(path.to_string_lossy().into_owned())
            .await
            .unwrap();
        service
            .upsert_history_records(vec![record(
                "old",
                Chain::Solana,
                json!({"transactionHash":"1".repeat(64),"createdAtUnix":0.0}),
            )])
            .await
            .unwrap();
        for _ in 0..6 {
            if let Some(tracker) = service.status_trackers.write().await.get_mut("old") {
                tracker.next_check_at_unix = 0.0;
            }
            assert!(
                service
                    .poll_pending_transactions(Chain::Solana)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
        let stored = service.transaction("old".into()).await.unwrap().unwrap();
        assert_eq!(
            stored.status,
            crate::store::wallet_domain::TransactionStatus::Pending
        );
        assert!(stored.failure_reason.is_none());
        let tracker = service.status_trackers.read().await["old"].clone();
        assert_eq!(tracker.consecutive_failures, 6);
        assert!(!tracker.polling_complete);
        assert!(
            service
                .transactions_due_for_status_poll(vec!["old".into()])
                .await
                .is_empty()
        );
        server.verify().await;
    }

    #[tokio::test]
    async fn overflowing_block_keeps_polling_and_does_not_drop_other_resolutions() {
        use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(|request: &Request| {
                let body: serde_json::Value = request.body_json().unwrap();
                let result = match body["method"].as_str().unwrap() {
                    "getSignatureStatuses" => json!({"value":[{
                        "confirmationStatus":"finalized", "err":null,
                        "slot":if body["params"][0][0] == "1".repeat(64) {
                            u64::MAX
                        } else {
                            17
                        }
                    }]}),
                    method => panic!("Unexpected status method: {method}"),
                };
                ResponseTemplate::new(200)
                    .set_body_json(json!({"jsonrpc":"2.0", "id":body["id"], "result":result}))
            })
            .expect(2)
            .mount(&server)
            .await;
        let service = WalletService::serving(vec![crate::service::ChainEndpoints {
            chain_id: Chain::Solana,
            capabilities: EndpointCapability::ALL.to_vec(),
            endpoints: vec![server.uri()],
        }])
        .unwrap();
        let path = crate::test_support::temp_path("spectra-overflow-status.sqlite");
        service
            .opened(path.to_string_lossy().into_owned())
            .await
            .unwrap();
        service
            .upsert_history_records(
                [
                    ("overflow", "1".repeat(64)),
                    ("healthy", bs58::encode([1u8; 64]).into_string()),
                ]
                .into_iter()
                .map(|(id, hash)| record(id, Chain::Solana, json!({"transactionHash":hash})))
                .collect(),
            )
            .await
            .unwrap();
        let changes = service
            .poll_pending_transactions(Chain::Solana)
            .await
            .unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].id, "healthy");
        let overflow = service
            .transaction("overflow".into())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            overflow.status,
            crate::store::wallet_domain::TransactionStatus::Pending
        );
        assert!(overflow.receipt_block_number.is_none());
        assert!(overflow.failure_reason.is_none());
        let healthy = service
            .transaction("healthy".into())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            healthy.status,
            crate::store::wallet_domain::TransactionStatus::Confirmed
        );
        assert_eq!(healthy.receipt_block_number, Some(17));
        let trackers = service.status_trackers.read().await;
        assert_eq!(trackers["overflow"].consecutive_failures, 1);
        assert!(!trackers["overflow"].polling_complete);
        assert!(trackers["healthy"].polling_complete);
        server.verify().await;
    }

    #[tokio::test]
    async fn consecutive_evm_polls_do_not_repeat_the_request() {
        use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};
        let server = MockServer::start().await;
        Mock::given(any()).respond_with(|request: &Request| {
            let body: serde_json::Value = request.body_json().unwrap();
            ResponseTemplate::new(200).set_body_json(json!({"jsonrpc":"2.0", "id":body["id"],
                "result":if body["method"] == "eth_chainId" { json!("0x1") } else { serde_json::Value::Null }}))
        }).mount(&server).await;
        let service = WalletService::serving(vec![crate::service::ChainEndpoints {
            capabilities: EndpointCapability::ALL.to_vec(),
            chain_id: crate::registry::Chain::Ethereum,
            endpoints: vec![server.uri()],
        }])
        .unwrap();
        let db = crate::test_support::temp_path("spectra-poll-rounds.sqlite");
        service
            .opened(db.to_string_lossy().into_owned())
            .await
            .unwrap();
        service
            .upsert_history_records(vec![record("pending", Chain::Ethereum, json!({}))])
            .await
            .unwrap();
        service
            .poll_pending_transactions(crate::registry::Chain::Ethereum)
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap().len();
        assert!(requests > 0);
        service
            .poll_pending_transactions(crate::registry::Chain::Ethereum)
            .await
            .unwrap();
        assert_eq!(server.received_requests().await.unwrap().len(), requests);
    }

    #[tokio::test]
    async fn polling_propagates_unopened_and_corrupt_storage() {
        let unopened = WalletService::new(vec![]).unwrap();
        assert!(
            unopened
                .poll_pending_transactions(crate::registry::Chain::Ethereum)
                .await
                .is_err()
        );
        let (service, scratch) = stored_service().await;
        let path = scratch.string();
        assert!(
            service
                .poll_pending_transactions(crate::registry::Chain::Ethereum)
                .await
                .unwrap()
                .is_empty()
        );
        service
            .upsert_history_records(vec![record("broken", Chain::Ethereum, json!({}))])
            .await
            .unwrap();
        service
            .record_status_poll("broken".into(), crate::service::StatusPollOutcome::Failed)
            .await;
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute(
                "UPDATE history_records SET payload = json_set(payload, '$.amount', json('[]'))",
                [],
            )
            .unwrap();
        assert!(
            service
                .poll_pending_transactions(crate::registry::Chain::Ethereum)
                .await
                .is_err()
        );
        assert!(service.status_trackers.read().await.contains_key("broken"));
        let count: i64 = rusqlite::Connection::open(&path)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM history_records", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }
    #[tokio::test]
    async fn owned_pending_maintenance_prunes_even_when_no_network_needs_polling() {
        let (service, _database) = stored_service().await;
        service
            .record_status_poll("deleted".into(), crate::service::StatusPollOutcome::Failed)
            .await;
        let result = service.refresh_pending_transactions().await.unwrap();
        assert!(result.chains.is_empty());
        assert!(result.changes.is_empty());
        assert!(result.failures.is_empty());
        assert!(service.status_trackers.read().await.is_empty());
    }

    #[tokio::test]
    async fn owned_pending_maintenance_refuses_unopened_and_corrupt_storage() {
        let unopened = WalletService::new(vec![]).unwrap();
        assert!(unopened.refresh_pending_transactions().await.is_err());
        let (service, scratch) = stored_service().await;
        let path = scratch.string();
        service
            .record_status_poll("keep".into(), crate::service::StatusPollOutcome::Failed)
            .await;
        rusqlite::Connection::open(path)
            .unwrap()
            .execute("DROP TABLE history_records", [])
            .unwrap();
        assert!(service.refresh_pending_transactions().await.is_err());
        assert!(service.status_trackers.read().await.contains_key("keep"));
    }

    #[tokio::test]
    async fn owned_pending_maintenance_uses_recorded_network_after_settings_change() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};
        let mainnet = MockServer::start().await;
        let sepolia = MockServer::start().await;
        let (service, _database) = stored_service().await;
        service
            .serve(vec![
                crate::service::ChainEndpoints {
                    capabilities: EndpointCapability::ALL.to_vec(),
                    chain_id: crate::registry::Chain::Ethereum,
                    endpoints: vec![mainnet.uri()],
                },
                crate::service::ChainEndpoints {
                    capabilities: EndpointCapability::ALL.to_vec(),
                    chain_id: crate::registry::Chain::EthereumSepolia,
                    endpoints: vec![sepolia.uri()],
                },
            ])
            .await
            .unwrap();
        Mock::given(any()).respond_with(ResponseTemplate::new(200).set_body_json(json!({"jsonrpc":"2.0","id":1,"result":{"status":"0x1","blockNumber":"0x7","gasUsed":"0x5208","effectiveGasPrice":"0x1"}}))).expect(1).mount(&sepolia).await;
        service
            .upsert_history_records(vec![record(
                "sepolia-pending",
                Chain::EthereumSepolia,
                json!({}),
            )])
            .await
            .unwrap();
        service
            .upsert_history_records(vec![record("mainnet-backoff", Chain::Ethereum, json!({}))])
            .await
            .unwrap();
        for _ in 0..2 {
            service
                .record_status_poll(
                    "mainnet-backoff".into(),
                    crate::service::StatusPollOutcome::Failed,
                )
                .await;
        }
        // Defaults select mainnet; historical Sepolia hashes must stay on Sepolia.
        let result = service.refresh_pending_transactions().await.unwrap();
        assert_eq!(result.chains, vec![Chain::Ethereum, Chain::EthereumSepolia]);
        assert_eq!(result.changes.len(), 1);
        assert!(result.failures.is_empty());
        assert!(mainnet.received_requests().await.unwrap().is_empty());
        let row = service
            .transactions()
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.id == "sepolia-pending")
            .unwrap();
        assert_eq!(
            row.status,
            crate::store::wallet_domain::TransactionStatus::Confirmed
        );
        // The receipt's cost reaches the record: 0x5208 gas at 1 wei is
        // 21000 wei, in Sepolia ETH's eighteen places.
        assert_eq!(row.receipt_gas_used.as_deref(), Some("21000"));
        assert_eq!(
            row.receipt_effective_gas_price_gwei,
            Some("0.000000001".into())
        );
        assert_eq!(
            row.receipt_network_fee.as_deref(),
            Some("0.000000000000021")
        );
        assert_eq!(row.receipt_block_number, Some(7));
        sepolia.verify().await;
    }
    /// A service reading `chain` from one node per answer, each giving its
    /// own as the result of every request after its delay in milliseconds.
    async fn answering(
        chain: Chain,
        answers: &[(u64, serde_json::Value)],
    ) -> (
        std::sync::Arc<WalletService>,
        crate::test_support::TempPath,
        Vec<wiremock::MockServer>,
    ) {
        use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};
        let mut nodes = Vec::new();
        for (delay, answer) in answers.iter().cloned() {
            let node = MockServer::start().await;
            Mock::given(any())
                .respond_with(move |request: &Request| {
                    let body: serde_json::Value = request.body_json().unwrap();
                    ResponseTemplate::new(200)
                        .set_delay(std::time::Duration::from_millis(delay))
                        .set_body_json(
                            json!({"jsonrpc": "2.0", "id": body["id"], "result": answer}),
                        )
                })
                .mount(&node)
                .await;
            nodes.push(node);
        }
        let (service, database) = stored_service().await;
        service
            .serve(vec![crate::service::ChainEndpoints {
                capabilities: EndpointCapability::ALL.to_vec(),
                chain_id: chain,
                endpoints: nodes.iter().map(|node| node.uri()).collect(),
            }])
            .await
            .unwrap();
        (service, database, nodes)
    }

    /// The poll closes a send as failed on two servers' word, or on that of
    /// the only one the network has. One that says it failed while the other
    /// does not have it leaves it pending; one that says it succeeded is
    /// enough. A send neither has is asked of each once.
    #[tokio::test]
    async fn a_send_fails_on_two_servers_word_and_lands_on_one() {
        use TransactionStatus as S;
        let ran = |err: serde_json::Value| json!({"value": [{"confirmationStatus": "finalized", "slot": 17, "err": err}]});
        let failed = || ran(json!({"InstructionError": [0, {"Custom": 1}]}));
        let (landed, unknown) = (ran(serde_json::Value::Null), json!({"value": [null]}));
        for (first, second, status) in [
            (failed(), Some(unknown.clone()), S::Pending),
            (failed(), Some(landed.clone()), S::Confirmed),
            (failed(), Some(failed()), S::Failed),
            (failed(), None, S::Failed),
            (landed, Some(unknown.clone()), S::Confirmed),
            (unknown.clone(), Some(unknown.clone()), S::Pending),
        ] {
            let case = format!("{first} {second:?}");
            let neither = first == unknown;
            let answers: Vec<_> = [Some((0, first)), second.map(|answer| (100, answer))]
                .into_iter()
                .flatten()
                .collect();
            let (service, _database, nodes) = answering(Chain::Solana, &answers).await;
            let hash = bs58::encode([7u8; 64]).into_string();
            service
                .upsert_history_records(vec![record(
                    "sent",
                    Chain::Solana,
                    json!({"transactionHash": hash}),
                )])
                .await
                .unwrap();
            service
                .poll_pending_transactions(Chain::Solana)
                .await
                .unwrap();
            let sent = service.transaction("sent".into()).await.unwrap().unwrap();
            assert_eq!(sent.status, status, "{case}");
            if status == S::Pending {
                // Not a read that failed: its window is asked about next.
                let read = service
                    .fetch_pending_transaction_status(
                        Chain::Solana,
                        EndpointApi::SolanaJsonRpc,
                        &sent,
                    )
                    .await;
                assert_eq!(
                    read.unwrap(),
                    crate::api::transaction_status::TransactionStatus::Pending,
                    "{case}"
                );
            }
            if neither {
                // Once by the poll, and once above.
                for node in &nodes {
                    assert!(node.received_requests().await.unwrap().len() <= 2, "{case}");
                }
            }
        }
    }

    /// What a proof made after a send's window finds is one server's word
    /// where the send succeeded alone: that it failed, like that it never
    /// landed, takes two that say either.
    #[tokio::test]
    async fn a_proof_that_a_send_failed_takes_two_servers() {
        use UnlandedSend::{Expired, Landed};
        let ran = |succeeded| {
            Some(Landed(
                crate::api::transaction_status::TransactionStatus::Confirmed {
                    succeeded,
                    block: Some(7),
                },
            ))
        };
        let (landed, failed) = (ran(true), ran(false));
        for (first, second, proved) in [
            (failed, None, None),
            (failed, landed, landed),
            (failed, failed, failed),
            (failed, Some(Expired), Some(Expired)),
            (Some(Expired), None, None),
        ] {
            let servers = ["https://a.example".to_string(), "https://b.example".into()];
            let found = UnlandedSend::prove(&servers, |endpoint| async move {
                let answer = if endpoint.contains("a.example") {
                    first
                } else {
                    second
                };
                answer.ok_or_else(|| ApiError::rejected("cannot say"))
            })
            .await;
            assert_eq!(found.ok(), proved, "{first:?} {second:?}");
        }
        let alone = ["https://a.example".to_string()];
        let found = UnlandedSend::prove(
            &alone,
            |_| async move { Ok::<_, ApiError>(failed.unwrap()) },
        )
        .await;
        assert_eq!(found.ok(), failed);
    }

    /// A receipt of an EVM send closes it on one node's word, except one
    /// that says it reverted, and any of a send that shares its nonce with
    /// another: that one settles the other as failed.
    #[tokio::test]
    async fn a_receipt_that_fails_a_send_takes_two_nodes() {
        let receipt = |status: &str| {
            json!({"status": status, "blockNumber": "0x7", "gasUsed": "0x5208",
                "effectiveGasPrice": "0x1"})
        };
        let (landed, reverted) = (receipt("0x1"), receipt("0x0"));
        let none = serde_json::Value::Null;
        for (shares_nonce, first, second, outcome) in [
            (false, &landed, &none, Some(true)),
            (false, &reverted, &none, None),
            (false, &reverted, &reverted, Some(false)),
            (true, &landed, &none, None),
            (true, &landed, &reverted, None),
            (true, &landed, &landed, Some(true)),
        ] {
            let case = format!("{shares_nonce} {first} {second}");
            let (service, _database, _nodes) = answering(
                Chain::Ethereum,
                &[(0, first.clone()), (100, second.clone())],
            )
            .await;
            let sent = |id: &str, nonce: u64| {
                record(
                    id,
                    Chain::Ethereum,
                    json!({"transactionHash": format!("0x{id}"), "nonce": nonce,
                        "sourceAddress": "0x1111111111111111111111111111111111111111"}),
                )
            };
            service
                .upsert_history_records(vec![
                    sent("aa", 4),
                    sent("bb", if shares_nonce { 4 } else { 5 }),
                ])
                .await
                .unwrap();
            let read = service
                .evm_send_status(Chain::Ethereum, Some("wallet-1"), "0xAA")
                .await;
            match outcome {
                Some(succeeded) => {
                    assert_eq!(read.unwrap().unwrap().is_failed, !succeeded, "{case}");
                }
                None => assert!(read.is_err(), "{case}"),
            }
        }
    }

    /// A custom server that names no network is read from, so a send it has in
    /// a block confirms, but takes no broadcast; one that names the network
    /// does.
    #[tokio::test]
    async fn a_custom_server_that_names_no_network_is_read_and_takes_no_broadcast() {
        use crate::store::state::{AppSettingUpdate, StateCommand};
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};
        let chain = Chain::BitcoinSV;
        let hash = "ab".repeat(32);
        for (info, named) in [
            (ResponseTemplate::new(404), false),
            (
                ResponseTemplate::new(200).set_body_json(json!({"blocks": 9})),
                false,
            ),
            (
                ResponseTemplate::new(200).set_body_json(json!({"chain": "main", "blocks": 9})),
                true,
            ),
        ] {
            let server = MockServer::start().await;
            Mock::given(path("/chain/info"))
                .respond_with(info)
                .mount(&server)
                .await;
            Mock::given(path(format!("/tx/hash/{hash}")))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"txid": hash, "blockheight": 7})),
                )
                .mount(&server)
                .await;
            let (service, _database) = stored_service().await;
            let endpoint = server.uri();
            let update = AppSettingUpdate::AddCustomEndpoint {
                chain_id: chain,
                api: EndpointApi::Whatsonchain,
                endpoint: endpoint.clone(),
                capabilities: vec![
                    EndpointCapability::Verification,
                    EndpointCapability::Broadcast,
                ],
            };
            service
                .apply_state_command(StateCommand::SetAppSetting { update })
                .await
                .unwrap();
            let sent = record("sent", chain, json!({"transactionHash": hash}));
            service.upsert_history_records(vec![sent]).await.unwrap();
            service.poll_pending_transactions(chain).await.unwrap();
            let read = service.transaction("sent".into()).await.unwrap().unwrap();
            assert_eq!(read.status, TransactionStatus::Confirmed);
            let broadcast = service.validate_broadcast_endpoint(chain, &endpoint).await;
            assert_eq!(broadcast.is_ok(), named, "{broadcast:?}");
        }
    }

    /// A page of history, one server's word, confirms a send the poll reads
    /// but never fails it, and says nothing of one a block can include only
    /// without another: a replacement and what it replaced, and two sends at
    /// one nonce.
    #[tokio::test]
    async fn a_history_page_neither_fails_a_send_nor_settles_a_conflict() {
        use crate::send::stages::{NewArtifact, PreparedPayload, StoredSend, WalletOperation};
        use TransactionStatus as S;
        let (service, _database) = stored_service().await;
        for (chain, wallet) in [(Chain::Ethereum, "wallet-1"), (Chain::Bitcoin, "wallet-2")] {
            service
                .upsert_wallet(crate::store::state::WalletState::single_address(
                    wallet, "Main", chain, "address", None, true,
                ))
                .await
                .unwrap();
        }
        let evm = |id: &str, nonce: u64| {
            record(
                id,
                Chain::Ethereum,
                json!({"transactionHash": format!("0x{id}"), "nonce": nonce,
                    "sourceAddress": "0x1111111111111111111111111111111111111111"}),
            )
        };
        let bitcoin = |id: &str| {
            record(
                id,
                Chain::Bitcoin,
                json!({"transactionHash": id.repeat(32), "walletId": "wallet-2"}),
            )
        };
        let sends = vec![
            evm("aa", 4),
            evm("bb", 5),
            evm("cc", 6),
            evm("dd", 6),
            bitcoin("11"),
            bitcoin("22"),
            bitcoin("33"),
        ];
        service.upsert_history_records(sends.clone()).await.unwrap();
        // The signed send `22`, which replaces `33`.
        let request = crate::send::SendExecutionRequest {
            chain_id: Chain::Bitcoin,
            wallet_id: "wallet-2".into(),
            to_address: "to".into(),
            amount_str: "1".into(),
            contract_address: None,
            token_standard: None,
            token_decimals: None,
            fee_rate_svb: None,
            fee_sat: None,
            gas_budget: None,
            fee_amount: Some("0.0001".into()),
            evm_overrides: None,
            memo: None,
            coins: Vec::new(),
            additional_payments: Vec::new(),
            fee_priority: None,
            expires_at: None,
        };
        let mut replacement = StoredSend::prepared(
            NewArtifact {
                request,
                prepared: PreparedPayload::Stellar {
                    sequence: 1,
                    fee_stroops: 1,
                    amount_stroops: 1,
                },
                sender: "address".into(),
                asset: "BTC".into(),
                symbol: "BTC".into(),
                staking: None,
                operation: None,
                review: Default::default(),
                signing_payload_hex: String::new(),
            },
            |_, _| Default::default(),
        )
        .unwrap();
        replacement.view.stage = crate::send::stages::SendStage::Signed;
        replacement.view.transaction_hash = Some("22".repeat(32));
        replacement.view.operation = Some(WalletOperation::ReplaceTransaction {
            replaced: "33".repeat(32),
            cancel: false,
            asset: None,
        });
        let payload = serde_json::to_string(&replacement).unwrap();
        service
            .bound_database()
            .await
            .unwrap()
            .with_connection(|conn| {
                conn.execute(
                    "INSERT INTO send_artifacts (id, revision, payload) VALUES ('22', 0, ?1)",
                    [&payload],
                )
                .map_err(crate::wallet_db::error::DbError::from)
            })
            .unwrap();
        for (page, confirmed) in [(S::Failed, &[][..]), (S::Confirmed, &["aa", "bb", "11"])] {
            let rows = sends
                .iter()
                .map(|send| TransactionRecord {
                    id: format!("page-{}", send.id),
                    status: page,
                    ..send.clone()
                })
                .collect();
            service.merge_fetched_history(rows).await.unwrap();
            let stored = service.transactions().await.unwrap();
            assert_eq!(stored.len(), sends.len());
            for send in stored {
                let expected = if confirmed.contains(&send.id.as_str()) {
                    S::Confirmed
                } else {
                    S::Pending
                };
                assert_eq!(send.status, expected, "{page:?} {}", send.id);
                assert!(send.failure_reason.is_none());
            }
        }
    }
}
