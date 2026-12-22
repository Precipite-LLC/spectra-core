//! Algorand: building, revalidating, signing and expiring a payment of
//! ALGO, its send preview and its status.
use std::sync::Arc;

use super::protocols::{StagedAmount, require_reviewed_fee};
use super::*;
use crate::api::algod::{AlgodClient, AlgorandAccount, AlgorandParams};
use crate::api::algorand_indexer::AlgorandIndexerClient;
use crate::api::transaction_status::TransactionStatus;
use crate::send::algorand::{AlgorandKey, AlgorandPaymentTerms};
use crate::send::payload::SignedPayload;
use crate::send::preview_types::SendPreview;

/// The most a payment's fee may be, in microAlgos: 1 ALGO, a thousand
/// times the consensus minimum (`MinTxnFee`). A node's fee per byte is zero
/// until the network is congested, then doubles each round that two or
/// more full blocks wait in its pool, without limit; a payment pays this
/// only after about a dozen such rounds, and one node's figure above it is
/// refused rather than signed.
const MAX_FEE: u64 = 1_000_000;

/// How far, in seconds, the timestamp of the round a node states as its last
/// may be from this device's clock.
///
/// A block's timestamp is its proposer's clock in whole seconds, never
/// before its predecessor's and at most 25 seconds after it
/// (`MaxTimestampIncrement`), and a node that follows the chain states a
/// round at most one round (under 3 seconds) old. A round whose timestamp is
/// ahead of the clock has not happened yet: a payment valid from it is
/// refused now and valid later. One far behind is a node that has stopped
/// following the chain, whose account reads are as old and whose round
/// leaves a payment less of its window. 60 seconds allows for a device clock
/// most of a minute off either way.
const CHAIN_TIME_TOLERANCE_SECS: u64 = 60;

/// How many rounds past a payment's last valid round an indexer must have
/// read before its word that it has no such transaction closes the send: an
/// indexer answers from replicas, which can lag the one that stated its
/// round.
const UNLANDED_MARGIN_ROUNDS: u64 = 20;

/// The least time, in milliseconds, from one round's certificate to the
/// next: go-algorand's period-0 filter timeout at its lowest, the 2.5
/// seconds of `dynamicFilterTimeoutLowerBound` (since consensus v39 the
/// dynamic timeout is held between it and `AgreementFilterTimeoutPeriod0`,
/// 3 seconds since v38 and more before). A participant enters a round only
/// on the previous round's certificate and soft-votes only when that timeout
/// fires, so no round is certified sooner after the one before it.
const MIN_ROUND_MILLIS: u64 = 2_500;

/// This device's clock, in whole seconds since the Unix epoch.
fn device_seconds() -> i64 {
    crate::wallet_db::now_secs()
}

/// The device time, in whole seconds, before which `prepared` cannot have
/// expired, for a payment stored at `created_at`. Its first valid round was
/// the node's last when it was built, dated within
/// [`CHAIN_TIME_TOLERANCE_SECS`] of the device's clock just before
/// `created_at`, and its last valid round comes no sooner than
/// [`MIN_ROUND_MILLIS`] a round after that: 2,440 seconds after building for
/// a window of 1,000 rounds. A server that states the window has passed
/// before then is wrong, whatever else it states. The build's reads after
/// the round's check put `created_at` a little later than the check, never
/// earlier, so the time errs toward keeping a payment open.
fn earliest_expiry(
    created_at: f64,
    prepared: &crate::send::algorand::PreparedAlgorandPayment,
) -> i64 {
    let window = prepared.last_valid.saturating_sub(prepared.first_valid);
    let least = window.saturating_mul(MIN_ROUND_MILLIS) / 1_000;
    (created_at as i64)
        .saturating_sub(CHAIN_TIME_TOLERANCE_SECS as i64)
        .saturating_add(i64::try_from(least).unwrap_or(i64::MAX))
}

/// Refuse a round whose block's `timestamp` is more than
/// [`CHAIN_TIME_TOLERANCE_SECS`] from `device`, this device's clock.
fn within_chain_time(chain: Chain, timestamp: i64, device: i64) -> Result<(), SpectraBridgeError> {
    let apart = timestamp.abs_diff(device);
    if apart > CHAIN_TIME_TOLERANCE_SECS {
        return Err(SpectraBridgeError::failed(
            "This device's clock is %@ seconds from %@'s network time; check the clock and the network's endpoint.",
            [apart.to_string(), chain.chain_display_name().to_string()],
        ));
    }
    Ok(())
}

