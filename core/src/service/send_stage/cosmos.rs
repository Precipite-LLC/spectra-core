//! Cosmos SDK networks: building a transfer of the network's own coin,
//! revalidating, signing and expiring a staged transaction, and a transfer's
//! send preview.
use std::sync::Arc;

use super::protocols::{StagedAmount, fee_within_review};
use super::*;
use crate::api::cosmos_rest::{CosmosAccount, CosmosClient};
use crate::send::cosmos::{CosmosMessage, CosmosTerms, PreparedCosmosTransaction};
use crate::send::payload::SignedPayload;
use crate::send::payment_memo::PaymentMemo;
use crate::send::preview_types::SendPreview;

/// Headroom over the gas a simulation used: the same transaction can use a
/// little more once it carries its signature and the state it reads moves.
const GAS_HEADROOM_PERCENT: u64 = 40;

/// The gas a preview prices when the node cannot simulate for the address
/// (one that has never received anything has no account to simulate from),
/// and the placeholder limit a simulated transaction carries.
const UNSIMULATED_TRANSFER_GAS: u64 = crate::registry::COSMOS_TRANSFER_GAS_ESTIMATE;

/// How far above the network's floor the price a transaction pays may be:
/// a Cosmos SDK chain charges the whole fee, used or not, so a fee market
/// that asks more is refused instead of paid.
const MAX_MARKET_PRICE_MULTIPLE: u128 = 100;

/// The most gas a simulation may say a transfer of the network's coin uses:
/// five times what one is assumed to use.
const MAX_TRANSFER_GAS: u64 = 5 * UNSIMULATED_TRANSFER_GAS;

/// The gas limit a simulation's `gas_used` calls for.
pub(in crate::service) fn gas_limit(gas_used: u64) -> Option<u64> {
    gas_used
        .checked_mul(100 + GAS_HEADROOM_PERCENT)
        .map(|gas| gas.div_ceil(100))
}

/// What a unit of gas costs on a network now.
struct GasPrices {
    /// The least the network takes: its floor, or its fee market's current
    /// price where that is higher.
    least: crate::registry::GasPrice,
    /// The price a transaction pays: the floor, or the market's price and a
    /// fifth more (it may rise before the transaction lands) where that is
    /// higher.
    paid: crate::registry::GasPrice,
}

/// The fee of `gas` at `price`.
fn fee_for(price: crate::registry::GasPrice, gas: u64) -> Result<u128, SpectraBridgeError> {
    price
        .fee_for(gas)
        .ok_or_else(|| SpectraBridgeError::failure("Fee overflow"))
}

async fn gas_prices(client: &CosmosClient, chain: Chain) -> Result<GasPrices, SpectraBridgeError> {
    let floor = chain.cosmos_network()?.gas_price;
    let Some(market) = client.fetch_market_gas_price(chain).await? else {
        return Ok(GasPrices {
            least: floor,
            paid: floor,
        });
    };
    // Whether `price` is more than `multiple` times the floor. Both
    // fractions are small; comparing cross products is exact.
    let above = |price: crate::registry::GasPrice, multiple: u128| {
        price.numerator.saturating_mul(floor.denominator)
            > floor
                .numerator
                .saturating_mul(multiple)
                .saturating_mul(price.denominator)
    };
    let raised = crate::registry::GasPrice {
        numerator: market.numerator.saturating_mul(6),
        denominator: market.denominator.saturating_mul(5),
    };
    if above(raised, MAX_MARKET_PRICE_MULTIPLE) {
        return Err(SpectraBridgeError::failure(format!(
            "{}'s fee market asks more than {MAX_MARKET_PRICE_MULTIPLE} times its usual gas price, above what Spectra pays",
            chain.chain_display_name()
        )));
    }
    Ok(GasPrices {
        least: if above(market, 1) { market } else { floor },
        paid: if above(raised, 1) { raised } else { floor },
    })
}

/// The price a transaction pays per unit of gas on `chain`
/// ([`GasPrices::paid`]).
pub(in crate::service) async fn gas_price(
    client: &CosmosClient,
    chain: Chain,
) -> Result<crate::registry::GasPrice, SpectraBridgeError> {
    Ok(gas_prices(client, chain).await?.paid)
}

/// The account a send must come from, refused while the chain has none.
pub(in crate::service) async fn existing_account(
    client: &CosmosClient,
    chain: Chain,
    sender: &str,
) -> Result<CosmosAccount, SpectraBridgeError> {
    client.fetch_account(sender).await?.ok_or_else(|| {
        SpectraBridgeError::failed(
            "%@ has no account at this address yet: it has never received %@.",
            [chain.chain_display_name(), chain.coin_symbol()],
        )
    })
}

