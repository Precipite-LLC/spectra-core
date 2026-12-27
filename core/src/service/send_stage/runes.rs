//! A send of a rune from a Bitcoin wallet. Which outputs of the wallet's
//! addresses hold the rune is the Ordinals indexer's answer. The send
//! spends them first, enough to cover the amount, and its runestone moves
//! the amount to the recipient's output and every other rune those outputs
//! hold to an output back to the wallet, so nothing is left for the
//! protocol to place by default. Each of the two carries the network's
//! least output; the fee comes from the wallet's plain coins. An output
//! that holds an inscription as well is never spent: its inscription would
//! go with the first output's satoshis. Nor is one mined above what the
//! indexer has indexed, whose inscriptions it does not list yet.

use super::protocols::require_reviewed_fee;
use super::utxo::{FeePolicy, change_dust, select};
use super::*;
use crate::api::utxo::{Txid, UtxoInput};
use crate::send::account_utxo::PreparedAccountTransfer;
use crate::send::preview_types::{SendFeeTerms, SendPreview};
use crate::send::runes::{RuneId, transfer_runestone};
use crate::send::stages::{PreparedPayload, StoredSend, UtxoPreparedInput};
use std::collections::{BTreeMap, BTreeSet};

/// The runestone's edict output: the recipient's.
const RECIPIENT_OUTPUT: u32 = 0;
/// The runestone's pointer: the wallet's own output, after the recipient's.
const RETURN_OUTPUT: u32 = 1;

/// A rune's send before it is signed: what it spends and pays, what the
/// recipient's output holds, and the rate that priced it.
struct RunePlan {
    transfer: PreparedAccountTransfer,
    postage: u64,
    policy: FeePolicy,
}

impl WalletService {
    /// Plan the send of `amount` (in the rune's smallest unit) of `contract`
    /// to `recipient`, at `rate` or, without one, the network's: the
    /// wallet's outputs holding the rune, largest first, until they cover
    /// it; the recipient's output, the wallet's, the runestone; any change of
    /// coin back to `sender`. The quote and the build both plan here, so
    /// from the same coins and rate they come to the same fee.
    #[allow(clippy::too_many_arguments)]
    async fn plan_rune_transfer(
        &self,
        chain: Chain,
        wallet_id: &str,
        contract: Option<&str>,
        recipient: &str,
        sender: &str,
        amount: u128,
        rate: Option<&str>,
    ) -> Result<RunePlan, SpectraBridgeError> {
        if self
            .stored_wallet(wallet_id)
            .await?
            .multisig_policy
            .is_some()
        {
            return Err(SpectraBridgeError::invalid(
                "A multisig wallet spends from its Multisig page, where its signers sign.",
            ));
        }
        let rune = contract
            .and_then(RuneId::parse)
            .ok_or_else(|| SpectraBridgeError::invalid("invalid rune ID"))?;
        if amount == 0 {
            return Err(SpectraBridgeError::invalid("amount must be positive"));
        }
        // Every script before any provider read.
        let (recipient, silent) = crate::send::account_utxo::payment_script(chain, recipient)?;
        if silent.is_some() {
            return Err(SpectraBridgeError::invalid(
                "A rune is not sent to a silent payment address",
            ));
        }
        let own = crate::send::account_utxo::source_script(chain, sender)?;
        let own_dust = change_dust(chain, &own)?;
        let postage = change_dust(chain, &recipient)?;
        let payments = vec![
            (recipient, postage),
            (own.clone(), own_dust),
            (
                transfer_runestone(rune, amount, RECIPIENT_OUTPUT, RETURN_OUTPUT),
                0,
            ),
        ];
        let forced = self.rune_inputs(wallet_id, chain, rune, amount).await?;
        let policy = self.account_fee_policy(chain, rate).await?;
        let (mut plain, mut left_out) = self.free_and_held_inputs(chain, wallet_id).await?;
        let selection = self
            .select_reading_unlisted(&mut plain, &mut left_out, |coins| {
                select(
                    forced.clone(),
                    coins,
                    &payments,
                    &policy,
                    &own,
                    own_dust,
                    None,
                )
            })
            .await?;
        let mut outputs = payments;
        if selection.change > 0 {
            outputs.push((own, selection.change));
        }
        let prepared = PreparedAccountTransfer {
            inputs: selection.inputs,
            outputs,
            fee: selection.fee,
            protocol: self.account_protocol(chain).await?,
            silent_payments: Vec::new(),
        };
        prepared.validate()?;
        Ok(RunePlan {
            transfer: prepared,
            postage,
            policy,
        })
    }

