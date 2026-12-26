//! Cancelling a Monero send that no daemon holds, and settling the sends
//! that spend the same outputs.
use super::evm_replacement::is_mined;
use super::*;
use crate::api::http::agreed;
use crate::api::monero_daemon_rpc as rpc;
use crate::api::transaction_status::TransactionStatus as Placed;
use crate::send::monero_local::PreparedMoneroTransaction;
use crate::store::TransactionStatusChange;
use crate::store::persistence_models::{TransactionFailure, TransactionRecord};
use crate::store::wallet_domain::TransactionKind;
use std::collections::{BTreeSet, HashMap};

/// How many blocks deep one of the sends that spend the same outputs has to
/// be before the others are failed: the depth Monero's own rules ask of an
/// output before it is spent.
pub(super) const SETTLED_BLOCKS: u64 = 10;

/// A signed Monero send, as [`WalletService::settle_monero_cancels`] weighs
/// it.
struct Rival {
    id: String,
    hash: String,
    images: BTreeSet<String>,
    /// The keys of what it reserves.
    reserved: Vec<String>,
}

impl Rival {
    /// `None` for a send that is not a signed Monero one.
    fn of(send: &StoredSend) -> Result<Option<Self>, SpectraBridgeError> {
        let (PreparedPayload::Monero(prepared), Some(hash)) =
            (&send.prepared, &send.view.transaction_hash)
        else {
            return Ok(None);
        };
        Ok(Some(Self {
            id: send.view.id.clone(),
            hash: hash.clone(),
            images: prepared.input_key_images.iter().cloned().collect(),
            reserved: send
                .reservations()?
                .iter()
                .map(|reservation| reservation.key(send.view.chain_id))
                .collect(),
        }))
    }
}

/// What the daemons say of a send its record calls confirmed.
enum Standing {
    /// Deep enough to settle the sends it conflicts with.
    Settled,
    /// In no block any more, as after a reorganization.
    Gone,
}

