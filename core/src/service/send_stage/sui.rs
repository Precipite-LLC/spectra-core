//! Sui: building, revalidating, signing, expiring and cancelling its staged
//! transactions.
use super::evm_replacement::is_mined;
use super::fee_bump::not_replaceable;
use super::protocols::{StagedAmount, protocol_u64};
use super::*;
use crate::api::error::ApiError;
use crate::api::sui_graphql::SUI_COIN_TYPE;
use crate::registry::SUI_TRANSFER_GAS_BUDGET;
use crate::send::payload::SignedPayload;
use crate::send::preview_types::{SendFeeTerms, SendPreview};
use crate::send::sui::PreparedSuiMerge;
use crate::service::pending_status::UnlandedSend;
use crate::store::TransactionStatusChange;
use crate::store::persistence_models::{TransactionFailure, TransactionRecord};
use std::collections::{BTreeSet, HashMap};

/// The last epoch that can include `stored`'s transaction, where it has one.
fn last_epoch(stored: &StoredSend) -> Option<u64> {
    match &stored.prepared {
        PreparedPayload::Sui(transaction) => transaction.last_epoch,
        PreparedPayload::SuiMerge(merge) => merge.transaction.last_epoch,
        _ => None,
    }
}

/// Refuse a transaction not signed yet that ends before `whole`, the last
/// epoch one built now would be given. A signed one is good through its own
/// ([`WalletService::sui_signature_expired`]).
fn require_whole_epoch(stored: &StoredSend, whole: u64) -> Result<(), SpectraBridgeError> {
    if stored.submission.is_none() && last_epoch(stored).is_some_and(|last| last < whole) {
        return Err(SpectraBridgeError::failure(
            "The network's epoch changed; build and review again",
        ));
    }
    Ok(())
}

/// A signed send, as the settlement of a cancel weighs it.
struct CancelSide {
    id: String,
    /// The keys of what it reserves.
    reserved: Vec<String>,
}

impl CancelSide {
    fn of(send: &StoredSend) -> Result<Self, SpectraBridgeError> {
        Ok(Self {
            id: send.view.id.clone(),
            reserved: send
                .reservations()?
                .iter()
                .map(|reservation| reservation.key(send.view.chain_id))
                .collect(),
        })
    }
}

impl WalletService {
    /// Build the cancel of `original`, the wallet's own pending transaction
    /// `hash`: one paid with the same gas coins, which it merges into one the
    /// wallet keeps. A coin's version is used once, so only one of the two
    /// runs: validators take it for the first that consensus orders and drop
    /// the other (`try_acquire_owned_object_locks_post_consensus` in
    /// sui-core), freezing it for neither.
    pub(super) async fn sui_cancel(
        &self,
        original: &StoredSend,
        hash: String,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let chain = original.view.chain_id;
        let sender = original.view.sender.clone();
        let gas = original.prepared.sui_gas().ok_or_else(not_replaceable)?;
        let first = gas.first().ok_or_else(not_replaceable)?;
        let client = self.sui_transfer_client(chain).await?;
        // Its version moves with whatever uses it, the send included.
        client
            .validate_owned_sui_coin(
                &format!("0x{}", hex::encode(first.id)),
                &sender,
                first.version,
                &first.digest,
                first.balance,
            )
            .await?;
        let held = gas
            .iter()
            .try_fold(0u64, |total, coin| total.checked_add(coin.balance))
            .ok_or_else(|| ApiError::decode("Sui coin balances overflow their total"))?;
        let gas_price = client.fetch_reference_gas_price().await?;
        let last_epoch = self.sui_last_epoch(chain, 1).await?;
        let prepare = |budget: u64| {
            PreparedSuiMerge::prepare(
                &sender,
                SUI_COIN_TYPE,
                budget,
                gas_price,
                gas.to_vec(),
                Vec::new(),
                last_epoch,
                None,
            )
        };
        let trial = prepare(SUI_TRANSFER_GAS_BUDGET.min(held))?;
        let budget = crate::service::wallet_sui_coins::merge_budget(
            &client,
            &trial.transaction.bytes,
            gas_price,
        )
        .await?;
        let prepared = prepare(budget)?;
        let network_fee = crate::amount::decimal::from_units(
            u128::from(budget),
            u32::from(chain.native_decimals()),
        );
        let request = crate::send::SendExecutionRequest {
            chain_id: chain,
            wallet_id: original.view.wallet_id.clone(),
            to_address: sender.clone(),
            amount_str: "0".into(),
            contract_address: None,
            token_standard: None,
            token_decimals: None,
            fee_rate_svb: None,
            fee_sat: None,
            gas_budget: Some(network_fee.clone()),
            fee_amount: Some(network_fee.clone()),
            evm_overrides: None,
            memo: None,
            coins: Vec::new(),
            additional_payments: Vec::new(),
            fee_priority: None,
            expires_at: None,
            references: Vec::new(),
        };
        self.save_prepared_send(NewArtifact {
            sender,
            asset: chain.coin_symbol().into(),
            symbol: chain.coin_symbol().into(),
            staking: None,
            operation: Some(WalletOperation::ReplaceTransaction {
                replaced: hash,
                cancel: true,
                asset: None,
            }),
            review: SendArtifactReview {
                total: Some(network_fee),
                ..SendArtifactReview::default()
            },
            signing_payload_hex: hex::encode(&prepared.transaction.bytes),
            request,
            prepared: PreparedPayload::SuiMerge(prepared),
        })
        .await
    }

