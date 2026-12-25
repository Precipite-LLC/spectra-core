//! Filecoin: building, revalidating, signing and expiring a transfer of FIL,
//! and its send preview.
use std::sync::Arc;

use super::nonce_replacement::NONCE_USED;
use super::protocols::{StagedAmount, fee_within_review};
use super::*;
use crate::api::error::ApiError;
use crate::api::lotus_json_rpc::{FilecoinGas, LotusClient};
use crate::derivation::filecoin::FilecoinProtocol;
use crate::send::filecoin::{
    FilecoinTransferTerms, MAX_FEE, METHOD_SEND, PreparedFilecoinMessage, estimate_message,
    prepare_cancel, prepare_transfer, replacement_premium, transfer_method,
};
use crate::send::payload::SignedPayload;
use crate::send::preview_types::SendPreview;

/// The nonce a transfer of `value` from `sender` to `recipient` with
/// `method` is sent at, the sender's next, and the gas a node estimates for
/// that very message. A node estimates by running it at no gas price, so
/// the sender needs only the value.
async fn price_transfer(
    client: &LotusClient,
    sender: &str,
    recipient: &str,
    value: u128,
    method: u64,
) -> Result<(u64, FilecoinGas), SpectraBridgeError> {
    let nonce = client.fetch_next_nonce(sender).await?;
    let gas = client
        .estimate_gas(
            &estimate_message(sender, recipient, value, method, nonce),
            MAX_FEE,
        )
        .await?;
    Ok((nonce, gas))
}

/// The most `gas` can cost: its limit at its fee cap, held to what any
/// message may pay.
fn maximum_fee(gas: &FilecoinGas) -> Result<u128, SpectraBridgeError> {
    u128::from(gas.limit)
        .checked_mul(gas.fee_cap)
        .filter(|fee| *fee <= MAX_FEE)
        .ok_or_else(|| {
            SpectraBridgeError::failure(
                "Filecoin gas estimate costs more than the 0.07 FIL a message may pay",
            )
        })
}

/// `gas` with its fee cap cut to what the fee `request` was reviewed at
/// pays for, and its premium to that cap, as Lotus holds a message to a
/// `MaxFee` (`CapGasFee`). A node's estimate differs from one call to the
/// next: it adds random noise to the premium, and its fee cap leaves room
/// for twenty tipsets of the base fee rising an eighth each, about ten
/// times the base fee now. A cut of up to a quarter leaves over seven
/// times it; a review that pays for less is refused.
fn within_review(
    chain: Chain,
    request: &crate::send::SendExecutionRequest,
    gas: FilecoinGas,
) -> Result<FilecoinGas, SpectraBridgeError> {
    let priced = maximum_fee(&gas)?;
    let fee = fee_within_review(chain, request, priced, priced - priced / 4)?;
    let fee_cap = fee / u128::from(gas.limit);
    Ok(FilecoinGas {
        limit: gas.limit,
        fee_cap,
        premium: gas.premium.min(fee_cap),
    })
}

/// Refuse to replace what `sender` signed at `nonce` once the chain has
/// executed a message at it, which nothing can replace, or while the node
/// lacks one before it: a pool takes no replacement past a gap.
async fn refuse_unreplaceable(
    client: &LotusClient,
    sender: &str,
    nonce: u64,
) -> Result<(), SpectraBridgeError> {
    if client
        .fetch_actor(sender)
        .await?
        .is_some_and(|actor| actor.nonce > nonce)
    {
        return Err(SpectraBridgeError::failure(NONCE_USED));
    }
    if client.fetch_next_nonce(sender).await? < nonce {
        return Err(SpectraBridgeError::failure(
            "A transaction this account sent before it has not landed; replace that one first",
        ));
    }
    Ok(())
}

fn insufficient(chain: Chain, required: u128) -> SpectraBridgeError {
    let symbol = chain.coin_symbol();
    let required = crate::amount::decimal::from_units(required, u32::from(chain.native_decimals()));
    SpectraBridgeError::failed(
        "Insufficient %@ for the amount plus the network fee (requires %@ %@).",
        [symbol, required.as_str(), symbol],
    )
}