/// The suggested parameters of the first node of `eps` whose last round is
/// held to this device's clock: the same node's header of that round, on
/// `chain`'s network, is [`within_chain_time`]. A payment's first valid
/// round is that last round, so a node cannot date one ahead of the chain
/// without also stating a header for a round that has not happened.
async fn current_params(
    chain: Chain,
    eps: &[String],
) -> Result<AlgorandParams, SpectraBridgeError> {
    crate::api::http::race(eps, |endpoint| async move {
        let client = AlgodClient::new(Arc::new(vec![endpoint]));
        let params = client.fetch_params(chain).await?;
        within_chain_time(
            chain,
            client.fetch_round_time(chain, params.last_round).await?,
            device_seconds(),
        )?;
        Ok::<_, SpectraBridgeError>(params)
    })
    .await
}

/// `fee`, in microAlgos, refused above [`MAX_FEE`].
fn within_ceiling(fee: u64) -> Result<u64, SpectraBridgeError> {
    if fee > MAX_FEE {
        return Err(SpectraBridgeError::failure(format!(
            "Algorand asks a fee of {fee} microAlgos, above the {MAX_FEE} Spectra pays at most"
        )));
    }
    Ok(fee)
}

/// The fee a payment of `terms` pays at `params`, refused above
/// [`MAX_FEE`].
fn network_fee(
    chain: Chain,
    terms: AlgorandPaymentTerms<'_>,
    params: &AlgorandParams,
) -> Result<u64, SpectraBridgeError> {
    within_ceiling(crate::send::algorand::fee_for(
        chain,
        terms,
        params.fee_per_byte,
        params.min_fee,
    )?)
}

/// Refuse an account that has been rekeyed: the network takes only its
/// authorized address's signature, which the wallet's key is not.
fn require_own_signer(chain: Chain, account: &AlgorandAccount) -> Result<(), SpectraBridgeError> {
    match &account.auth_address {
        Some(auth) => Err(SpectraBridgeError::failed(
            "This %@ account is rekeyed to %@, whose key signs for it instead of this wallet's.",
            [chain.chain_display_name(), auth.as_str()],
        )),
        None => Ok(()),
    }
}

/// Refuse a payment that leaves its recipient below its minimum balance,
/// which the network refuses: an address holding nothing must receive at
/// least 0.1 ALGO to exist.
fn require_receiver_minimum(
    chain: Chain,
    receiver: &AlgorandAccount,
    amount: u128,
) -> Result<(), SpectraBridgeError> {
    if u128::from(receiver.amount).saturating_add(amount) < u128::from(receiver.min_balance) {
        let units = |value: u64| {
            crate::amount::decimal::from_units(
                u128::from(value),
                u32::from(chain.native_decimals()),
            )
        };
        return Err(SpectraBridgeError::failed(
            "The recipient must hold at least %@ %@ after this payment; it holds %@ %@.",
            [
                units(receiver.min_balance).as_str(),
                chain.coin_symbol(),
                units(receiver.amount).as_str(),
                chain.coin_symbol(),
            ],
        ));
    }
    Ok(())
}

/// The amount plus the fee, refused unless the sender's ALGO above its
/// minimum balance covers it.
fn require_funds(
    chain: Chain,
    sender: &AlgorandAccount,
    amount: u128,
    fee: u64,
) -> Result<(), SpectraBridgeError> {
    let required = amount
        .checked_add(u128::from(fee))
        .ok_or_else(|| SpectraBridgeError::failure("Amount overflow"))?;
    if u128::from(sender.spendable()) < required {
        let decimals = u32::from(chain.native_decimals());
        let symbol = chain.coin_symbol();
        return Err(SpectraBridgeError::failed(
            "Insufficient %@ for the amount plus the network fee, above the %@ %@ the account must keep (requires %@ %@).",
            [
                symbol,
                crate::amount::decimal::from_units(u128::from(sender.min_balance), decimals)
                    .as_str(),
                symbol,
                crate::amount::decimal::from_units(required, decimals).as_str(),
                symbol,
            ],
        ));
    }
    Ok(())
}

impl WalletService {
    async fn algod_client(
        &self,
        chain: Chain,
        needs: &[EndpointCapability],
    ) -> Result<AlgodClient, SpectraBridgeError> {
        Ok(AlgodClient::new(self.endpoints_for(chain, needs).await?))
    }