    /// Build the send of `amount` (in the rune's smallest unit) of the
    /// request's rune to its recipient. Beside the rune it costs the network
    /// fee and the recipient's output; the quote states the two together,
    /// and the review the fee, with the output among the transfer's terms.
    pub(super) async fn prepare_rune_transfer(
        &self,
        chain: Chain,
        request: &mut crate::send::SendExecutionRequest,
        sender: &str,
        amount: u128,
    ) -> Result<PreparedPayload, SpectraBridgeError> {
        if request.memo.is_some()
            || !request.additional_payments.is_empty()
            || !request.coins.is_empty()
            || request.fee_sat.is_some()
        {
            return Err(SpectraBridgeError::invalid(
                "A rune is sent alone, to one recipient, from the coins that hold it",
            ));
        }
        let RunePlan {
            transfer, postage, ..
        } = self
            .plan_rune_transfer(
                chain,
                &request.wallet_id,
                request.contract_address.as_deref(),
                &request.to_address,
                sender,
                amount,
                request.fee_rate_svb.as_deref(),
            )
            .await?;
        let fee = u128::from(transfer.fee);
        require_reviewed_fee(chain, request, fee + u128::from(postage))?;
        request.fee_amount = Some(crate::amount::decimal::from_units(
            fee,
            u32::from(chain.native_decimals()),
        ));
        Ok(PreparedPayload::AccountTransfer(transfer))
    }

    /// A rune send's quote: the fee of the transaction the build makes from
    /// the wallet's coins as they stand, and the least output that carries
    /// the rune, which leaves the wallet with it. With no recipient entered
    /// it is priced to `address`, the wallet's own. The rune's balance is
    /// the caller's to fill in.
    pub(in crate::service) async fn preview_rune_send(
        &self,
        chain: Chain,
        wallet_id: &str,
        address: &str,
        contract: &str,
        amount: u128,
        destination: &str,
    ) -> Result<SendPreview, SpectraBridgeError> {
        let recipient = if destination.is_empty() {
            address
        } else {
            destination
        };
        let RunePlan {
            transfer,
            postage,
            policy,
        } = self
            .plan_rune_transfer(
                chain,
                wallet_id,
                Some(contract),
                recipient,
                address,
                amount,
                None,
            )
            .await?;
        let FeePolicy::Rate(rate) = &policy else {
            return Err(SpectraBridgeError::failure("Invalid fee rate"));
        };
        Ok(SendPreview {
            estimated_network_fee: crate::amount::decimal::from_units(
                u128::from(transfer.fee) + u128::from(postage),
                u32::from(chain.native_decimals()),
            ),
            fee_basis: Some(crate::error::LocalizableMessage::sentence(
                "Network fee and the least output that carries the token",
            )),
            terms: SendFeeTerms::Utxo {
                fee_rate_sat_vb: crate::amount::decimal::to_f64(rate).ceil() as u64,
                selected_input_count: i64::try_from(transfer.inputs.len()).unwrap_or(i64::MAX),
                // The recipient's output, the wallet's and the runestone
                // come before any change.
                uses_change_output: transfer.outputs.len() > 3,
                unlisted_balance: None,
            },
            ..Default::default()
        })
    }

    /// Before signing a rune's send: the Ordinals indexer lists each output
    /// it spends as plain or, the rune's own, in a list of inscribed ones
    /// read whole, as carrying no inscription.
    pub(super) async fn validate_rune_transfer(
        &self,
        stored: &StoredSend,
    ) -> Result<(), SpectraBridgeError> {
        let chain = stored.view.chain_id;
        if !chain.carries_ordinals() || stored.request.contract_address.is_none() {
            return Ok(());
        }
        let PreparedPayload::AccountTransfer(prepared) = &stored.prepared else {
            return Err(SpectraBridgeError::invalid("Expected an account transfer"));
        };
        let ordinals = self.ordinals_client(chain).await?;
        let indexed = ordinals.fetch_indexed_height().await?;
        let mut spent: BTreeMap<&str, BTreeSet<(Txid, u32)>> = BTreeMap::new();
        for input in &prepared.inputs {
            spent
                .entry(&input.source.address)
                .or_default()
                .insert((input.utxo.txid, input.utxo.vout));
        }
        for (address, mut spent) in spent {
            let plain = ordinals
                .fetch_indexed_plain_outpoints(address, indexed)
                .await?;
            spent.retain(|outpoint| !plain.items.contains(outpoint));
            if !spent.is_empty()
                && !inscribed_outpoints(&ordinals, address)
                    .await?
                    .is_disjoint(&spent)
            {
                return Err(SpectraBridgeError::failure(
                    "A coin this send spends carries an inscription; build and review again",
                ));
            }
        }
        Ok(())
    }

