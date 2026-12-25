//! Sui: building, revalidating, signing and expiring its staged
//! transactions.
use super::protocols::{StagedAmount, protocol_u64};
use super::*;
use crate::registry::SUI_TRANSFER_GAS_BUDGET;
use crate::send::payload::SignedPayload;
use crate::send::preview_types::{SendFeeTerms, SendPreview};

impl WalletService {
    /// Recheck a prepared Sui transaction against the chain.
    pub(super) async fn validate_sui_state(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<(), SpectraBridgeError> {
        let PreparedPayload::Sui(_) = &stored.prepared else {
            return Ok(());
        };
        let mut request = stored.request.clone();
        let refreshed = self
            .prepare_staged_protocol(chain, &mut request, &stored.view.sender)
            .await?;
        if serde_json::to_vec(&refreshed)? != serde_json::to_vec(&stored.prepared)? {
            return Err(SpectraBridgeError::failure(
                "Sui objects or gas changed; build and review again",
            ));
        }
        Ok(())
    }

    /// Verified servers that hold the coins and price and simulate a transfer.
    async fn sui_transfer_client(&self, chain: Chain) -> Result<SuiClient, SpectraBridgeError> {
        Ok(SuiClient::new(
            self.endpoints_for(
                chain,
                &[
                    EndpointCapability::Verification,
                    EndpointCapability::Balance,
                    EndpointCapability::Fee,
                ],
            )
            .await?,
        ))
    }

    /// Build a transfer that signs the request's gas budget, and write what a
    /// simulation says it is charged into the request as its fee. One the
    /// simulation refuses is not built.
    pub(super) async fn prepare_sui(
        &self,
        chain: Chain,
        request: &mut crate::send::SendExecutionRequest,
        sender: &str,
        staged: StagedAmount,
    ) -> Result<PreparedPayload, SpectraBridgeError> {
        if chain.mainnet_counterpart() != Chain::Sui {
            return Err(SpectraBridgeError::failure("Not a Sui network"));
        }
        let gas_budget = request
            .gas_budget
            .as_deref()
            .map(|v| crate::send::payload::fee_units(v, 9))
            .transpose()?
            .unwrap_or(SUI_TRANSFER_GAS_BUDGET);
        let client = self.sui_transfer_client(chain).await?;
        let prepared = crate::send::sui::prepare_any_transfer(
            &client,
            sender,
            &request.to_address,
            protocol_u64(staged.amount)?,
            gas_budget,
            request.contract_address.as_deref(),
        )
        .await?;
        let charge = prepared.simulated_charge(&client).await?;
        request.fee_amount = Some(crate::amount::decimal::from_units(
            u128::from(charge),
            u32::from(chain.native_decimals()),
        ));
        Ok(PreparedPayload::Sui(prepared))
    }

    /// What a transfer of `amount` of SUI, or of `coin_type`, is charged by a
    /// simulation, beside the gas budget it signs. More than the wallet can
    /// send is priced as the most it can, and no recipient as the wallet
    /// itself. The whole budget is held out of the SUI coins, so what is left
    /// of them is the most SUI a send can carry. With nothing to simulate the
    /// fee stated is the budget.
    pub(in crate::service) async fn preview_sui_send(
        &self,
        chain: Chain,
        address: &str,
        recipient: Option<&str>,
        coin_type: Option<&str>,
        amount: u128,
    ) -> Result<SendPreview, SpectraBridgeError> {
        let client = self.sui_transfer_client(chain).await?;
        let balance = client.fetch_balance(address).await?;
        let affordable = balance.coin_mist.checked_sub(SUI_TRANSFER_GAS_BUDGET);
        let maximum = affordable.unwrap_or(0);
        let sendable = match (coin_type, affordable) {
            (_, None) => 0,
            (None, Some(sui)) => u128::from(sui),
            (Some(coin_type), Some(_)) => client.balance(address, coin_type).await?.1,
        };
        let charge = match amount.min(sendable) {
            0 => SUI_TRANSFER_GAS_BUDGET,
            sent => {
                crate::send::sui::prepare_any_transfer(
                    &client,
                    address,
                    recipient.unwrap_or(address),
                    protocol_u64(sent)?,
                    SUI_TRANSFER_GAS_BUDGET,
                    coin_type,
                )
                .await?
                .simulated_charge(&client)
                .await?
            }
        };
        let units = |mist: u64| {
            crate::amount::decimal::from_units(u128::from(mist), u32::from(chain.native_decimals()))
        };
        Ok(SendPreview {
            estimated_network_fee: units(charge),
            spendable_balance: units(balance.mist),
            max_sendable: units(maximum),
            terms: SendFeeTerms::Budget {
                maximum_fee: units(SUI_TRANSFER_GAS_BUDGET),
            },
            ..Default::default()
        })
    }

    pub(super) async fn sign_staged_sui(
        &self,
        stored: &StoredSend,
        signer: &crate::service::send_identity::ResolvedSendIdentity,
    ) -> Result<(SignedPayload, Option<String>), SpectraBridgeError> {
        let seed = || crate::send::keys::Ed25519Seed::from_hex(&signer.private_key_hex);
        Ok(match &stored.prepared {
            PreparedPayload::SuiMerge(merge) => {
                let p = &merge.transaction;
                let (bytes, signature) = p.clone().sign(&seed()?)?;
                (
                    SignedPayload::Sui {
                        transaction: bytes,
                        signature,
                    },
                    Some(p.transaction_digest()),
                )
            }
            PreparedPayload::Sui(p) => {
                let (bytes, signature) = p.clone().sign(&seed()?)?;
                (
                    SignedPayload::Sui {
                        transaction: bytes,
                        signature,
                    },
                    Some(p.transaction_digest()),
                )
            }
            _ => {
                return Err(SpectraBridgeError::failure("Not a Sui transaction"));
            }
        })
    }
}