impl WalletService {
    /// Refuse while a block or the pool of any daemon asked spends one of
    /// `images`: no daemon that holds one transaction with a key image takes
    /// another (`tx_memory_pool::add_tx` in monerod). Two servers have to
    /// answer that they hold none, or the only one there is.
    pub(super) async fn refuse_held_monero(
        &self,
        chain: Chain,
        images: &[String],
    ) -> Result<(), SpectraBridgeError> {
        let configured = self
            .configured_chain_endpoints(chain, &[EndpointCapability::Verification])
            .await;
        let daemons: Vec<String> = self
            .network_checks
            .admit_agreeing(chain, configured)
            .await?
            .into_iter()
            .map(|endpoint| endpoint.url)
            .collect();
        let images = images
            .iter()
            .map(|image| {
                <[u8; 32]>::try_from(hex::decode(image)?.as_slice())
                    .map_err(|_| SpectraBridgeError::failure("Invalid Monero key image"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        if rpc::any_image_spent(&daemons, &images).await? {
            return Err(SpectraBridgeError::invalid(
                "A Monero node still holds this send, or a block does, so none would take its cancel. It can be cancelled once no node holds it.",
            ));
        }
        Ok(())
    }

    /// Build the cancel of `original`, the wallet's own pending send `hash`,
    /// once no daemon holds it: a transaction that spends the same outputs,
    /// in the same rings, back to the wallet at today's fee. The
    /// send's bytes stay good, and whoever kept them can submit them again,
    /// so either of the two can be the one mined, which the review says.
    pub(super) async fn monero_cancel(
        &self,
        original: &StoredSend,
        replaced: &PreparedMoneroTransaction,
        hash: String,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let chain = original.view.chain_id;
        let wallet_id = original.view.wallet_id.clone();
        let database = self.bound_database().await?;
        let id = wallet_id.clone();
        let sends = tokio::task::spawn_blocking(move || {
            crate::wallet_db::signed_sends_for_wallet(&database, chain, &id)
        })
        .await??;
        if sends.iter().any(|send| {
            matches!(
                &send.view.operation,
                Some(WalletOperation::ReplaceTransaction { replaced, .. }) if *replaced == hash
            )
        }) {
            return Err(SpectraBridgeError::invalid(
                "This send already has a signed cancel. Send that one again, or discard it if it was never sent.",
            ));
        }
        self.refuse_held_monero(chain, &replaced.input_key_images)
            .await?;
        let priority = original.request.fee_priority.unwrap_or_default();
        let prepared = self
            .prepare_monero_cancel(&wallet_id, replaced, priority)
            .await?;
        let returned = prepared
            .payments
            .first()
            .map(|payment| payment.amount)
            .ok_or_else(|| SpectraBridgeError::failure("A Monero cancel pays the wallet"))?;
        let units =
            |value: u128| crate::amount::decimal::from_units(value, chain.native_decimals().into());
        let request = crate::send::SendExecutionRequest {
            chain_id: chain,
            wallet_id,
            to_address: original.view.sender.clone(),
            amount_str: units(returned.into()),
            contract_address: None,
            token_standard: None,
            token_decimals: None,
            fee_rate_svb: None,
            fee_sat: None,
            gas_budget: None,
            fee_amount: Some(units(prepared.fee.into())),
            evm_overrides: None,
            memo: None,
            coins: Vec::new(),
            additional_payments: Vec::new(),
            fee_priority: Some(priority),
            expires_at: None,
            references: Vec::new(),
        };
        self.save_prepared_send(NewArtifact {
            sender: original.view.sender.clone(),
            asset: chain.coin_symbol().into(),
            symbol: chain.coin_symbol().into(),
            staking: None,
            operation: Some(WalletOperation::ReplaceTransaction {
                replaced: hash,
                cancel: true,
                asset: None,
            }),
            review: SendArtifactReview {
                warnings: vec![ReviewWarning::CancelledMayLand {
                    blocks: SETTLED_BLOCKS,
                }],
                total: Some(units(u128::from(returned) + u128::from(prepared.fee))),
                ..SendArtifactReview::default()
            },
            signing_payload_hex: String::new(),
            request,
            prepared: PreparedPayload::Monero(prepared),
        })
        .await
    }

    /// The wallet's pending Monero sends on `chain` that a signed cancel
    /// names: either of the two can still be mined, so the same payment made
    /// again could be paid twice. None on another network.
    pub(in crate::service) async fn cancelled_monero_sends(
        &self,
        chain: Chain,
        wallet_id: &str,
    ) -> Result<Vec<StoredSend>, SpectraBridgeError> {
        if !chain.cancels_by_key_images() {
            return Ok(Vec::new());
        }
        let database = self.bound_database().await?;
        let wallet = wallet_id.to_string();
        let sends = tokio::task::spawn_blocking(move || {
            crate::wallet_db::stated_signed_sends_for_wallet(&database, chain, &wallet)
        })
        .await??;
        let cancelled: BTreeSet<String> = sends
            .iter()
            .filter_map(|send| match &send.view.operation {
                Some(WalletOperation::ReplaceTransaction { replaced, .. }) => {
                    Some(replaced.clone())
                }
                _ => None,
            })
            .collect();
        let mut pending = Vec::new();
        for send in sends {
            if send
                .view
                .transaction_hash
                .as_ref()
                .is_some_and(|hash| cancelled.contains(hash))
                && self
                    .history_record(&send.view.id)
                    .await?
                    .is_some_and(|record| record.status == TransactionStatus::Pending)
            {
                pending.push(send);
            }
        }
        Ok(pending)
    }

    /// Settle the wallets' Monero sends on `chain` that spend the same
    /// outputs, a send and its cancels, once one of them is mined and
    /// [`SETTLED_BLOCKS`] deep by two servers' word: a key image is spent
    /// once, so the others are failed, replaced by it, and what they reserve
    /// is freed. Until then each stays pending, since a reorganization can
    /// still put another in its place; one whose block was undone is pending
    /// again. A failed read settles nothing.
    pub(in crate::service) async fn settle_monero_cancels(
        &self,
        chain: Chain,
    ) -> Result<Vec<TransactionStatusChange>, SpectraBridgeError> {
        if !chain.cancels_by_key_images() {
            return Ok(Vec::new());
        }
        let records: HashMap<String, TransactionRecord> = self
            .fetch_all_history_records()
            .await?
            .into_iter()
            .filter(|record| record.chain_id == chain)
            .map(|record| (record.id.clone(), record))
            .collect();
        let pending = |id: &str| {
            records
                .get(id)
                .is_some_and(|record| record.status == TransactionStatus::Pending)
        };
        let mined = |id: &str| records.get(id).is_some_and(is_mined);
        let wallets: BTreeSet<String> = records
            .values()
            .filter(|record| pending(&record.id) || record.kind == TransactionKind::CancelSend)
            .filter_map(|record| record.wallet_id.clone())
            .collect();
        // Each mined send, with the ids of the others that share a key image
        // with it and are not failed. Two are called mined where a
        // reorganization put one in the other's place.
        let mut conflicts: Vec<(Rival, Vec<String>)> = Vec::new();
        for wallet in wallets {
            let database = self.bound_database().await?;
            let sends = tokio::task::spawn_blocking(move || {
                crate::wallet_db::stated_signed_sends_for_wallet(&database, chain, &wallet)
            })
            .await??;
            let mut rivals = Vec::new();
            for send in &sends {
                rivals.extend(Rival::of(send)?);
            }
            let others: Vec<(String, BTreeSet<String>)> = rivals
                .iter()
                .filter(|rival| pending(&rival.id) || mined(&rival.id))
                .map(|rival| (rival.id.clone(), rival.images.clone()))
                .collect();
            for rival in rivals.into_iter().filter(|rival| mined(&rival.id)) {
                let lost: Vec<String> = others
                    .iter()
                    .filter(|(id, images)| *id != rival.id && !images.is_disjoint(&rival.images))
                    .map(|(id, _)| id.clone())
                    .collect();
                if !lost.is_empty() {
                    conflicts.push((rival, lost));
                }
            }
        }
        let mut settled = Vec::new();
        for (mined, lost) in conflicts {
            if let Ok(Some(standing)) = self.monero_standing(chain, &mined.hash).await {
                settled.push((mined, lost, standing));
            }
        }
        if settled.is_empty() {
            return Ok(Vec::new());
        }
        let database = self.bound_database().await?;
        let mut changes = tokio::task::spawn_blocking(move || {
            crate::wallet_db::history_update_chain_checked(&database, chain, |conn, rows| {
                let mut rows: HashMap<String, TransactionRecord> =
                    rows.into_iter().map(|row| (row.id.clone(), row)).collect();
                let mut writes = Vec::new();
                let mut changes = Vec::new();
                let mut change = |row: &mut TransactionRecord, to: TransactionStatus| {
                    let from = std::mem::replace(&mut row.status, to);
                    writes.push(row.clone());
                    changes.push(TransactionStatusChange {
                        id: row.id.clone(),
                        chain_id: chain,
                        transaction_hash: row.transaction_hash.clone(),
                        old_status: from,
                        new_status: to,
                        status_changed: true,
                        notify: false,
                    });
                };
                for (mined, lost, standing) in &settled {
                    match standing {
                        Standing::Gone => {
                            if let Some(row) = rows.get_mut(&mined.id).filter(|row| is_mined(row)) {
                                row.receipt_block_number = None;
                                change(row, TransactionStatus::Pending);
                            }
                        }
                        Standing::Settled => {
                            for id in lost {
                                let Some(row) = rows
                                    .get_mut(id)
                                    .filter(|row| row.status == TransactionStatus::Pending)
                                else {
                                    continue;
                                };
                                row.failure_reason = Some(TransactionFailure::Replaced {
                                    transaction_hash: mined.hash.clone(),
                                });
                                change(row, TransactionStatus::Failed);
                                crate::wallet_db::send_release_lost(
                                    conn,
                                    &mined.id,
                                    &mined.reserved,
                                    std::slice::from_ref(id),
                                )?;
                            }
                        }
                    }
                }
                Ok::<_, SpectraBridgeError>((writes, changes))
            })
        })
        .await
        .map_err(SpectraBridgeError::failure)??;
        for change in &changes {
            if change.new_status == TransactionStatus::Pending {
                self.record_status_poll(
                    change.id.clone(),
                    crate::service::StatusPollOutcome::Pending,
                )
                .await;
            }
        }
        self.record_status_changes(&mut changes).await;
        Ok(changes)
    }

    /// Where the transaction `hash`, once seen in a block, stands by two
    /// servers' word, or the only one there is; `None` while its block is
    /// not [`SETTLED_BLOCKS`] deep.
    async fn monero_standing(
        &self,
        chain: Chain,
        hash: &str,
    ) -> Result<Option<Standing>, SpectraBridgeError> {
        let daemons = self.monero_daemons(chain).await?;
        let placed = agreed(
            &daemons,
            |one, other| one == other,
            |daemon| async move { rpc::fetch_transaction_status(&daemon, hash).await },
        )
        .await?;
        let Placed::Confirmed {
            block: Some(block), ..
        } = placed
        else {
            return Ok(Some(Standing::Gone));
        };
        let deep = block.saturating_add(SETTLED_BLOCKS);
        let height = rpc::agreed_height(&daemons, deep).await?;
        Ok((height >= deep).then_some(Standing::Settled))
    }
}