/// The gas limit a transfer needs, from a node's simulation of it.
async fn transfer_gas_limit(
    client: &CosmosClient,
    unpriced: &PreparedCosmosTransaction,
) -> Result<u64, SpectraBridgeError> {
    let used = client.simulate(&unpriced.simulation_bytes()).await?;
    if used > MAX_TRANSFER_GAS {
        return Err(SpectraBridgeError::failure(format!(
            "The node says a transfer uses {used} gas, above the {MAX_TRANSFER_GAS} Spectra pays for at most"
        )));
    }
    gas_limit(used).ok_or_else(|| SpectraBridgeError::failure("Gas overflow"))
}

/// `message` from `sender`'s `account`, `chain` being at `height`, as a
/// transaction ready to review: with no memo, the gas a node's simulation
/// calls for, at most `max_gas`, its fee at the network's price, and a
/// send's lifetime.
pub(in crate::service) async fn priced_transaction(
    client: &CosmosClient,
    chain: Chain,
    sender: &str,
    account: CosmosAccount,
    height: u64,
    message: CosmosMessage,
    max_gas: u64,
) -> Result<PreparedCosmosTransaction, SpectraBridgeError> {
    let timeout_height = height + chain.cosmos_timeout_blocks()?;
    let terms = |gas_limit: u64, fee: u128| CosmosTerms {
        sender,
        message: message.clone(),
        memo: "",
        account_number: account.account_number,
        sequence: account.sequence,
        gas_limit,
        fee,
        timeout_height,
    };
    let unpriced = crate::send::cosmos::prepare(chain, terms(max_gas, 0))?;
    let used = client.simulate(&unpriced.simulation_bytes()).await?;
    if used > max_gas {
        return Err(SpectraBridgeError::failure(format!(
            "The node says this transaction uses {used} gas, above the {max_gas} Spectra pays for at most"
        )));
    }
    let limit = gas_limit(used).ok_or_else(|| SpectraBridgeError::failure("Gas overflow"))?;
    let fee = fee_for(gas_prices(client, chain).await?.paid, limit)?;
    Ok(crate::send::cosmos::prepare(chain, terms(limit, fee))?)
}

impl WalletService {
    async fn cosmos_client(
        &self,
        chain: Chain,
        needs: &[EndpointCapability],
    ) -> Result<CosmosClient, SpectraBridgeError> {
        Ok(CosmosClient::new(self.endpoints_for(chain, needs).await?))
    }

    pub(super) async fn prepare_cosmos(
        &self,
        chain: Chain,
        request: &mut crate::send::SendExecutionRequest,
        sender: &str,
        staged: StagedAmount,
    ) -> Result<PreparedPayload, SpectraBridgeError> {
        if request.contract_address.is_some() {
            return Err(SpectraBridgeError::failure(
                "Cosmos sends carry the network's own coin only",
            ));
        }
        let client = CosmosClient::new(Arc::clone(&staged.eps));
        let account = existing_account(&client, chain, sender).await?;
        let height = client.fetch_latest_height().await?;
        let timeout_blocks = chain.cosmos_timeout_blocks()?;
        let memo = PaymentMemo::text(request.memo.as_ref(), chain)?;
        let terms = |gas_limit: u64, fee: u128| CosmosTerms {
            sender,
            message: CosmosMessage::Send {
                recipient: request.to_address.clone(),
                amount: staged.amount,
            },
            memo,
            account_number: account.account_number,
            sequence: account.sequence,
            gas_limit,
            fee,
            timeout_height: height + timeout_blocks,
        };
        let unpriced = crate::send::cosmos::prepare(chain, terms(UNSIMULATED_TRANSFER_GAS, 0))?;
        let fees = self
            .cosmos_client(chain, &[EndpointCapability::Fee])
            .await?;
        let gas_limit = transfer_gas_limit(&fees, &unpriced).await?;
        let prices = gas_prices(&fees, chain).await?;
        // The network charges the whole fee, used or not.
        let fee = fee_within_review(
            chain,
            request,
            fee_for(prices.paid, gas_limit)?,
            fee_for(prices.least, gas_limit)?,
        )?;
        let spendable = client.fetch_spendable(chain, sender).await?;
        let required = staged
            .amount
            .checked_add(fee)
            .ok_or_else(|| SpectraBridgeError::failure("Amount overflow"))?;
        if spendable < required {
            let decimals = u32::from(chain.native_decimals());
            let symbol = chain.coin_symbol();
            let required = crate::amount::decimal::from_units(required, decimals);
            return Err(SpectraBridgeError::failed(
                "Insufficient %@ for the amount plus the network fee (requires %@ %@).",
                [symbol, required.as_str(), symbol],
            ));
        }
        let prepared = crate::send::cosmos::prepare(chain, terms(gas_limit, fee))?;
        request.fee_amount = Some(crate::amount::decimal::from_units(
            fee,
            u32::from(chain.native_decimals()),
        ));
        Ok(PreparedPayload::Cosmos(prepared))
    }

