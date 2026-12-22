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

use super::utxo::{change_dust, select};
use super::*;
use crate::api::utxo::{Txid, UtxoInput};
use crate::send::account_utxo::PreparedAccountTransfer;
use crate::send::runes::{RuneId, transfer_runestone};
use crate::send::stages::{PreparedPayload, StoredSend, UtxoPreparedInput};
use std::collections::{BTreeMap, BTreeSet};

/// The runestone's edict output: the recipient's.
const RECIPIENT_OUTPUT: u32 = 0;
/// The runestone's pointer: the wallet's own output, after the recipient's.
const RETURN_OUTPUT: u32 = 1;

impl WalletService {
    /// Build the send of `amount` (in the rune's smallest unit) of the
    /// request's rune to its recipient: the wallet's outputs holding the
    /// rune, largest first, until they cover it; the recipient's output,
    /// the wallet's, the runestone; any change of coin back to `sender`.
    pub(super) async fn prepare_rune_transfer(
        &self,
        chain: Chain,
        request: &crate::send::SendExecutionRequest,
        sender: &str,
        amount: u128,
    ) -> Result<PreparedPayload, SpectraBridgeError> {
        if self
            .stored_wallet(&request.wallet_id)
            .await?
            .multisig_policy
            .is_some()
        {
            return Err(SpectraBridgeError::invalid(
                "A multisig wallet spends from its Multisig page, where its signers sign.",
            ));
        }
        if request.memo.is_some()
            || !request.additional_payments.is_empty()
            || !request.coins.is_empty()
            || request.fee_sat.is_some()
        {
            return Err(SpectraBridgeError::invalid(
                "A rune is sent alone, to one recipient, from the coins that hold it",
            ));
        }
        let rune = request
            .contract_address
            .as_deref()
            .and_then(RuneId::parse)
            .ok_or_else(|| SpectraBridgeError::invalid("invalid rune ID"))?;
        if amount == 0 {
            return Err(SpectraBridgeError::invalid("amount must be positive"));
        }
        // Every script before any provider read.
        let (recipient, silent) =
            crate::send::account_utxo::payment_script(chain, &request.to_address)?;
        if silent.is_some() {
            return Err(SpectraBridgeError::invalid(
                "A rune is not sent to a silent payment address",
            ));
        }
        let own = crate::send::account_utxo::source_script(chain, sender)?;
        let postage = change_dust(chain)?;
        let payments = vec![
            (recipient, postage),
            (own.clone(), postage),
            (
                transfer_runestone(rune, amount, RECIPIENT_OUTPUT, RETURN_OUTPUT),
                0,
            ),
        ];
        let forced = self
            .rune_inputs(&request.wallet_id, chain, rune, amount)
            .await?;
        let policy = self
            .account_fee_policy(chain, request.fee_rate_svb.as_deref())
            .await?;
        let selection = select(
            forced,
            self.account_inputs(chain, &request.wallet_id).await?,
            &payments,
            &policy,
            &own,
            change_dust(chain)?,
            None,
        )?;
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
        Ok(PreparedPayload::AccountTransfer(prepared))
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
                    },
                ));
            }
        }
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