    /// Settle each cancel on `chain` against the transaction it cancels, from
    /// their records: one that ran, whether or not it succeeded, used the gas
    /// coins of the other, which is failed, replaced by it, and frees what it
    /// reserves. The pending poll takes two servers' word for either
    /// (`contested_hashes`).
    pub(in crate::service) async fn settle_sui_cancels(
        &self,
        chain: Chain,
    ) -> Result<Vec<TransactionStatusChange>, SpectraBridgeError> {
        if !chain.cancels_with_gas_coins() {
            return Ok(Vec::new());
        }
        let wallets: BTreeSet<String> = self
            .fetch_all_history_records()
            .await?
            .into_iter()
            .filter(|record| {
                record.chain_id == chain && record.status == TransactionStatus::Pending
            })
            .filter_map(|record| record.wallet_id)
            .collect();
        let mut pairs = Vec::new();
        for wallet in wallets {
            let database = self.bound_database().await?;
            let sends = tokio::task::spawn_blocking(move || {
                crate::wallet_db::stated_signed_sends_for_wallet(&database, chain, &wallet)
            })
            .await??;
            for cancel in &sends {
                let Some(WalletOperation::ReplaceTransaction { replaced, .. }) =
                    &cancel.view.operation
                else {
                    continue;
                };
                if let Some(send) = sends
                    .iter()
                    .find(|send| send.view.transaction_hash.as_ref() == Some(replaced))
                {
                    pairs.push((CancelSide::of(cancel)?, CancelSide::of(send)?));
                }
            }
        }
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        let database = self.bound_database().await?;
        let mut changes = tokio::task::spawn_blocking(move || {
            crate::wallet_db::history_update_chain_checked(&database, chain, |conn, rows| {
                let mut rows: HashMap<String, TransactionRecord> =
                    rows.into_iter().map(|row| (row.id.clone(), row)).collect();
                let mut writes = Vec::new();
                let mut changes = Vec::new();
                for (cancel, send) in &pairs {
                    let mined = |side: &CancelSide| rows.get(&side.id).is_some_and(is_mined);
                    let (winner, loser) = match (mined(cancel), mined(send)) {
                        (true, false) => (cancel, send),
                        (false, true) => (send, cancel),
                        _ => continue,
                    };
                    crate::wallet_db::send_release_lost(
                        conn,
                        &winner.id,
                        &winner.reserved,
                        std::slice::from_ref(&loser.id),
                    )?;
                    let Some(transaction_hash) = rows
                        .get(&winner.id)
                        .and_then(|row| row.transaction_hash.clone())
                    else {
                        continue;
                    };
                    let Some(row) = rows
                        .get_mut(&loser.id)
                        .filter(|row| row.status == TransactionStatus::Pending)
                    else {
                        continue;
                    };
                    row.status = TransactionStatus::Failed;
                    row.failure_reason = Some(TransactionFailure::Replaced { transaction_hash });
                    writes.push(row.clone());
                    changes.push(TransactionStatusChange {
                        id: row.id.clone(),
                        chain_id: chain,
                        transaction_hash: row.transaction_hash.clone(),
                        old_status: TransactionStatus::Pending,
                        new_status: TransactionStatus::Failed,
                        status_changed: true,
                        notify: false,
                    });
                }
                Ok::<_, SpectraBridgeError>((writes, changes))
            })
        })
        .await
        .map_err(SpectraBridgeError::failure)??;
        self.record_status_changes(&mut changes).await;
        Ok(changes)
    }