    pub(super) async fn prepare_algorand(
        &self,
        chain: Chain,
        request: &mut crate::send::SendExecutionRequest,
        sender: &str,
        staged: StagedAmount,
    ) -> Result<PreparedPayload, SpectraBridgeError> {
        if request.contract_address.is_some() {
            return Err(SpectraBridgeError::failure(
                "Algorand sends carry ALGO only; Algorand Standard Assets are not supported",
            ));
        }
        if request.memo.is_some() {
            return Err(SpectraBridgeError::failure(
                "An Algorand payment carries no memo",
            ));
        }
        // A reviewed fee higher than the network asks is kept: it is what
        // the person agreed to pay. It is held to the ceiling the network's
        // fee is, so the fee signed is within it whichever of the two sets
        // it.
        let reviewed = request
            .fee_amount
            .as_deref()
            .map(|fee| crate::send::payload::fee_units(fee, u32::from(chain.native_decimals())))
            .transpose()?
            .map(within_ceiling)
            .transpose()?;
        let params = current_params(chain, &staged.eps).await?;
        let client = AlgodClient::new(Arc::clone(&staged.eps));
        let account = client.fetch_account(sender).await?;
        require_own_signer(chain, &account)?;
        let to = request.to_address.clone();
        let terms = |fee: u64| AlgorandPaymentTerms {
            sender,
            receiver: &to,
            amount: staged.amount,
            fee,
            first_valid: params.last_round,
            last_valid: params.last_round + crate::registry::ALGORAND_MAX_TXN_LIFE,
        };
        let priced = network_fee(chain, terms(1), &params)?;
        require_reviewed_fee(chain, request, u128::from(priced))?;
        let fee = priced.max(reviewed.unwrap_or(0));
        let prepared = crate::send::algorand::prepare_payment(chain, terms(fee))?;
        if prepared.receiver != prepared.sender {
            require_receiver_minimum(
                chain,
                &client.fetch_account(&prepared.receiver).await?,
                prepared.amount,
            )?;
        }
        require_funds(chain, &account, prepared.amount, fee)?;
        request.fee_amount = Some(crate::amount::decimal::from_units(
            u128::from(fee),
            u32::from(chain.native_decimals()),
        ));
        Ok(PreparedPayload::Algorand(prepared))
    }