impl WalletService {
    /// The method a transfer to `recipient` calls, from what the chain holds
    /// there. An actor address names an actor that already exists, since
    /// nothing creates one at it; a send to one that does not is refused. An
    /// ID address is refused: it carries no checksum, so a mistyped one names
    /// another actor, and until its tipset is final a reorganization can give
    /// its number to another actor.
    async fn recipient_method(
        &self,
        chain: Chain,
        recipient: &str,
    ) -> Result<u64, SpectraBridgeError> {
        let protocol = crate::derivation::filecoin::decode_address(chain, recipient)?.protocol();
        let ethereum_actor = match protocol {
            FilecoinProtocol::Id => {
                return Err(SpectraBridgeError::refused(
                    "%@ is an ID address: it carries no checksum, and the actor it names can change. Send to that actor's own address.",
                    [recipient],
                ));
            }
            FilecoinProtocol::Actor => self
                .actor_is_ethereum_style(chain, recipient)
                .await?
                .ok_or_else(|| {
                    SpectraBridgeError::refused(
                        "No actor exists at %@ to receive FIL.",
                        [recipient],
                    )
                })?,
            _ => false,
        };
        Ok(transfer_method(protocol, ethereum_actor))
    }

    /// Whether the actor at `address` has an `f410f` address, so is an
    /// Ethereum-style account or contract; `None` where there is no actor.
    /// Its state is all that says so (`DelegatedAddress`), and a node that
    /// leaves it out turns a contract's call into a bare send, which credits
    /// the contract without running its code. So two servers have to say the
    /// same, or the only one the network has.
    async fn actor_is_ethereum_style(
        &self,
        chain: Chain,
        address: &str,
    ) -> Result<Option<bool>, SpectraBridgeError> {
        let configured = self
            .configured_chain_endpoints(chain, &[EndpointCapability::Verification])
            .await;
        let unsettled = || {
            SpectraBridgeError::refused(
                "Spectra asks two Filecoin servers what %@ is before it pays it, and fewer than \
                 two answered. Try again later.",
                [address],
            )
        };
        let nodes: Vec<String> = self
            .network_checks
            .admit_agreeing(chain, configured)
            .await
            .map_err(|error| match error {
                ApiError::Transport(_) => unsettled(),
                error => error.into(),
            })?
            .into_iter()
            .map(|node| node.url)
            .collect();
        let first = std::sync::OnceLock::new();
        let last = crate::api::http::race_agreed(
            &nodes,
            |answer| first.get_or_init(|| *answer) == answer,
            |node| async move {
                let actor = LotusClient::new(Arc::new(vec![node]))
                    .fetch_actor(address)
                    .await?;
                Ok::<_, SpectraBridgeError>(actor.map(|actor| {
                    actor.delegated_address.is_some_and(|address| {
                        crate::derivation::filecoin::decode_address(chain, &address)
                            .is_ok_and(|address| address.protocol() == FilecoinProtocol::Delegated)
                    })
                }))
            },
        )
        .await
        .map_err(|error| match first.get() {
            Some(_) => unsettled(),
            None => error,
        })?;
        if first.get() != Some(&last) {
            return Err(SpectraBridgeError::refused(
                "Filecoin servers do not agree on what %@ is. Try again later.",
                [address],
            ));
        }
        Ok(last)
    }

    async fn lotus_client(
        &self,
        chain: Chain,
        needs: &[EndpointCapability],
    ) -> Result<LotusClient, SpectraBridgeError> {
        Ok(LotusClient::new(self.endpoints_for(chain, needs).await?))
    }

    pub(super) async fn prepare_filecoin(
        &self,
        chain: Chain,
        request: &mut crate::send::SendExecutionRequest,
        sender: &str,
        staged: StagedAmount,
    ) -> Result<PreparedPayload, SpectraBridgeError> {
        if request.contract_address.is_some() {
            return Err(SpectraBridgeError::failure("Filecoin sends carry FIL only"));
        }
        let client = LotusClient::new(Arc::clone(&staged.eps));
        let method = self.recipient_method(chain, &request.to_address).await?;
        // A node estimates gas by running the message, which fails without
        // the value to send.
        let balance = client.fetch_balance(sender).await?;
        if balance < staged.amount {
            return Err(insufficient(chain, staged.amount));
        }
        let (nonce, gas) =
            price_transfer(&client, sender, &request.to_address, staged.amount, method).await?;
        let prepared = prepare_transfer(
            chain,
            FilecoinTransferTerms {
                sender,
                recipient: &request.to_address,
                value: staged.amount,
                method,
                nonce,
                gas: within_review(chain, request, gas)?,
            },
        )?;
        let (Some(fee), Some(required)) = (prepared.maximum_fee(), prepared.maximum_cost()) else {
            return Err(SpectraBridgeError::failure("Amount overflow"));
        };
        if balance < required {
            return Err(insufficient(chain, required));
        }
        request.fee_amount = Some(crate::amount::decimal::from_units(
            fee,
            u32::from(chain.native_decimals()),
        ));
        Ok(PreparedPayload::Filecoin(prepared))
    }

