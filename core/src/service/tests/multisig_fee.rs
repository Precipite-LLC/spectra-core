//! The high-fee warning of a multisig session: a single-key review's rule,
//! over everything the session pays.

use super::*;
use crate::store::state::ResidentState;

fn pays(amount: &str, asset: Option<&str>) -> MultisigOutput {
    MultisigOutput {
        address: "someone".into(),
        amount: Some(amount.into()),
        asset: asset.map(str::to_string),
        symbol: Some(asset.map_or("SOL", |_| "TOKEN").into()),
        ..Default::default()
    }
}

/// What a warning compares `fee` lamports with, if it warns.
fn warned(state: &ResidentState, outputs: &[MultisigOutput], fee: &str) -> Option<String> {
    let wallet = WalletState::fixture("w", Chain::Solana);
    match fee_warning(state, &wallet, outputs, fee)? {
        ReviewWarning::HighFee { amount, symbol, .. } => Some(format!("{amount} {symbol}")),
        other => panic!("{other:?}"),
    }
}

/// The fee is weighed against all a session pays: not its first payment
/// alone, nor what comes back to it, nor what it only lets another take.
#[test]
fn a_fee_is_compared_with_the_total_a_session_pays() {
    let state = ResidentState::default();
    let three = [pays("1", None), pays("1", None), pays("1", None)];
    // A tenth of one payment, and just under a tenth of the three.
    for fee in ["100000000", "299999999"] {
        assert_eq!(warned(&state, &three, fee), None, "{fee}");
        assert!(warned(&state, &three[..1], fee).is_some(), "{fee}");
    }
    assert_eq!(
        warned(&state, &three, "300000000").as_deref(),
        Some("3 SOL")
    );
    let change = MultisigOutput {
        is_change: true,
        ..pays("100", None)
    };
    let allowance = MultisigOutput {
        is_allowance: true,
        ..pays("100", None)
    };
    let paid = [pays("1", None), change.clone(), allowance.clone()];
    assert_eq!(warned(&state, &paid, "100000000").as_deref(), Some("1 SOL"));
    assert_eq!(warned(&state, &[change, allowance], "100000000"), None);
}

/// A token's fee is in the network's coin, so the two are compared by their
/// worth: with no price for either, there is nothing to say. Nor is there
/// of a session paying two assets, or an amount whose decimals are unknown.
#[test]
fn a_token_payment_warns_only_where_both_are_priced() {
    let mut state = ResidentState::default();
    let token = state
        .token_preferences
        .iter()
        .map(|entry| entry.token.clone())
        .find(|token| token.chain_id == Chain::Solana && !token.is_native())
        .unwrap();
    let coin = Chain::Solana.native_holding_template().deployment_id();
    let paid = [pays("5", Some(&token.contract))];
    let fee = "1000000000";
    assert_eq!(warned(&state, &paid, fee), None);
    state.quotes.prices.insert(coin, 100.0);
    assert_eq!(warned(&state, &paid, fee), None);
    state
        .quotes
        .prices
        .insert(token.holding_template().deployment_id(), 1.0);
    assert_eq!(warned(&state, &paid, fee).as_deref(), Some("5 TOKEN"));
    assert_eq!(
        warned(&state, &[pays("2000", Some(&token.contract))], fee),
        None
    );
    let both = [paid[0].clone(), pays("1", None)];
    assert_eq!(warned(&state, &both, fee), None);
    let unknown = MultisigOutput {
        amount: None,
        ..paid[0].clone()
    };
    assert_eq!(warned(&state, &[unknown], fee), None);
}
