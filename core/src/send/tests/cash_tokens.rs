//! What a CashToken's send pays, and to whom.

use super::*;
use crate::registry::cash_token::tests::chip;
use crate::registry::cash_token::{fungible_totals, locking_script};

const CATEGORY: &str = "b38a33f750f84c5c169a6f23cb873e6e79605021585d4f3408789689ed87f366";

/// The CHIP's own addresses: only a token-aware one is paid tokens, so not
/// the plain spelling of the same hash, nor its Base58.
#[test]
fn only_a_token_aware_address_is_paid_tokens() {
    let chain = Chain::BitcoinCash;
    let fixture = chip();
    let mut paid = 0;
    for row in fixture["addresses"].as_array().unwrap() {
        let address = row["address"].as_str().unwrap();
        // Core reads a 20-byte hash of the mainnet's prefix alone.
        if row["hash"].as_str().unwrap().len() != 40 || !address.starts_with("bitcoincash:") {
            continue;
        }
        let aware = row["type"].as_u64().unwrap() >= 2;
        let result = transfer_outputs(chain, CATEGORY, 3, 5, address, &[0x51]);
        assert_eq!(result.is_ok(), aware, "{address}");
        if let Err(error) = result {
            assert!(
                error.to_string().contains("not an address for CashTokens"),
                "{error}"
            );
            // Its Base58 spelling pays the same script.
            let output =
                crate::derivation::utxo_address::parse_utxo_address(chain, address).unwrap();
            let base58 =
                crate::derivation::utxo_address::script_address(chain, &output.script_pubkey())
                    .unwrap();
            assert!(require_token_address(chain, &base58).is_err(), "{base58}");
            // eCash shares the address codec and carries no such token.
            assert!(!takes_cash_tokens(Chain::Ecash, address), "{address}");
        } else {
            paid += 1;
        }
    }
    assert!(paid > 0);
}

/// The recipient's output holds the amount and the wallet's the rest of
/// what the inputs held; no rest, no second output. More than they held, or
/// than an output can hold, is refused.
#[test]
fn what_the_inputs_held_is_paid_out_whole() {
    let chain = Chain::BitcoinCash;
    let fixture = chip();
    let recipient = fixture["addresses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["type"] == 2 && row["address"].as_str().unwrap().starts_with("bitcoin"))
        .unwrap()["address"]
        .as_str()
        .unwrap();
    let own = crate::derivation::utxo_address::ParsedUtxoAddress::P2pkh([7; 20]).script_pubkey();
    let outputs = |amount, held| transfer_outputs(chain, CATEGORY, amount, held, recipient, &own);
    let total = |fields: &[Vec<u8>]| {
        fungible_totals(fields.iter().map(Vec::as_slice))
            .unwrap()
            .into_values()
            .collect::<Vec<_>>()
    };
    let split = outputs(250, 1_000).unwrap();
    assert_eq!(split.len(), 2);
    assert_eq!(total(&split), [1_000]);
    assert_eq!(total(&split[..1]), [250]);
    assert_eq!(locking_script(&split[1]), Some(own.as_slice()));
    let whole = outputs(1_000, 1_000).unwrap();
    assert_eq!((whole.len(), total(&whole)), (1, vec![1_000]));
    assert!(outputs(1_001, 1_000).is_err());
    assert!(outputs(0, 1_000).is_err());
    assert!(token_output(CATEGORY, i64::MAX as u128, &own).is_ok());
    assert!(token_output(CATEGORY, i64::MAX as u128 + 1, &own).is_err());
}
