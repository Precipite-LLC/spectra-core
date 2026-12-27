//! A send of fungible CashTokens (CHIP-2022-02) from a Bitcoin Cash wallet.
//! It spends the wallet's outputs that hold the token's category, enough to
//! cover the amount, and pays the amount to the recipient's output and the
//! rest of what those outputs hold to one back to the wallet: consensus
//! would let the rest be left out, which destroys it. Each of the two
//! carries the network's least output; the fee comes from the coin the token
//! outputs hold and the wallet's plain coins. An output that holds an NFT is
//! never spent, and a recipient's address has to say that its wallet knows
//! CashTokens.

use super::protocols::require_reviewed_fee;
use super::utxo::{change_dust, select, short_of_held};
use super::*;
use crate::registry::cash_token::{CashToken, parse_category};
use crate::send::account_utxo::PreparedAccountTransfer;
use crate::send::cash_tokens::{require_token_address, transfer_outputs};
use crate::send::preview_types::{SendFeeTerms, SendPreview};
use crate::send::stages::{PreparedPayload, UtxoPreparedInput};

/// Those of `coins` that hold `category`, the most first, until they cover
/// `amount`, and what they hold of it; `None` where all of them do not.
pub(in crate::service) fn covering(
    coins: Vec<UtxoPreparedInput>,
    category: &[u8; 32],
    amount: u128,
) -> Option<(Vec<UtxoPreparedInput>, u64)> {
    let mut holding: Vec<(u64, UtxoPreparedInput)> = coins
        .into_iter()
        .filter_map(|coin| {
            let (token, _) = CashToken::read(&coin.utxo.script_pubkey).ok()?;
            let token = token.filter(|token| token.nft.is_none() && token.category == *category)?;
            Some((token.amount, coin))
        })
        .collect();
    holding.sort_by(|(a, one), (b, other)| {
        let outpoint = |coin: &UtxoPreparedInput| (coin.utxo.txid, coin.utxo.vout);
        b.cmp(a).then_with(|| outpoint(one).cmp(&outpoint(other)))
    });
    let mut held = 0u64;
    let mut taken = Vec::new();
    for (tokens, coin) in holding {
        if u128::from(held) >= amount {
            break;
        }
        held = held.checked_add(tokens)?;
        taken.push(coin);
    }
    (u128::from(held) >= amount).then_some((taken, held))
}

/// A CashToken's send before it is signed: what it spends and pays, and what
/// the recipient's output holds of the coin.
struct CashTokenPlan {
    transfer: PreparedAccountTransfer,
    postage: u64,
}

impl WalletService {
    /// Plan the send of `amount` (in the token's smallest unit) of
    /// `category` to `recipient`: the wallet's outputs holding the category,
    /// the largest holdings first, until they cover it; the recipient's
    /// output, then one back to `sender` for the rest of the tokens; any
    /// change of coin. The quote and the build both plan here, so from the
    /// same coins they come to the same fee.
    async fn plan_cash_token_transfer(
        &self,
        chain: Chain,
        wallet_id: &str,
        category: &str,
        recipient: &str,
        sender: &str,
        amount: u128,
    ) -> Result<CashTokenPlan, SpectraBridgeError> {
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
        let id = parse_category(category)
            .ok_or_else(|| SpectraBridgeError::invalid("invalid CashToken category"))?;
        if amount == 0 {
            return Err(SpectraBridgeError::invalid("amount must be positive"));
        }
        // Every script before any provider read.
        crate::send::account_utxo::recipient_script(chain, recipient)?;
        require_token_address(chain, recipient)?;
        let own = crate::send::account_utxo::source_script(chain, sender)?;
        let own_dust = change_dust(chain, &own)?;
        let policy = self.account_fee_policy(chain, None).await?;
        let (plain, mut left_out) = self.free_and_held_inputs(chain, wallet_id).await?;
        let short = |left_out: &_| {
            short_of_held(
                crate::send::error::SendError::insufficient_funds().into(),
                left_out,
            )
        };
        let Some((forced, held)) = covering(std::mem::take(&mut left_out.tokens), &id, amount)
        else {
            return Err(short(&left_out));
        };
        let payments = transfer_outputs(chain, category, amount, held, recipient, &own)?
            .into_iter()
            .map(|field| {
                let least = change_dust(chain, &field)?;
                Ok((field, least))
            })
            .collect::<Result<Vec<_>, SpectraBridgeError>>()?;
        let postage = payments[0].1;
        let selection = select(forced, plain, &payments, &policy, &own, own_dust, None)
            .map_err(|error| short_of_held(error, &left_out))?;
        let mut outputs = payments;
        if selection.change > 0 {
            outputs.push((own, selection.change));
        }
        let transfer = PreparedAccountTransfer {
            inputs: selection.inputs,
            outputs,
            fee: selection.fee,
            protocol: self.account_protocol(chain).await?,
            silent_payments: Vec::new(),
        };
        transfer.validate()?;
        Ok(CashTokenPlan { transfer, postage })
    }

    /// Build the send of `amount` (in the token's smallest unit) of the
    /// request's category to its recipient. Beside the token it costs the
    /// network fee and the recipient's output; the quote states the two
    /// together, and the review the fee, with the output among the
    /// transfer's terms.
    pub(super) async fn prepare_cash_token_transfer(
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
                "A CashToken is sent alone, to one recipient, from the coins that hold it",
            ));
        }
        let category = request
            .contract_address
            .clone()
            .ok_or_else(|| SpectraBridgeError::invalid("invalid CashToken category"))?;
        let CashTokenPlan { transfer, postage } = self
            .plan_cash_token_transfer(
                chain,
                &request.wallet_id,
                &category,
                &request.to_address,
                sender,
                amount,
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

    /// A CashToken send's quote: the fee of the transaction the build makes
    /// from the wallet's coins as they stand, and the least output that
    /// carries the token, which leaves the wallet with it. With no recipient
    /// entered it is priced to `address`, the wallet's own. The token's
    /// balance is the caller's to fill in.
    pub(in crate::service) async fn preview_cash_token_send(
        &self,
        chain: Chain,
        wallet_id: &str,
        address: &str,
        category: &str,
        amount: u128,
        destination: &str,
    ) -> Result<SendPreview, SpectraBridgeError> {
        let recipient = if destination.trim().is_empty() {
            crate::derivation::utxo_address::cash_token_address(chain, address)?
        } else {
            destination.to_string()
        };
        let CashTokenPlan { transfer, postage } = self
            .plan_cash_token_transfer(chain, wallet_id, category, &recipient, address, amount)
            .await?;
        let carrying = transfer
            .outputs
            .iter()
            .filter(|(field, _)| matches!(CashToken::read(field), Ok((Some(_), _))))
            .count();
        Ok(SendPreview {
            estimated_network_fee: crate::amount::decimal::from_units(
                u128::from(transfer.fee) + u128::from(postage),
                u32::from(chain.native_decimals()),
            ),
            fee_basis: Some(crate::error::LocalizableMessage::sentence(
                "Network fee and the least output that carries the token",
            )),
            terms: SendFeeTerms::Utxo {
                fee_rate_sat_vb: 0,
                selected_input_count: i64::try_from(transfer.inputs.len()).unwrap_or(i64::MAX),
                uses_change_output: transfer.outputs.len() > carrying,
                unlisted_balance: None,
            },
            ..Default::default()
        })
    }
}

#[cfg(test)]
#[path = "../tests/send_stage_cash_tokens.rs"]
mod tests;