    /// Recheck a prepared transaction against the chain: the same network and
    /// account, the sequence still next, the coin to pay for it, and a
    /// timeout height still ahead.
    pub(in crate::service) async fn validate_cosmos_state(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<(), SpectraBridgeError> {
        let PreparedPayload::Cosmos(prepared) = &stored.prepared else {
            return Ok(());
        };
        let client = self
            .cosmos_client(
                chain,
                &[
                    EndpointCapability::Verification,
                    EndpointCapability::Balance,
                ],
            )
            .await?;
        if prepared.chain_id != chain.cosmos_network()?.chain_id {
            return Err(SpectraBridgeError::failure(
                "Cosmos transaction was prepared for another network",
            ));
        }
        let account = existing_account(&client, chain, &prepared.sender).await?;
        if account.account_number != prepared.account_number
            || account.sequence != prepared.sequence
        {
            return Err(SpectraBridgeError::failure(
                "Cosmos account sequence changed; build and review again",
            ));
        }
        if client.fetch_latest_height().await? >= prepared.timeout_height {
            return Err(SpectraBridgeError::failure(
                "Cosmos transaction timed out; build and review again",
            ));
        }
        let required = prepared
            .message
            .spends()
            .checked_add(prepared.fee)
            .ok_or_else(|| SpectraBridgeError::failure("Amount overflow"))?;
        if client.fetch_spendable(chain, &prepared.sender).await? < required {
            return Err(SpectraBridgeError::failed(
                "Insufficient %@ for the amount plus the network fee.",
                [chain.coin_symbol()],
            ));
        }
        Ok(())
    }

    pub(super) async fn sign_staged_cosmos(
        &self,
        chain: Chain,
        stored: &StoredSend,
        signer: &crate::service::send_identity::ResolvedSendIdentity,
    ) -> Result<(SignedPayload, Option<String>), SpectraBridgeError> {
        let PreparedPayload::Cosmos(prepared) = &stored.prepared else {
            return Err(SpectraBridgeError::failure("Not a Cosmos transaction"));
        };
        let key = secp256k1::SecretKey::from_slice(signer.private_key_array::<32>()?.as_slice())
            .map_err(|_| SpectraBridgeError::failure("Invalid secp256k1 key"))?;
        let (raw, hash) = prepared.sign(chain, &key)?;
        use base64::Engine as _;
        Ok((
            SignedPayload::Base64(base64::engine::general_purpose::STANDARD.encode(raw)),
            Some(hash),
        ))
    }

    /// Whether a signed Cosmos transaction can no longer land: the chain is
    /// at or past its timeout height.
    pub(super) async fn cosmos_signature_expired(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<bool, SpectraBridgeError> {
        let PreparedPayload::Cosmos(prepared) = &stored.prepared else {
            return Ok(false);
        };
        self.agreed_expiry(chain, |node| async move {
            let client = CosmosClient::new(node);
            Ok(client.fetch_latest_height().await? >= prepared.timeout_height)
        })
        .await
    }

    /// Whether a signed transaction that a status read did not find landed: a
    /// verified node whose state is at or past the transaction's timeout
    /// height, and which holds the sender's sequence there at the
    /// transaction's ([`CosmosClient::fetch_account_at_height`]), proves it
    /// never landed. The SDK's ante handler refuses a transaction in any
    /// block above its timeout height, and one it admits moves its signer's
    /// sequence on, whatever its messages do; one it refuses inside a block
    /// changes nothing, failed alike. The same node, asked next, finding it
    /// gives its outcome. Open while the node's state is short of the
    /// timeout height, and while it holds another sequence.
    pub(in crate::service) async fn cosmos_unlanded(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<crate::service::pending_status::UnlandedSend, SpectraBridgeError> {
        use crate::api::error::ApiError;
        use crate::api::transaction_status::TransactionStatus;
        use crate::service::pending_status::UnlandedSend;
        let PreparedPayload::Cosmos(prepared) = &stored.prepared else {
            return Ok(UnlandedSend::Open);
        };
        let Some(hash) = stored
            .submission
            .as_ref()
            .and_then(|submission| submission.transaction_hash.as_deref())
        else {
            return Ok(UnlandedSend::Open);
        };
        let endpoints = self
            .endpoints_for(chain, &[EndpointCapability::Verification])
            .await?;
        Ok(UnlandedSend::prove(&endpoints, |endpoint| async move {
            let node = CosmosClient::new(Arc::new(vec![endpoint]));
            let (account, height) = node.fetch_account_at_height(&prepared.sender).await?;
            if height < prepared.timeout_height {
                return Err(ApiError::rejected(
                    "Cosmos node's state has not reached the timeout height",
                ));
            }
            match node.fetch_transaction_status(hash).await? {
                TransactionStatus::Pending if account.sequence == prepared.sequence => {
                    Ok(UnlandedSend::Expired)
                }
                TransactionStatus::Pending => Err(ApiError::rejected(
                    "Cosmos account's sequence is not the transaction's",
                )),
                status => Ok(UnlandedSend::Landed(status)),
            }
        })
        .await?)
    }

    /// A Cosmos send's quote: the fee a node's simulation prices for
    /// `transfer`, the recipient and the amount in the coin's smallest unit,
    /// with `memo` (the empty text for none), and what is left to send after
    /// it. The transfer simulated is the one the build makes, up to an
    /// amount that leaves one unit behind: one that empties the account
    /// deletes its balance, which costs less gas than writing it. The
    /// maximum is priced as its own transfer, since a longer amount takes
    /// more gas. A transaction's gas grows with its bytes, so with no memo
    /// known the transfer priced carries the longest the network takes and,
    /// with no transfer named, pays the maximum to an account that does not
    /// exist yet, which it creates, at a 32-byte address. An address the
    /// chain has no account for yet holds nothing to send.
    pub(in crate::service) async fn preview_cosmos_send(
        &self,
        chain: Chain,
        address: &str,
        transfer: Option<(&str, u128)>,
        memo: Option<&str>,
    ) -> Result<SendPreview, SpectraBridgeError> {
        let client = self
            .cosmos_client(
                chain,
                &[
                    EndpointCapability::Fee,
                    EndpointCapability::Balance,
                    EndpointCapability::Verification,
                ],
            )
            .await?;
        let decimals = u32::from(chain.native_decimals());
        let units = |amount: u128| crate::amount::decimal::from_units(amount, decimals);
        let price = gas_prices(&client, chain).await?.paid;
        let (fee, spendable, maximum) = match client.fetch_account(address).await? {
            Some(account) => {
                let height = client.fetch_latest_height().await?;
                let spendable = client.fetch_spendable(chain, address).await?;
                let recipient = match transfer {
                    Some((to, _)) => to.to_string(),
                    None => crate::derivation::cosmos::encode_address(
                        chain,
                        &rand::random::<[u8; 32]>(),
                    )?,
                };
                let longest;
                let memo = match memo {
                    Some(memo) => memo,
                    None => {
                        longest = "x".repeat(chain.memo_text_limit().unwrap_or(0));
                        &longest
                    }
                };
                let timeout_height = height + chain.cosmos_timeout_blocks()?;
                let priced = async |amount: u128| {
                    let unpriced = crate::send::cosmos::prepare(
                        chain,
                        CosmosTerms {
                            sender: address,
                            message: CosmosMessage::Send {
                                recipient: recipient.clone(),
                                amount,
                            },
                            memo,
                            account_number: account.account_number,
                            sequence: account.sequence,
                            gas_limit: UNSIMULATED_TRANSFER_GAS,
                            fee: 0,
                            // The send's own window: a block's margin expires
                            // in a simulation on a fast network.
                            timeout_height,
                        },
                    )?;
                    fee_for(price, transfer_gas_limit(&client, &unpriced).await?)
                };
                let most = spendable.saturating_sub(1).max(1);
                let amount = transfer.map_or(most, |(_, amount)| amount.clamp(1, most));
                let fee = priced(amount).await?;
                let left = spendable.saturating_sub(fee);
                let maximum_fee = if left == 0 || left == amount {
                    fee
                } else {
                    priced(left).await?
                };
                (
                    if transfer.is_some() { fee } else { maximum_fee },
                    spendable,
                    spendable.saturating_sub(maximum_fee),
                )
            }
            None => (fee_for(price, UNSIMULATED_TRANSFER_GAS)?, 0, 0),
        };
        Ok(SendPreview {
            estimated_network_fee: units(fee),
            spendable_balance: units(spendable),
            max_sendable: units(maximum),
            fee_basis: Some(match memo {
                Some(_) => crate::error::LocalizableMessage::sentence(
                    "Simulated gas at the network's gas price; vesting coins excluded",
                ),
                None => crate::error::LocalizableMessage::sentence(
                    "Simulated gas with the longest memo at the network's gas price; vesting coins excluded",
                ),
            }),
            ..Default::default()
        })
    }
}

#[cfg(test)]
#[path = "../tests/send_stage_cosmos.rs"]
mod tests;