    /// Recheck a prepared Sui transaction against the chain.
    pub(super) async fn validate_sui_state(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<(), SpectraBridgeError> {
        let PreparedPayload::Sui(prepared) = &stored.prepared else {
            return self.require_sui_epoch(chain, stored).await;
        };
        let mut request = stored.request.clone();
        let PreparedPayload::Sui(refreshed) = self
            .prepare_staged_protocol(chain, &mut request, &stored.view.sender)
            .await?
        else {
            return Err(SpectraBridgeError::failure("Not a Sui transaction"));
        };
        if let Some(whole) = refreshed.last_epoch {
            require_whole_epoch(stored, whole)?;
        }
        let refreshed = refreshed.dated_as(prepared);
        if serde_json::to_vec(&refreshed)? != serde_json::to_vec(prepared)? {
            return Err(SpectraBridgeError::failure(
                "Sui objects or gas changed; build and review again",
            ));
        }
        Ok(())
    }

    /// The last epoch to give a transaction built now, with at least `whole`
    /// epochs ahead of it, each about a day. Validators take one through its
    /// last epoch (`TransactionData::validity_check` in sui-types), and the
    /// network's own can end a minute from now, so that one does not count.
    /// It is the lower of two servers' ([`Self::lowest_of_two`]): one alone
    /// could put the end years away.
    pub(in crate::service) async fn sui_last_epoch(
        &self,
        chain: Chain,
        whole: u64,
    ) -> Result<u64, SpectraBridgeError> {
        self.lowest_of_two(
            chain,
            |epoch: &u64| *epoch,
            |node| async move { Ok(SuiClient::new(node).fetch_epoch().await?) },
        )
        .await?
        .checked_add(whole)
        .ok_or_else(|| ApiError::decode("Sui: epoch out of range").into())
    }

    /// Refuse to sign `stored`'s transaction once a new epoch leaves less
    /// than a whole one before it expires.
    pub(in crate::service) async fn require_sui_epoch(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<(), SpectraBridgeError> {
        require_whole_epoch(stored, self.sui_last_epoch(chain, 1).await?)
    }

    /// Whether a signed Sui transaction can no longer land: its last epoch
    /// has ended. One without a last epoch always can.
    pub(super) async fn sui_signature_expired(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<bool, SpectraBridgeError> {
        let Some(last) = last_epoch(stored) else {
            return Ok(false);
        };
        self.agreed_expiry(chain, |node| async move {
            Ok(SuiClient::new(node).fetch_epoch().await? > last)
        })
        .await
    }

    /// What `stored`'s last epoch proves of a send its status read did not
    /// find ([`Self::sui_expired`]). Open for one that has none.
    pub(in crate::service) async fn sui_unlanded(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<UnlandedSend, SpectraBridgeError> {
        let (Some(last), Some(digest)) = (
            last_epoch(stored),
            stored
                .submission
                .as_ref()
                .and_then(|submission| submission.transaction_hash.as_deref()),
        ) else {
            return Ok(UnlandedSend::Open);
        };
        // Built with one whole epoch ahead of it ([`Self::sui_last_epoch`]).
        self.sui_expired(chain, digest, last.saturating_sub(1), last)
            .await
    }

    /// Whether the transaction `digest`, which only the epochs `first` to
    /// `last` can have included, never landed: a node past the last of them
    /// that still keeps the first does not hold it.
    pub(in crate::service) async fn sui_expired(
        &self,
        chain: Chain,
        digest: &str,
        first: u64,
        last: u64,
    ) -> Result<UnlandedSend, SpectraBridgeError> {
        let endpoints = self
            .endpoints_for(chain, &[EndpointCapability::Verification])
            .await?;
        Ok(UnlandedSend::prove(&endpoints, |endpoint| async move {
            Ok::<_, ApiError>(
                match SuiClient::new(Arc::new(vec![endpoint]))
                    .find_transaction_between(digest, first, last)
                    .await?
                {
                    None => UnlandedSend::Expired,
                    Some(status) => UnlandedSend::Landed(status),
                },
            )
        })
        .await?)
    }

    /// Verified servers that hold the coins and price and simulate a transfer.
    async fn sui_transfer_client(&self, chain: Chain) -> Result<SuiClient, SpectraBridgeError> {
        Ok(SuiClient::new(
            self.endpoints_for(
                chain,
                &[
                    EndpointCapability::Verification,
                    EndpointCapability::Balance,
                    EndpointCapability::Fee,
                ],
            )
            .await?,
        ))
    }

    /// Build a transfer that signs the request's gas budget, and write what a
    /// simulation says it is charged into the request as its fee. One the
    /// simulation refuses is not built.
    pub(super) async fn prepare_sui(
        &self,
        chain: Chain,
        request: &mut crate::send::SendExecutionRequest,
        sender: &str,
        staged: StagedAmount,
    ) -> Result<PreparedPayload, SpectraBridgeError> {
        if chain.mainnet_counterpart() != Chain::Sui {
            return Err(SpectraBridgeError::failure("Not a Sui network"));
        }
        let gas_budget = request
            .gas_budget
            .as_deref()
            .map(|v| crate::send::payload::fee_units(v, 9))
            .transpose()?
            .unwrap_or(SUI_TRANSFER_GAS_BUDGET);
        let client = self.sui_transfer_client(chain).await?;
        let prepared = crate::send::sui::prepare_any_transfer(
            &client,
            Some(chain),
            sender,
            &request.to_address,
            protocol_u64(staged.amount)?,
            gas_budget,
            request.contract_address.as_deref(),
            self.sui_last_epoch(chain, 1).await?,
        )
        .await?;
        let charge = prepared.simulated_charge(&client).await?;
        request.fee_amount = Some(crate::amount::decimal::from_units(
            u128::from(charge),
            u32::from(chain.native_decimals()),
        ));
        Ok(PreparedPayload::Sui(prepared))
    }

    /// What a transfer of `amount` of SUI, or of `coin_type`, is charged by a
    /// simulation, beside the gas budget it signs. More than the wallet can
    /// send is priced as the most it can, and no recipient as the wallet
    /// itself. The whole budget is held out of the wallet's SUI, so what is
    /// left of it is the most SUI a send can carry. With nothing to simulate
    /// the fee stated is the budget.
    pub(in crate::service) async fn preview_sui_send(
        &self,
        chain: Chain,
        address: &str,
        recipient: Option<&str>,
        coin_type: Option<&str>,
        amount: u128,
    ) -> Result<SendPreview, SpectraBridgeError> {
        let client = self.sui_transfer_client(chain).await?;
        let balance = client.fetch_balance(address).await?;
        let affordable = balance.mist.checked_sub(SUI_TRANSFER_GAS_BUDGET);
        let maximum = affordable.unwrap_or(0);
        let sendable = match (coin_type, affordable) {
            (_, None) => 0,
            (None, Some(sui)) => u128::from(sui),
            (Some(coin_type), Some(_)) => client.fetch_coin_balance(address, coin_type).await?,
        };
        let charge = match amount.min(sendable) {
            0 => SUI_TRANSFER_GAS_BUDGET,
            sent => {
                crate::send::sui::prepare_any_transfer(
                    &client,
                    Some(chain),
                    address,
                    recipient.unwrap_or(address),
                    protocol_u64(sent)?,
                    SUI_TRANSFER_GAS_BUDGET,
                    coin_type,
                    self.sui_last_epoch(chain, 1).await?,
                )
                .await?
                .simulated_charge(&client)
                .await?
            }
        };
        let units = |mist: u64| {
            crate::amount::decimal::from_units(u128::from(mist), u32::from(chain.native_decimals()))
        };
        Ok(SendPreview {
            estimated_network_fee: units(charge),
            spendable_balance: units(balance.mist),
            max_sendable: units(maximum),
            terms: SendFeeTerms::Budget {
                maximum_fee: units(SUI_TRANSFER_GAS_BUDGET),
            },
            ..Default::default()
        })
    }

    pub(super) async fn sign_staged_sui(
        &self,
        stored: &StoredSend,
        signer: &crate::service::send_identity::ResolvedSendIdentity,
    ) -> Result<(SignedPayload, Option<String>), SpectraBridgeError> {
        let seed = || crate::send::keys::Ed25519Seed::from_hex(&signer.private_key_hex);
        Ok(match &stored.prepared {
            PreparedPayload::SuiMerge(merge) => {
                let p = &merge.transaction;
                let (bytes, signature) = p.clone().sign(&seed()?)?;
                (
                    SignedPayload::Sui {
                        transaction: bytes,
                        signature,
                    },
                    Some(p.transaction_digest()),
                )
            }
            PreparedPayload::Sui(p) => {
                let (bytes, signature) = p.clone().sign(&seed()?)?;
                (
                    SignedPayload::Sui {
                        transaction: bytes,
                        signature,
                    },
                    Some(p.transaction_digest()),
                )
            }
            _ => {
                return Err(SpectraBridgeError::failure("Not a Sui transaction"));
            }
        })
    }
}

#[cfg(test)]
#[path = "../tests/send_stage_sui.rs"]
mod tests;
