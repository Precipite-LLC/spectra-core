//! Tron: building, revalidating, signing and expiring its staged
//! transactions.
use super::protocols::{StagedAmount, protocol_u64, require_reviewed_fee};
use super::*;
use crate::api::error::ApiError;
use crate::api::tron_http::{SolidBlock, TokenTransfer};
use crate::send::payload::SignedPayload;
use crate::send::tron::PoolBurn;

/// How far past a transaction's expiration, in milliseconds, this device's
/// clock and a node's newest solidified block must both be before the node's
/// not finding it shows it never landed. The rule needs none; an endpoint
/// answers from several nodes, one of which may be a little behind another.
const UNLANDED_MARGIN_MS: u64 = 60_000;

/// How long a block slot lasts, java-tron's `BLOCK_PRODUCED_INTERVAL`.
const BLOCK_INTERVAL_MS: u64 = 3_000;

/// The number of the block `reference` names. It holds only that number's
/// last two bytes, so of the numbers ending in them this is the one nearest
/// to where `tip` puts the transaction's time; the block's own time then says
/// whether it is that one.
fn reference_number(reference: &crate::send::tron::RawReference, tip: &SolidBlock) -> Option<u64> {
    let slots = tip.timestamp_ms.saturating_sub(reference.timestamp) / BLOCK_INTERVAL_MS;
    let highest = tip.number.saturating_sub(slots).saturating_add(0x7fff);
    let ending = u64::from(u16::from_be_bytes(reference.ref_bytes));
    highest.checked_sub(highest.wrapping_sub(ending) & 0xffff)
}

/// The most empty blocks read on the way to one that is not. A send can be
/// in the 20 blocks of its minute; the rest is for a reference that was old
/// when it was built, and for a multisig session, which lasts longer.
const MOST_EMPTY_BLOCKS: usize = 100;

/// Whether any of the solidified `blocks` holds a transaction, found by
/// reading them in turn up to the first that does. Refused where `node`'s
/// receipts do not hold that block's first one.
async fn indexes_first_of(
    node: &TronHttpClient,
    blocks: impl Iterator<Item = u64>,
) -> Result<bool, ApiError> {
    for (empty, number) in blocks.enumerate() {
        if empty == MOST_EMPTY_BLOCKS {
            return Err(ApiError::rejected(
                "Tron node's blocks around the transaction's time are empty",
            ));
        }
        let block = node.fetch_solid_block(Some(number)).await?;
        if let Some(first) = &block.first_transaction {
            return if node.fetch_receipt_block(first).await? == Some(number) {
                Ok(true)
            } else {
                Err(ApiError::rejected(
                    "Tron node does not index the blocks the transaction could be in",
                ))
            };
        }
    }
    Ok(false)
}