    /// Recheck a prepared payment against the chain: the same network, a
    /// node held to this device's clock that has reached the first valid
    /// round, or is a round short of it, and not the last, a sender its key
    /// signs for with the ALGO to pay, and a recipient the payment leaves
    /// above its minimum.
    pub(super) async fn validate_algorand_state(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<(), SpectraBridgeError> {
        let PreparedPayload::Algorand(prepared) = &stored.prepared else {
            return Ok(());
        };
        let network = chain.algorand_network()?;
        if prepared.genesis_id != network.genesis_id
            || prepared.genesis_hash != network.genesis_hash
        {
            return Err(SpectraBridgeError::failure(
                "Algorand transaction was prepared for another network",
            ));
        }
        let eps = self
            .endpoints_for(
                chain,
                &[
                    EndpointCapability::Verification,
                    EndpointCapability::Balance,
                ],
            )
            .await?;
        let round = current_params(chain, &eps).await?.last_round;
        if round >= prepared.last_valid {
            return Err(SpectraBridgeError::failure(
                "Algorand transaction expired; build and review again",
            ));
        }
        // A node takes a transaction into the round after its last.
        if prepared.first_valid > round.saturating_add(1) {
            return Err(SpectraBridgeError::failure(
                "Algorand transaction is valid only from a round the network has not reached; build and review again",
            ));
        }
        let client = AlgodClient::new(eps);
        let account = client.fetch_account(&prepared.sender).await?;
        require_own_signer(chain, &account)?;
        require_funds(chain, &account, prepared.amount, prepared.fee)?;
        if prepared.receiver != prepared.sender {
            require_receiver_minimum(
                chain,
                &client.fetch_account(&prepared.receiver).await?,
                prepared.amount,
            )?;
        }
        Ok(())
    }

    pub(super) async fn sign_staged_algorand(
        &self,
        chain: Chain,
        stored: &StoredSend,
        signer: &crate::service::send_identity::ResolvedSendIdentity,
    ) -> Result<(SignedPayload, Option<String>), SpectraBridgeError> {
        let PreparedPayload::Algorand(prepared) = &stored.prepared else {
            return Err(SpectraBridgeError::failure("Not an Algorand transaction"));
        };
        let key = AlgorandKey::from_bytes(&signer.private_key()?)?;
        let (signed, txid) = prepared.sign(chain, &key)?;
        Ok((SignedPayload::Hex(hex::encode(signed)), Some(txid)))
    }

    /// Whether a signed Algorand payment can no longer be committed: the
    /// network is at or past its last valid round.
    pub(super) async fn algorand_signature_expired(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<bool, SpectraBridgeError> {
        let PreparedPayload::Algorand(prepared) = &stored.prepared else {
            return Ok(false);
        };
        Ok(self
            .algod_client(chain, &[EndpointCapability::Verification])
            .await?
            .fetch_params(chain)
            .await?
            .last_round
            >= prepared.last_valid)
    }

    /// Whether a signed payment that a status read did not find landed: once
    /// this device's clock is past [`earliest_expiry`] and a verified node is
    /// at or past its last valid round, an indexer that has read
    /// [`UNLANDED_MARGIN_ROUNDS`] rounds past it, asked next, has it or
    /// proves it was never committed. A node alone cannot: it looks through
    /// only its last 1,000 rounds, which no longer reach back to the first
    /// valid round of a 1,000-round window that has passed, and reads a
    /// block it lacks as one without the transaction. Open while the clock
    /// is short of that time, the node short of the last valid round, or no
    /// indexer has read that far: a node and an indexer that both misstate
    /// the chain cannot close a payment before the clock allows it.
    pub(in crate::service) async fn algorand_unlanded(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<crate::service::pending_status::UnlandedSend, SpectraBridgeError> {
        use crate::service::pending_status::UnlandedSend;
        let PreparedPayload::Algorand(prepared) = &stored.prepared else {
            return Ok(UnlandedSend::Open);
        };
        let Some(txid) = stored
            .submission
            .as_ref()
            .and_then(|submission| submission.transaction_hash.as_deref())
        else {
            return Ok(UnlandedSend::Open);
        };
        if device_seconds() < earliest_expiry(stored.view.created_at, prepared) {
            return Ok(UnlandedSend::Open);
        }
        if !self.algorand_signature_expired(chain, stored).await? {
            return Ok(UnlandedSend::Open);
        }
        let closes = prepared.last_valid.saturating_add(UNLANDED_MARGIN_ROUNDS);
        let indexers = self
            .api_endpoints(
                chain,
                crate::api::endpoint::EndpointApi::AlgorandIndexer,
                &[EndpointCapability::History],
            )
            .await?;
        crate::api::http::race(&indexers, |endpoint| async move {
            let client = AlgorandIndexerClient::new(Arc::new(vec![endpoint]));
            if client.fetch_round().await? < closes {
                return Err(SpectraBridgeError::failure(
                    "Algorand indexer has not read past the payment's last valid round",
                ));
            }
            Ok(match client.fetch_confirmed_round(chain, txid).await? {
                Some(round) => UnlandedSend::Landed(TransactionStatus::Confirmed {
                    succeeded: true,
                    block: Some(round),
                }),
                None => UnlandedSend::Expired,
            })
        })
        .await
    }

    /// Whether `txid` has been committed: from a verified node, which
    /// remembers its pool and last 1,000 rounds, then from an indexer for
    /// an older one. Unknown to both, it is still pending.
    pub(in crate::service) async fn algorand_transaction_status(
        &self,
        chain: Chain,
        txid: &str,
    ) -> Result<TransactionStatus, SpectraBridgeError> {
        let client = self
            .algod_client(chain, &[EndpointCapability::Verification])
            .await?;
        if let Some(status) = client.fetch_transaction_status(txid).await? {
            return Ok(status);
        }
        let indexers = self
            .api_endpoints(
                chain,
                crate::api::endpoint::EndpointApi::AlgorandIndexer,
                &[EndpointCapability::History],
            )
            .await?;
        Ok(
            match AlgorandIndexerClient::new(Arc::new(indexers))
                .fetch_confirmed_round(chain, txid)
                .await?
            {
                Some(round) => TransactionStatus::Confirmed {
                    succeeded: true,
                    block: Some(round),
                },
                None => TransactionStatus::Pending,
            },
        )
    }

    /// An Algorand send's quote: the fee a payment from `address` pays now,
    /// and what it can send above the minimum balance it must keep.
    pub(in crate::service) async fn preview_algorand_send(
        &self,
        chain: Chain,
        address: &str,
    ) -> Result<SendPreview, SpectraBridgeError> {
        let client = self
            .algod_client(
                chain,
                &[
                    EndpointCapability::Fee,
                    EndpointCapability::Balance,
                    EndpointCapability::Verification,
                ],
            )
            .await?;
        let params = client.fetch_params(chain).await?;
        let account = client.fetch_account(address).await?;
        let fee = network_fee(
            chain,
            AlgorandPaymentTerms {
                sender: address,
                receiver: address,
                amount: u128::from(u64::MAX),
                fee: 1,
                first_valid: params.last_round,
                last_valid: params.last_round + crate::registry::ALGORAND_MAX_TXN_LIFE,
            },
            &params,
        )?;
        let units = |value: u64| {
            crate::amount::decimal::from_units(
                u128::from(value),
                u32::from(chain.native_decimals()),
            )
        };
        let spendable = account.spendable();
        Ok(SendPreview {
            estimated_network_fee: units(fee),
            spendable_balance: units(spendable),
            max_sendable: units(spendable.saturating_sub(fee)),
            fee_basis: Some(crate::error::LocalizableMessage::sentence(
                "Network minimum fee; the account's minimum balance is kept",
            )),
            ..Default::default()
        })
    }
}

#[cfg(test)]
#[path = "../tests/send_stage_algorand.rs"]
mod tests;