    /// `message`, pending, again at its nonce, or for a `cancel` nothing
    /// sent to its sender there: at the gas a node estimates now, and a
    /// premium that outbids every one of `held`, the wallet's signed sends,
    /// at that nonce.
    pub(super) async fn replace_filecoin(
        &self,
        chain: Chain,
        message: &PreparedFilecoinMessage,
        held: &[StoredSend],
        cancel: bool,
    ) -> Result<PreparedFilecoinMessage, SpectraBridgeError> {
        let client = self
            .lotus_client(
                chain,
                &[
                    EndpointCapability::Verification,
                    EndpointCapability::Balance,
                    EndpointCapability::Fee,
                ],
            )
            .await?;
        let (sender, nonce) = (message.sender.as_str(), message.nonce);
        refuse_unreplaceable(&client, sender, nonce).await?;
        let (recipient, value, method) = if cancel {
            (sender, 0, METHOD_SEND)
        } else {
            let method = self.recipient_method(chain, &message.recipient).await?;
            (message.recipient.as_str(), message.value, method)
        };
        let balance = client.fetch_balance(sender).await?;
        if balance < value {
            return Err(insufficient(chain, value));
        }
        let mut gas = client
            .estimate_gas(
                &estimate_message(sender, recipient, value, method, nonce),
                MAX_FEE,
            )
            .await?;
        for held in held {
            let PreparedPayload::Filecoin(held) = &held.prepared else {
                continue;
            };
            if held.sender == sender && held.nonce == nonce {
                let least = replacement_premium(held.gas_premium)
                    .ok_or_else(|| SpectraBridgeError::failure("Amount overflow"))?;
                gas.premium = gas.premium.max(least);
                gas.fee_cap = gas.fee_cap.max(held.gas_fee_cap).max(gas.premium);
            }
        }
        maximum_fee(&gas)?;
        let prepared = if cancel {
            prepare_cancel(chain, sender, nonce, gas)?
        } else {
            prepare_transfer(
                chain,
                FilecoinTransferTerms {
                    sender,
                    recipient,
                    value,
                    method,
                    nonce,
                    gas,
                },
            )?
        };
        let required = prepared
            .maximum_cost()
            .ok_or_else(|| SpectraBridgeError::failure("Amount overflow"))?;
        if balance < required {
            return Err(insufficient(chain, required));
        }
        Ok(prepared)
    }