impl WalletService {
    /// Recheck a prepared Tron transaction against the chain.
    pub(super) async fn validate_tron_state(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<(), SpectraBridgeError> {
        match &stored.prepared {
            PreparedPayload::Tron(prepared)
                if stored
                    .request
                    .contract_address
                    .as_deref()
                    .is_some_and(|id| {
                        chain.token_standard_for_identifier(id)
                            == Some(crate::registry::TokenStandard::Trc10)
                    }) =>
            {
                self.validate_tron_permission(chain, prepared, &stored.view.sender)
                    .await?;
                let fee = self
                    .validate_trc10_funds(chain, prepared, &stored.request, &stored.view.sender)
                    .await?;
                let reviewed = stored
                    .request
                    .fee_amount
                    .as_deref()
                    .ok_or_else(|| SpectraBridgeError::invalid("Missing TRC-10 fee budget"))?;
                if crate::send::payload::fee_units(reviewed, u32::from(chain.native_decimals()))?
                    < fee
                {
                    return Err(SpectraBridgeError::failure(
                        "TRC-10 fee budget changed; review again",
                    ));
                }
            }
            // The account's permissions again: a key taken out of them since
            // the review would be refused only at broadcast. Then what the
            // transfer burns, and burns once the shared pool of free
            // bandwidth is spent, each no more than the review states.
            PreparedPayload::Tron(prepared) => {
                self.validate_tron_permission(chain, prepared, &stored.view.sender)
                    .await?;
                let (burn, pool) = self
                    .require_tron_funds(chain, prepared, &stored.view.sender)
                    .await?;
                let reviewed = stored.request.fee_amount.as_deref().and_then(|fee| {
                    crate::amount::decimal::to_units(fee, u32::from(chain.native_decimals()))
                });
                let sun = |pool: Option<PoolBurn>| pool.map_or(0, |pool| pool.sun);
                if reviewed.is_none_or(|reviewed| reviewed < u128::from(burn))
                    || sun(prepared.pool) < sun(pool)
                {
                    return Err(SpectraBridgeError::failure(
                        "Network fee changed; build and review again",
                    ));
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// What `prepared`, a TRX or TRC-20 transfer from `sender`, burns, and
    /// what it burns beside that once the network's shared pool of free
    /// bandwidth is spent, read from a verified node. Refused where the
    /// network would fail it: a TRX balance short of the amount and the
    /// burn, or of what a token transfer must hold
    /// ([`crate::send::tron::token_funds_required`]), a token call that
    /// fails, or one needing more energy than its `fee_limit` pays for.
    async fn require_tron_funds(
        &self,
        chain: Chain,
        prepared: &crate::send::tron::PreparedTronTransfer,
        sender: &str,
    ) -> Result<(u64, Option<PoolBurn>), SpectraBridgeError> {
        use crate::send::tron_multisig::{TronPayment, base58, decode};
        let bytes = prepared.bandwidth_bytes()?;
        let client = TronHttpClient::new(
            self.endpoints_for(
                chain,
                &[EndpointCapability::Verification, EndpointCapability::Fee],
            )
            .await?,
        );
        let symbol = chain.coin_symbol();
        let coin = |sun: u64| {
            crate::amount::decimal::from_units(u128::from(sun), u32::from(chain.native_decimals()))
        };
        match decode(&prepared.raw)?.payment {
            TronPayment::Trx { to, amount } => {
                let costs = client
                    .fetch_transfer_costs(sender, Some(&base58(&to)), None)
                    .await?;
                let burn = crate::send::tron::native_burn(&costs, bytes)?;
                let required = amount
                    .checked_add(burn)
                    .ok_or_else(|| SpectraBridgeError::failure("Amount overflow"))?;
                if costs.balance_sun < required {
                    return Err(SpectraBridgeError::failed(
                        "Insufficient %@ for the amount plus the network fee (requires %@ %@).",
                        [symbol, coin(required).as_str(), symbol],
                    ));
                }
                let pool =
                    crate::send::tron::native_burn_if_pool_spent(&costs, bytes)?.map(|sun| {
                        PoolBurn {
                            sun,
                            covered: required
                                .checked_add(sun)
                                .is_some_and(|both| both <= costs.balance_sun),
                        }
                    });
                Ok((burn, pool))
            }
            TronPayment::Trc20 {
                contract,
                to,
                amount,
                fee_limit,
            } => {
                let (contract, to) = (base58(&contract), base58(&to));
                let token = TokenTransfer {
                    contract: &contract,
                    to: &to,
                    amount,
                    lands_by_ms: prepared.expiration(),
                };
                let costs = client
                    .fetch_transfer_costs(sender, None, Some(token))
                    .await?;
                let energy = crate::send::tron::token_energy(chain, &costs, fee_limit)?;
                crate::send::tron::require_token_funds(chain, &costs, bytes, energy, 0)?;
                let pool = crate::send::tron::bandwidth_burn_if_pool_spent(&costs, bytes)?
                    .map(|sun| PoolBurn { sun, covered: true });
                Ok((crate::send::tron::token_burn(&costs, bytes, energy)?, pool))
            }
            TronPayment::Trc10 { .. } => Err(SpectraBridgeError::invalid(
                "Transaction identity was altered",
            )),
        }
    }

    pub(super) async fn prepare_tron(
        &self,
        chain: Chain,
        request: &mut crate::send::SendExecutionRequest,
        sender: &str,
        staged: StagedAmount,
    ) -> Result<PreparedPayload, SpectraBridgeError> {
        let StagedAmount { eps, amount, .. } = staged;
        let to = request.to_address.as_str();
        Ok(match chain.mainnet_counterpart() {
            Chain::Tron => {
                use crate::send::tron::{Transfer, prepare_transfer_under};
                let trc10 = request.contract_address.as_deref().is_some_and(|id| {
                    chain.token_standard_for_identifier(id)
                        == Some(crate::registry::TokenStandard::Trc10)
                });
                let transfer = match request.contract_address.as_deref() {
                    Some(asset_id)
                        if chain.token_standard_for_identifier(asset_id)
                            == Some(crate::registry::TokenStandard::Trc10) =>
                    {
                        Transfer::Trc10 {
                            asset_id,
                            to,
                            amount: protocol_u64(amount)?,
                        }
                    }
                    Some(contract) => Transfer::Token {
                        contract,
                        to,
                        amount,
                        fee_limit: crate::send::tron::TRC20_FEE_LIMIT_SUN,
                    },
                    None => Transfer::Native {
                        to,
                        amount: protocol_u64(amount)?,
                    },
                };
                let client = TronHttpClient::new(eps);
                let reference = if trc10 {
                    client.transfer_reference_for().await?
                } else {
                    client.transfer_reference().await?
                };
                let contract_type = match &transfer {
                    Transfer::Native { .. } => crate::send::tron_multisig::TRANSFER_CONTRACT,
                    Transfer::Trc10 { .. } => crate::send::tron_multisig::TRANSFER_ASSET_CONTRACT,
                    Transfer::Token { .. } => crate::send::tron_multisig::TRIGGER_SMART_CONTRACT,
                };
                let permission = self
                    .tron_permission_alone(chain, sender, contract_type)
                    .await?;
                let mut prepared =
                    prepare_transfer_under(sender, transfer, reference, permission, 60_000)?;
                // What the transfer burns is the fee its review states. A
                // TRC-10 one counts its bandwidth as burned whoever pays.
                let (fee, pool) = if trc10 {
                    let fee = self
                        .validate_trc10_funds(chain, &prepared, request, sender)
                        .await?;
                    (fee, None)
                } else {
                    self.require_tron_funds(chain, &prepared, sender).await?
                };
                prepared.pool = pool;
                require_reviewed_fee(chain, request, u128::from(fee))?;
                request.fee_amount = Some(crate::amount::decimal::from_units(
                    u128::from(fee),
                    u32::from(chain.native_decimals()),
                ));
                PreparedPayload::Tron(prepared)
            }
            _ => {
                return Err(SpectraBridgeError::failure("Not a Tron network"));
            }
        })
    }

    pub(super) async fn sign_staged_tron(
        &self,
        stored: &StoredSend,
        signer: &crate::service::send_identity::ResolvedSendIdentity,
    ) -> Result<(SignedPayload, Option<String>), SpectraBridgeError> {
        Ok(match &stored.prepared {
            PreparedPayload::Tron(p) => {
                if p.expiration() <= (crate::store::now_unix() * 1000.0) as u64 {
                    return Err(SpectraBridgeError::failure(
                        "Tron transaction expired; build and review again",
                    ));
                }
                let key = signer.private_key()?;
                (
                    SignedPayload::Hex(hex::encode(p.sign(&key)?)),
                    Some(p.txid()),
                )
            }
            _ => {
                return Err(SpectraBridgeError::failure("Not a Tron transaction"));
            }
        })
    }

    /// Whether a signed Tron transaction can no longer land.
    pub(super) async fn tron_signature_expired(
        &self,
        stored: &StoredSend,
    ) -> Result<bool, SpectraBridgeError> {
        let now = crate::store::now_unix();
        Ok(match &stored.prepared {
            PreparedPayload::Tron(p) => now * 1000.0 >= p.expiration() as f64,
            _ => false,
        })
    }

    /// Whether a signed transaction that a status read did not find landed.
    /// A block takes a transaction only while its parent is dated before the
    /// transaction's expiration (`validateCommon` of java-tron's `Manager`),
    /// so a solidified block dated past it, which nothing replaces, has every
    /// block that could hold it at or below it. Once that block is
    /// [`UNLANDED_MARGIN_MS`] past the expiration, as this device's clock
    /// is, the node that has it and finds the transaction in neither of its
    /// indexes proves it never landed. Those indexes must first find the
    /// first transaction of the lowest and of the highest block that could
    /// hold it and is not empty ([`indexes_first_of`]): a node that keeps no
    /// receipts, dropped them or is still indexing lacks one of the two.
    /// Where every one of those blocks is empty, they are the proof. Every
    /// block that could hold it is above the one whose number its reference
    /// ends in, or there is none: a block takes a transaction only where its
    /// reference is that block of the block's own chain (`validateTapos`),
    /// so one that references a block the network dropped never lands. None
    /// is further above it than the slots between its time and the
    /// expiration, as two blocks are at least one apart. The node finding the
    /// transaction gives its outcome. Open until then.
    pub(in crate::service) async fn tron_unlanded(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<crate::service::pending_status::UnlandedSend, SpectraBridgeError> {
        use crate::service::pending_status::UnlandedSend;
        let PreparedPayload::Tron(prepared) = &stored.prepared else {
            return Ok(UnlandedSend::Open);
        };
        let Some(hash) = stored
            .submission
            .as_ref()
            .and_then(|submission| submission.transaction_hash.as_deref())
        else {
            return Ok(UnlandedSend::Open);
        };
        self.tron_expired(chain, &prepared.reference, hash).await
    }

    /// [`Self::tron_unlanded`], of a transaction with no stored send, as a
    /// multisig session's is.
    pub(in crate::service) async fn tron_expired(
        &self,
        chain: Chain,
        sent: &crate::send::tron::RawReference,
        hash: &str,
    ) -> Result<crate::service::pending_status::UnlandedSend, SpectraBridgeError> {
        use crate::api::transaction_status::TransactionStatus;
        use crate::service::pending_status::UnlandedSend;
        let closes = sent.expiration.saturating_add(UNLANDED_MARGIN_MS);
        if crate::store::now_unix() * 1000.0 < closes as f64 {
            return Ok(UnlandedSend::Open);
        }
        let endpoints = self
            .endpoints_for(chain, &[EndpointCapability::Verification])
            .await?;
        Ok(UnlandedSend::prove(&endpoints, |endpoint| async move {
            let node = TronHttpClient::new(Arc::new(vec![endpoint]));
            let tip = node.fetch_solid_block(None).await?;
            if tip.timestamp_ms < closes {
                return Err(ApiError::rejected(
                    "Tron node has not solidified the transaction's expiration",
                ));
            }
            let reference = node
                .fetch_solid_block(Some(reference_number(sent, &tip).ok_or_else(|| {
                    ApiError::rejected("Tron node's tip is below the transaction's reference")
                })?))
                .await?;
            // The one number of that ending dated within its turn before the
            // expiration: whatever a block could check the reference against.
            let turn = u64::from(u16::MAX) * BLOCK_INTERVAL_MS;
            if reference.timestamp_ms >= sent.expiration
                || reference.timestamp_ms.saturating_add(turn) < sent.expiration
            {
                return Err(ApiError::rejected(
                    "Tron node's block is not from the transaction's time",
                ));
            }
            let slots = (sent.expiration - reference.timestamp_ms).div_ceil(BLOCK_INTERVAL_MS);
            let held = reference.number + 1..=(reference.number + slots).min(tip.number);
            if indexes_first_of(&node, held.clone()).await? {
                indexes_first_of(&node, held.rev()).await?;
            }
            match node.fetch_transaction_status(hash).await? {
                TransactionStatus::Pending if node.holds_transaction(hash).await? => Err(
                    ApiError::rejected("Tron node holds the transaction without its receipt"),
                ),
                TransactionStatus::Pending => Ok(UnlandedSend::Expired),
                status => Ok(UnlandedSend::Landed(status)),
            }
        })
        .await?)
    }

    async fn validate_trc10_funds(
        &self,
        chain: Chain,
        prepared: &crate::send::tron::PreparedTronTransfer,
        request: &crate::send::SendExecutionRequest,
        sender: &str,
    ) -> Result<u64, SpectraBridgeError> {
        let id = request
            .contract_address
            .as_deref()
            .ok_or_else(|| SpectraBridgeError::invalid("Missing TRC-10 ID"))?;
        let decimals = request
            .token_decimals
            .ok_or_else(|| SpectraBridgeError::invalid("Missing TRC-10 precision"))?;
        let amount = crate::amount::input::parse_raw_amount(&request.amount_str, decimals)?;
        let amount = u64::try_from(amount)
            .ok()
            .filter(|n| *n > 0 && *n <= i64::MAX as u64)
            .ok_or_else(|| {
                SpectraBridgeError::invalid("TRC-10 amount exceeds positive int64 protocol range")
            })?;
        // The reviewed transfer, encoded under the same reference, is the
        // transaction's bytes or another transaction.
        let reviewed = crate::send::tron::encode(
            sender,
            crate::send::tron::Transfer::Trc10 {
                asset_id: id,
                to: &request.to_address,
                amount,
            },
            &prepared.reference,
        )?;
        if reviewed.raw != prepared.raw {
            return Err(SpectraBridgeError::invalid(
                "TRC-10 transaction differs from the reviewed transfer",
            ));
        }
        if prepared.expiration() <= (crate::store::now_unix() * 1000.0) as u64 {
            return Err(SpectraBridgeError::failure(
                "Tron transaction expired; build and review again",
            ));
        }
        let state = TronHttpClient::new(
            self.endpoints_for(
                chain,
                &[
                    EndpointCapability::Verification,
                    EndpointCapability::TokenBalance,
                    EndpointCapability::Fee,
                ],
            )
            .await?,
        )
        .fetch_trc10_transfer_state(
            id,
            sender,
            Some(&request.to_address),
            prepared.bandwidth_bytes()?,
        )
        .await?;
        if u32::from(state.token.metadata.decimals) != decimals {
            return Err(SpectraBridgeError::failure(
                "TRC-10 precision changed; review again",
            ));
        }
        if state.token.balance_raw < amount {
            return Err(SpectraBridgeError::failure(
                "Insufficient TRC-10 token balance",
            ));
        }
        if state
            .recipient_balance
            .checked_add(amount)
            .is_none_or(|sum| sum > i64::MAX as u64)
        {
            return Err(SpectraBridgeError::failure(
                "TRC-10 recipient balance would exceed the protocol range",
            ));
        }
        if state.native_balance < state.fee_budget_sun {
            return Err(SpectraBridgeError::failure(
                "Insufficient TRX for the TRC-10 bandwidth and account activation budget",
            ));
        }
        Ok(state.fee_budget_sun)
    }
}

#[cfg(test)]
#[path = "../tests/send_stage_tron.rs"]
mod tests;