    /// The wallet's outputs holding `rune`, in blocks the indexer has
    /// indexed, that carry no inscription and are not frozen, largest
    /// holding first, until they hold `amount` of it.
    async fn rune_inputs(
        &self,
        wallet_id: &str,
        chain: Chain,
        rune: RuneId,
        amount: u128,
    ) -> Result<Vec<UtxoPreparedInput>, SpectraBridgeError> {
        let ordinals = self.ordinals_client(chain).await?;
        let indexed = ordinals.fetch_indexed_height().await?;
        let frozen = self.frozen_outpoints(wallet_id, chain).await?;
        let id = rune.to_string();
        let mut holding = Vec::new();
        for source in self.account_utxo_send_sources(wallet_id, chain).await? {
            let outputs = ordinals
                .fetch_rune_outputs(&source.address, &rune)
                .await?
                .whole()?;
            if outputs.is_empty() {
                continue;
            }
            let inscribed = inscribed_outpoints(&ordinals, &source.address).await?;
            for output in outputs {
                let held = output
                    .runes
                    .iter()
                    .filter(|balance| balance.id == id)
                    .try_fold(0u128, |sum, balance| sum.checked_add(balance.amount))
                    .ok_or_else(|| SpectraBridgeError::failure("token balance overflow"))?;
                if held == 0
                    || output.height == 0
                    || output.height > indexed
                    || inscribed.contains(&(output.txid, output.vout))
                    || frozen.contains(&(output.txid.to_string(), output.vout))
                {
                    continue;
                }
                holding.push((
                    held,
                    UtxoPreparedInput {
                        utxo: UtxoInput {
                            txid: output.txid,
                            vout: output.vout,
                            value: output.value,
                            script_pubkey: source.script_pubkey.clone(),
                        },
                        source: source.clone(),
                        height: None,
                    },
                ));
            }
        }
        // One a signed send already spends is not this send's to take.
        let taken = self
            .held_outpoints(
                chain,
                holding
                    .iter()
                    .map(|(_, input)| (input.utxo.txid, input.utxo.vout)),
            )
            .await?;
        holding.retain(|(_, input)| !taken.contains_key(&(input.utxo.txid, input.utxo.vout)));
        holding.sort_by_key(|(held, _)| std::cmp::Reverse(*held));
        let mut covered = 0u128;
        let mut inputs = Vec::new();
        for (held, input) in holding {
            if covered >= amount {
                break;
            }
            covered = covered.saturating_add(held);
            inputs.push(input);
        }
        if covered < amount {
            return Err(crate::send::error::SendError::insufficient_funds().into());
        }
        Ok(inputs)
    }
}

/// The outputs of `address` that carry inscriptions. A list cut short may
/// leave out an inscription on a rune output, which would then be spent as a
/// plain one, and is refused.
async fn inscribed_outpoints(
    ordinals: &crate::api::unisat_open_api::UnisatOpenApiClient,
    address: &str,
) -> Result<BTreeSet<(Txid, u32)>, SpectraBridgeError> {
    let inscribed = ordinals.fetch_inscribed_outputs(address).await?;
    if !inscribed.complete {
        return Err(SpectraBridgeError::failed(
            "The Ordinals indexer lists more inscribed coins at %@ than it pages, so a coin there holding this rune may carry an inscription, which would go with it.",
            [address],
        ));
    }
    Ok(inscribed
        .items
        .into_iter()
        .map(|output| (output.txid, output.vout))
        .collect())
}

#[cfg(test)]
#[path = "../tests/send_stage_runes.rs"]
mod tests;