    /// Recheck a prepared message against the chain: the same network, the
    /// method its recipient takes, its nonce still the next, or for a
    /// replacement still one it can take, and the FIL to pay the most it can
    /// cost.
    pub(super) async fn validate_filecoin_state(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<(), SpectraBridgeError> {
        let PreparedPayload::Filecoin(prepared) = &stored.prepared else {
            return Ok(());
        };
        let client = self
            .lotus_client(
                chain,
                &[
                    EndpointCapability::Verification,
                    EndpointCapability::Balance,
                ],
            )
            .await?;
        if self.recipient_method(chain, &prepared.recipient).await? != prepared.method {
            return Err(SpectraBridgeError::failure(
                "Filecoin recipient changed; build and review again",
            ));
        }
        if stored.replaces_transaction() {
            refuse_unreplaceable(&client, &prepared.sender, prepared.nonce).await?;
        } else if client.fetch_next_nonce(&prepared.sender).await? != prepared.nonce {
            return Err(SpectraBridgeError::failure(
                "Filecoin nonce changed; build and review again",
            ));
        }
        let required = prepared
            .maximum_cost()
            .ok_or_else(|| SpectraBridgeError::failure("Amount overflow"))?;
        if client.fetch_balance(&prepared.sender).await? < required {
            return Err(SpectraBridgeError::failed(
                "Insufficient %@ for the amount plus the network fee.",
                [chain.coin_symbol()],
            ));
        }
        Ok(())
    }

    pub(super) async fn sign_staged_filecoin(
        &self,
        chain: Chain,
        stored: &StoredSend,
        signer: &crate::service::send_identity::ResolvedSendIdentity,
    ) -> Result<(SignedPayload, Option<String>), SpectraBridgeError> {
        let PreparedPayload::Filecoin(prepared) = &stored.prepared else {
            return Err(SpectraBridgeError::failure("Not a Filecoin message"));
        };
        let key = secp256k1::SecretKey::from_slice(signer.private_key_array::<32>()?.as_slice())
            .map_err(|_| SpectraBridgeError::failure("Invalid secp256k1 key"))?;
        let (signed, cid) = prepared.sign(chain, &key)?;
        Ok((SignedPayload::Filecoin(signed), Some(cid)))
    }

    /// Whether a signed message can no longer land: the chain has executed
    /// a message from its sender with its nonce, this one or another. A
    /// message has no expiry of its own.
    pub(super) async fn filecoin_signature_expired(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<bool, SpectraBridgeError> {
        let PreparedPayload::Filecoin(prepared) = &stored.prepared else {
            return Ok(false);
        };
        self.agreed_expiry(chain, |node| async move {
            let actor = LotusClient::new(node).fetch_actor(&prepared.sender).await?;
            Ok(actor.is_some_and(|actor| actor.nonce > prepared.nonce))
        })
        .await
    }

    /// A Filecoin send's quote: the most `transfer`, the recipient and the
    /// amount in attoFIL, can cost in gas, as a node estimates the message
    /// the build makes, and what is left to send. A message's gas grows with
    /// its bytes, so what is left is priced by a transfer of the whole
    /// balance, no maximum being longer, or, where that cannot be priced,
    /// at the most any message may pay. A node estimates by
    /// running the message, which an address holding no FIL cannot send, and
    /// what a recipient costs depends on what it is (an account that does not
    /// exist yet, an EVM actor): with no FIL, no recipient named, or one the
    /// quote cannot price (one the build refuses, or a read about it that
    /// fails), the quote is the most any message may pay, and says which.
    pub(in crate::service) async fn preview_filecoin_send(
        &self,
        chain: Chain,
        address: &str,
        transfer: Option<(&str, u128)>,
    ) -> Result<SendPreview, SpectraBridgeError> {
        let client = self
            .lotus_client(
                chain,
                &[
                    EndpointCapability::Fee,
                    EndpointCapability::Balance,
                    EndpointCapability::Verification,
                ],
            )
            .await?;
        let balance = client.fetch_balance(address).await?;
        let (fee, maximum_transfer_fee, fee_basis) = match transfer {
            Some((recipient, amount)) if balance > 0 => {
                let priced = async {
                    let method = self.recipient_method(chain, recipient).await?;
                    let price = async |amount: u128| {
                        let (_, gas) =
                            price_transfer(&client, address, recipient, amount, method).await?;
                        maximum_fee(&gas)
                    };
                    let fee = price(amount.clamp(1, balance)).await?;
                    let most = if amount >= balance {
                        fee
                    } else {
                        price(balance).await.unwrap_or(MAX_FEE)
                    };
                    Ok::<_, SpectraBridgeError>((fee, most))
                };
                match priced.await {
                    Ok((fee, most)) => (
                        fee,
                        most,
                        crate::error::LocalizableMessage::sentence(
                            "Gas limit at the fee cap: the most a transfer can cost",
                        ),
                    ),
                    Err(_) => (
                        MAX_FEE,
                        MAX_FEE,
                        crate::error::LocalizableMessage::sentence(
                            "This recipient could not be priced: the most any message may pay",
                        ),
                    ),
                }
            }
            Some(_) => (
                MAX_FEE,
                MAX_FEE,
                crate::error::LocalizableMessage::sentence(
                    "No FIL to send: the most any message may pay",
                ),
            ),
            None => (
                MAX_FEE,
                MAX_FEE,
                crate::error::LocalizableMessage::sentence(
                    "No recipient yet: the most any message may pay",
                ),
            ),
        };
        let units = |amount: u128| {
            crate::amount::decimal::from_units(amount, u32::from(chain.native_decimals()))
        };
        Ok(SendPreview {
            estimated_network_fee: units(fee),
            spendable_balance: units(balance),
            max_sendable: units(balance.saturating_sub(maximum_transfer_fee)),
            fee_basis: Some(fee_basis),
            ..Default::default()
        })
    }
}

#[cfg(test)]
#[path = "../tests/send_stage_filecoin.rs"]
mod tests;
