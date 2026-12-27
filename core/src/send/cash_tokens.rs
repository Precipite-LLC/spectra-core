//! What a send of fungible CashTokens pays: the recipient's output holding
//! the amount, then one back to the wallet holding the rest of the category
//! its inputs held. Consensus lets a transaction pay out fewer tokens than
//! it spends, which destroys the difference, so the rest is always written.

use crate::derivation::utxo_address::takes_cash_tokens;
use crate::registry::Chain;
use crate::registry::cash_token::{CashToken, parse_category};
use crate::send::error::SendError;

/// `amount` of `category` in one output before `script`.
pub(crate) fn token_output(
    category: &str,
    amount: u128,
    script: &[u8],
) -> Result<Vec<u8>, SendError> {
    let category =
        parse_category(category).ok_or_else(|| SendError::invalid("invalid CashToken category"))?;
    u64::try_from(amount)
        .ok()
        .and_then(|amount| CashToken::fungible(category, amount))
        .map(|token| token.before(script))
        .ok_or_else(|| SendError::invalid("Amount exceeds protocol range"))
}

/// The script fields of the outputs that move `amount` of `category` to
/// `recipient` and what is left of `held` to `own`, the wallet's script.
/// Refused to an address whose owner does not say it takes CashTokens.
pub(crate) fn transfer_outputs(
    chain: Chain,
    category: &str,
    amount: u128,
    held: u64,
    recipient: &str,
    own: &[u8],
) -> Result<Vec<Vec<u8>>, SendError> {
    let paid = super::account_utxo::recipient_script(chain, recipient)?;
    require_token_address(chain, recipient)?;
    let rest = u128::from(held)
        .checked_sub(amount)
        .ok_or_else(SendError::insufficient_funds)?;
    let mut outputs = vec![token_output(category, amount, &paid)?];
    if rest > 0 {
        outputs.push(token_output(category, rest, own)?);
    }
    Ok(outputs)
}

/// Refused where `recipient` is not a token-aware address: a wallet that
/// knows no CashTokens destroys them with the first coin it spends.
pub(crate) fn require_token_address(chain: Chain, recipient: &str) -> Result<(), SendError> {
    if takes_cash_tokens(chain, recipient) {
        return Ok(());
    }
    Err(SendError::refused(
        "%@ is not an address for CashTokens: a wallet that does not know them would destroy them with its next payment. Ask the recipient for their token address, which starts with z or r.",
        [recipient],
    ))
}

#[cfg(test)]
#[path = "tests/cash_tokens.rs"]
mod tests;
