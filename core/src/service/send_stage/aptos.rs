//! Aptos: building, revalidating, signing and expiring its staged
//! transactions, and a transfer's send preview.
use super::protocols::{StagedAmount, protocol_u64, require_reviewed_fee};
use super::*;
use crate::send::aptos::{MAX_GAS, gas_unit_price, measured_gas, require_simulated};
use crate::send::payload::SignedPayload;
use crate::send::preview_types::SendPreview;

/// APT as `coin::transfer` names it.
const APT: &str = "0x1::aptos_coin::AptosCoin";

/// How many seconds past a transaction's expiration this device's clock
/// must be before a node's word that it never landed is asked for: a node
/// that dates its ledger past the expiration sooner is ahead of the clock
/// the expiration was set by.
const UNLANDED_MARGIN_SECS: u64 = 60;

impl WalletService {
    /// Recheck a prepared Aptos transaction against the chain: its network,
    /// sequence number and expiration, the balances that pay it, and a
    /// node's simulation of it as it is signed.
    pub(super) async fn validate_aptos_state(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<(), SpectraBridgeError> {
        let now = crate::store::now_unix() as u64;
        let PreparedPayload::Aptos(prepared) = &stored.prepared else {
            return Ok(());
        };
        let client = AptosClient::new(
            self.endpoints_for(
                chain,
                &[
                    EndpointCapability::Verification,
                    EndpointCapability::Balance,
                ],
            )
            .await?,
        );
        if prepared.chain_id() != Some(chain.aptos_chain_id()?) {
            return Err(SpectraBridgeError::failure(
                "Aptos endpoint or prepared transaction is on the wrong network",
            ));
        }
        let (sequence, expiry) = (prepared.sequence, prepared.expiration);
        if sequence != client.fetch_account_info(&stored.view.sender).await?.0 || expiry <= now {
            return Err(SpectraBridgeError::failure(
                "Aptos sequence or expiration is stale; build and review again",
            ));
        }
        let decimals = stored
            .request
            .token_decimals
            .unwrap_or(u32::from(chain.native_decimals()));
        let amount = crate::amount::input::parse_raw_amount(&stored.request.amount_str, decimals)?;
        let native_amount = if let Some(contract) = &stored.request.contract_address {
            if u32::from(
                self.token_decimals(chain, contract, MetadataRead::Fresh)
                    .await?,
            ) != decimals
            {
                return Err(SpectraBridgeError::failure(
                    "Aptos token precision changed; review again",
                ));
            }
            if u128::from(
                client
                    .fetch_token_balance(&stored.view.sender, contract)
                    .await?,
            ) < amount
            {
                return Err(SpectraBridgeError::failure(
                    "Insufficient Aptos token balance",
                ));
            }
            0
        } else {
            amount
        };
        let budget = u128::from(prepared.max_gas)
            .checked_mul(u128::from(prepared.gas_price))
            .and_then(|fee| fee.checked_add(native_amount))
            .ok_or_else(|| SpectraBridgeError::invalid("Aptos gas budget overflow"))?;
        if u128::from(client.fetch_balance(&stored.view.sender).await?.octas) < budget {
            return Err(SpectraBridgeError::failure(
                "Insufficient APT for the reviewed gas budget",
            ));
        }
        require_simulated(&client, &prepared.unsigned_simulation()?, prepared.max_gas).await
    }

    /// Build a transfer for review: its gas measured by simulating it, half
    /// as much again signed for at the node's gas unit price, the amount
    /// and that budget held to what the sender has, and the transfer as it
    /// is signed simulated again.
    pub(super) async fn prepare_aptos(
        &self,
        chain: Chain,
        request: &mut crate::send::SendExecutionRequest,
        sender: &str,
        staged: StagedAmount,
    ) -> Result<PreparedPayload, SpectraBridgeError> {
        if chain.mainnet_counterpart() != Chain::Aptos {
            return Err(SpectraBridgeError::failure("Not a Aptos network"));
        }
        let StagedAmount { eps, amount, .. } = staged;
        let amount = protocol_u64(amount)?;
        let price = gas_unit_price(&AptosClient::new(
            self.endpoints_for(chain, &[EndpointCapability::Fee])
                .await?,
        ))
        .await?;
        let client = AptosClient::new(eps);
        let sequence = client.fetch_account_info(sender).await?.0;
        let expiration =
            crate::store::now_unix() as u64 + chain.aptos_transaction_lifetime_secs()?;
        let network = chain.aptos_chain_id()?;
        let token = request.contract_address.as_deref();
        if let Some(contract) = token
            && client.fetch_token_balance(sender, contract).await? < amount
        {
            return Err(SpectraBridgeError::failure(
                "Insufficient Aptos token balance",
            ));
        }
        let transfer = |max_gas| {
            crate::send::aptos::prepare_token_transfer(
                sender,
                &request.to_address,
                amount,
                sequence,
                price,
                max_gas,
                expiration,
                network,
                token.unwrap_or(APT),
            )
        };
        let gas = measured_gas(&client, &transfer(MAX_GAS)?.sponsored_simulation()?).await?;
        let budget = u128::from(gas) * u128::from(price);
        require_reviewed_fee(chain, request, budget)?;
        let balance = AptosClient::new(
            self.endpoints_for(chain, &[EndpointCapability::Balance])
                .await?,
        )
        .fetch_balance(sender)
        .await?
        .octas;
        let required = token.map_or(u128::from(amount), |_| 0) + budget;
        if u128::from(balance) < required {
            let required =
                crate::amount::decimal::from_units(required, u32::from(chain.native_decimals()));
            let symbol = chain.coin_symbol();
            return Err(SpectraBridgeError::failed(
                "Insufficient %@ for the amount plus the network fee (requires %@ %@).",
                [symbol, required.as_str(), symbol],
            ));
        }
        let prepared = transfer(gas)?;
        require_simulated(&client, &prepared.unsigned_simulation()?, prepared.max_gas).await?;
        request.fee_amount = Some(crate::amount::decimal::from_units(
            budget,
            u32::from(chain.native_decimals()),
        ));
        Ok(PreparedPayload::Aptos(prepared))
    }

    /// An Aptos send's quote: the gas budget the transfer is signed for, at
    /// the node's gas unit price, and the APT balance less it as the maximum.
    /// `token` is a coin or fungible asset and the amount of it sent, priced
    /// as the build prices that transfer to `recipient`, up to what the
    /// account holds: each token runs its own code. APT is priced at its
    /// costliest transfer, which moves the whole balance. With no recipient
    /// named, and for APT always, the recipient is an address holding none of
    /// the asset, whose store the transfer opens. An account with none of
    /// the asset is quoted the most any transfer is signed for.
    pub(in crate::service) async fn preview_aptos_send(
        &self,
        chain: Chain,
        address: &str,
        recipient: Option<&str>,
        token: Option<(&str, u128)>,
    ) -> Result<SendPreview, SpectraBridgeError> {
        let price = gas_unit_price(&AptosClient::new(
            self.endpoints_for(chain, &[EndpointCapability::Fee])
                .await?,
        ))
        .await?;
        let balance = AptosClient::new(
            self.endpoints_for(chain, &[EndpointCapability::Balance])
                .await?,
        )
        .fetch_balance(address)
        .await?
        .octas;
        let client = AptosClient::new(
            self.endpoints_for(chain, &[EndpointCapability::Verification])
                .await?,
        );
        let amount = match token {
            Some((contract, amount)) => {
                let held = client.fetch_token_balance(address, contract).await?;
                u64::try_from(amount).map_or(held, |amount| amount.min(held))
            }
            None => balance,
        };
        let gas = if amount == 0 {
            MAX_GAS
        } else {
            let recipient = match recipient.filter(|_| token.is_some()) {
                Some(recipient) => recipient.to_string(),
                None => format!("0x{}", hex::encode(rand::random::<[u8; 32]>())),
            };
            let quoted = crate::send::aptos::prepare_token_transfer(
                address,
                &recipient,
                amount,
                client.fetch_account_info(address).await?.0,
                price,
                MAX_GAS,
                crate::store::now_unix() as u64 + chain.aptos_transaction_lifetime_secs()?,
                chain.aptos_chain_id()?,
                token.map_or(APT, |(contract, _)| contract),
            )?;
            measured_gas(&client, &quoted.sponsored_simulation()?).await?
        };
        let fee = u128::from(gas) * u128::from(price);
        let units = |value: u128| {
            crate::amount::decimal::from_units(value, u32::from(chain.native_decimals()))
        };
        Ok(SendPreview {
            estimated_network_fee: units(fee),
            spendable_balance: units(u128::from(balance)),
            max_sendable: units(u128::from(balance).saturating_sub(fee)),
            fee_basis: Some(crate::error::LocalizableMessage::new(
                "%@ octas/unit",
                [price],
            )),
            ..Default::default()
        })
    }

    pub(super) async fn sign_staged_aptos(
        &self,
        stored: &StoredSend,
        signer: &crate::service::send_identity::ResolvedSendIdentity,
    ) -> Result<(SignedPayload, Option<String>), SpectraBridgeError> {
        let seed = || crate::send::keys::Ed25519Seed::from_hex(&signer.private_key_hex);
        Ok(match &stored.prepared {
            PreparedPayload::Aptos(p) => {
                let (signed, hash) = p.clone().sign(&seed()?)?;
                (SignedPayload::Hex(hex::encode(signed)), Some(hash))
            }
            _ => {
                return Err(SpectraBridgeError::failure("Not a Aptos transaction"));
            }
        })
    }

    /// Whether a signed transaction that a status read did not find landed:
    /// once its expiration is [`UNLANDED_MARGIN_SECS`] behind this device's
    /// clock, a verified node whose latest ledger is dated at or past the
    /// expiration, and which holds the sender's next sequence number there
    /// at the transaction's ([`AptosClient::fetch_account_sequence_at_ledger`]),
    /// proves it never landed. The framework's prologue runs a transaction
    /// only while the block's time in whole seconds is short of its
    /// expiration and only at its sender's next sequence number, which a
    /// committed transaction moves on, failed or not; block times never go
    /// back. The same node, asked next, holding it committed gives its
    /// outcome. Open until then, while the node holds another sequence
    /// number, and while it holds the transaction uncommitted. Every
    /// `PreparedPayload::Aptos` is one: a coin or fungible-asset transfer,
    /// and a delegation-pool staking call.
    pub(in crate::service) async fn aptos_unlanded(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<crate::service::pending_status::UnlandedSend, SpectraBridgeError> {
        use crate::service::pending_status::UnlandedSend;
        let PreparedPayload::Aptos(prepared) = &stored.prepared else {
            return Ok(UnlandedSend::Open);
        };
        let Some(hash) = stored
            .submission
            .as_ref()
            .and_then(|submission| submission.transaction_hash.as_deref())
        else {
            return Ok(UnlandedSend::Open);
        };
        // The signing message is the RawTransaction's prefix hash, then its
        // sender: the account whose sequence number the transaction takes.
        let Some(sender) = prepared.message.get(32..64) else {
            return Ok(UnlandedSend::Open);
        };
        let sender = format!("0x{}", hex::encode(sender));
        self.aptos_expired(chain, &sender, hash, prepared.sequence, prepared.expiration)
            .await
    }

    /// [`Self::aptos_unlanded`], of a transaction with no stored send, as a
    /// multisig session's is.
    pub(in crate::service) async fn aptos_expired(
        &self,
        chain: Chain,
        sender: &str,
        hash: &str,
        sequence: u64,
        expiration: u64,
    ) -> Result<crate::service::pending_status::UnlandedSend, SpectraBridgeError> {
        use crate::api::error::ApiError;
        use crate::api::transaction_status::TransactionStatus;
        use crate::service::pending_status::UnlandedSend;
        if crate::store::now_unix() < expiration.saturating_add(UNLANDED_MARGIN_SECS) as f64 {
            return Ok(UnlandedSend::Open);
        }
        let endpoints = self
            .endpoints_for(chain, &[EndpointCapability::Verification])
            .await?;
        Ok(UnlandedSend::prove(&endpoints, |endpoint| async move {
            let node = AptosClient::new(Arc::new(vec![endpoint]));
            let (held, ledger_micros) = node.fetch_account_sequence_at_ledger(sender).await?;
            if ledger_micros / 1_000_000 < expiration {
                return Err(ApiError::rejected(
                    "Aptos node's ledger has not reached the transaction's expiration",
                ));
            }
            match node.find_transaction(hash).await? {
                None if held == sequence => Ok(UnlandedSend::Expired),
                None => Err(ApiError::rejected(
                    "Aptos account's sequence number is not the transaction's",
                )),
                Some(TransactionStatus::Pending) => Err(ApiError::rejected(
                    "Aptos node holds the transaction uncommitted",
                )),
                Some(status) => Ok(UnlandedSend::Landed(status)),
            }
        })
        .await?)
    }

    /// Whether a signed Aptos transaction can no longer land.
    pub(super) async fn aptos_signature_expired(
        &self,
        stored: &StoredSend,
    ) -> Result<bool, SpectraBridgeError> {
        let now = crate::store::now_unix();
        Ok(match &stored.prepared {
            PreparedPayload::Aptos(p) => now >= p.expiration as f64,
            _ => false,
        })
    }
}

#[cfg(test)]
#[path = "../tests/send_stage_aptos.rs"]
mod tests;
