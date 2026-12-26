//! A marketplace listing: a dapp's PSBT that asks a Bitcoin wallet to sign
//! one of its coins with SINGLE|ANYONECANPAY, over the output at the coin's
//! index alone, for a buyer to complete.
//!
//! Such a signature sells the coin at that output's price to whoever holds
//! it, at any later time until the coin is spent. So the coin must carry
//! something to sell, as the Ordinals indexer lists it in a block it has
//! indexed, and the review names each inscription and rune the buyer gets
//! and what the wallet nets. The rules on the PSBT itself are
//! [`crate::send::bitcoin_dapp`]'s.

use super::btc::{INVALID_PARAMS, btc};
use super::*;
use crate::send::bitcoin_dapp::{self, WalletInput};
use bitcoin::TxOut;
use bitcoin::psbt::Psbt;

/// Coins a page asks the wallet to sell. Amounts are BTC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct DappListingReview {
    pub coins: Vec<DappListedCoin>,
    /// What selling every one of them nets.
    pub price: String,
    /// The PSBT's other inputs, which the wallet does not sign: a buyer's,
    /// or stand-ins for them.
    pub unsigned_inputs: u32,
    /// Whether the signed inputs are finalized.
    pub finalizes: bool,
}

/// A coin listed for sale, with everything it carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct DappListedCoin {
    /// `<txid>:<vout>`: spending it ends the listing.
    pub outpoint: String,
    /// The bitcoin it holds.
    pub value: String,
    pub inscriptions: Vec<DappListedInscription>,
    /// Inscriptions it carries that the Ordinals indexer counts without
    /// naming, as it does spent BRC-20 mints and transfers.
    pub unnamed_inscriptions: u64,
    pub runes: Vec<DappListedRune>,
    /// The wallet's own address the buyer pays, and what it pays there.
    pub pays_address: String,
    pub pays: String,
    /// What the wallet nets: `pays` less the coin's own `value`.
    pub price: String,
}

/// An inscription a listed coin carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct DappListedInscription {
    pub id: String,
    pub number: i64,
    /// Its content type, such as `image/png`; empty where it is not stated.
    pub content_type: String,
}

/// An amount of a rune a listed coin carries, in the rune's own places.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct DappListedRune {
    /// `<block>:<tx>`, where it was etched.
    pub id: String,
    pub name: String,
    pub symbol: String,
    pub amount: String,
}

impl WalletService {
    /// The review of a listing: `inputs` of `psbt`, whose outputs are among
    /// `prevouts`; `owner` names the wallet's address a script pays. Refused
    /// where the Ordinals indexer does not say what a coin carries, or says
    /// that it carries nothing.
    pub(super) async fn bitcoin_dapp_listing(
        &self,
        chain: Chain,
        psbt: &Psbt,
        prevouts: &[Option<TxOut>],
        inputs: &[WalletInput],
        finalizes: bool,
        owner: impl Fn(&[u8]) -> Option<String>,
    ) -> Result<DappListingReview, PageError> {
        let invalid = |info: String| PageError::Api(INVALID_PARAMS, info);
        let ordinals = self.ordinals_client(chain).await?;
        // Read before the coins, which are then at least as new.
        let indexed = ordinals.fetch_indexed_height().await?;
        let mut coins = Vec::with_capacity(inputs.len());
        let mut total = 0u128;
        for input in inputs {
            let index = input.index;
            let price = bitcoin_dapp::listing_price(psbt, prevouts, index, |script| {
                owner(script).is_some()
            })
            .map_err(|error| invalid(error.to_string()))?;
            let (Some(Some(coin)), Some(paid)) =
                (prevouts.get(index), psbt.unsigned_tx.output.get(index))
            else {
                return Err(invalid(format!("Input {index} is not read")));
            };
            let outpoint = psbt.unsigned_tx.input[index].previous_output;
            let held = ordinals
                .fetch_indexed_output(outpoint.txid.into(), outpoint.vout, indexed)
                .await?
                .ok_or_else(|| {
                    invalid(format!(
                        "Input {index} spends a coin the Ordinals indexer has not indexed, so what it would sell is unknown"
                    ))
                })?;
            if held.output.spent {
                return Err(invalid(format!(
                    "Input {index} spends a coin another transaction already spends"
                )));
            }
            if held.output.value != coin.value.to_sat()
                || held.output.script_pubkey != coin.script_pubkey.as_bytes()
            {
                return Err(invalid(format!(
                    "The Ordinals indexer gives the coin input {index} spends another amount or script than the network does"
                )));
            }
            let named = held.output.inscriptions.len() as u64;
            let unnamed = held
                .inscriptions_count
                .and_then(|count| count.checked_sub(named))
                .ok_or_else(|| {
                    invalid(format!(
                        "The Ordinals indexer does not say how many inscriptions the coin input {index} spends carries"
                    ))
                })?;
            if named == 0 && unnamed == 0 && held.runes.is_empty() {
                return Err(invalid(format!(
                    "Input {index} spends a coin with no inscription and no rune on it: listing it would only let others take plain bitcoin at a fixed price"
                )));
            }
            total += u128::from(price);
            coins.push(DappListedCoin {
                outpoint: outpoint.to_string(),
                value: btc(u128::from(coin.value.to_sat())),
                inscriptions: held
                    .output
                    .inscriptions
                    .into_iter()
                    .map(|inscription| DappListedInscription {
                        id: inscription.id,
                        number: inscription.number,
                        content_type: inscription.content_type,
                    })
                    .collect(),
                unnamed_inscriptions: unnamed,
                runes: held
                    .runes
                    .into_iter()
                    .map(|rune| DappListedRune {
                        amount: crate::amount::decimal::from_units(
                            rune.amount,
                            u32::from(rune.divisibility),
                        ),
                        id: rune.id,
                        name: rune.name,
                        symbol: rune.symbol,
                    })
                    .collect(),
                pays_address: owner(paid.script_pubkey.as_bytes()).unwrap_or_default(),
                pays: btc(u128::from(paid.value.to_sat())),
                price: btc(u128::from(price)),
            });
        }
        Ok(DappListingReview {
            coins,
            price: btc(total),
            unsigned_inputs: (prevouts.len() - inputs.len()) as u32,
            finalizes,
        })
    }
}
