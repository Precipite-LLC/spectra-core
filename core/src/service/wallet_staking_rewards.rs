//! What the Bitcoin stakes a Babylon Genesis account registered have earned,
//! and claiming it.
//!
//! Babylon Genesis pays a Bitcoin stake's rewards in BABY to the account
//! that registered it, once that account claims them: one message pays all
//! there is, with what the account earned for BABY staked beside its Bitcoin
//! stakes, to the address the account's rewards go to. That is the account
//! itself unless it named another with software of someone else's; Spectra
//! claims only to the account. The claim goes through the ordinary send
//! stages under [`WalletOperation::ClaimStakingRewards`].

use super::send_stage::cosmos::{existing_account, gas_limit, gas_price};
use super::*;
use crate::api::cosmos_rest::CosmosClient;
use crate::send::cosmos::{CosmosMessage, CosmosTerms};
use crate::send::stages::{
    NewArtifact, PreparedPayload, SendArtifact, SendArtifactReview, StoredSend, WalletOperation,
};

/// What a Babylon Genesis account's Bitcoin stakes have earned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct StakingRewards {
    pub account: String,
    /// What a claim would pay now, as an exact decimal of BABY.
    pub rewards: String,
    /// Another address the account's rewards go to, as the network holds
    /// it: Spectra claims none there. `None` where they go to the account.
    pub paid_elsewhere: Option<String>,
    /// Whether this wallet can claim them now.
    pub claimable: bool,
}

const NOT_BABYLON: &str = "Only a Babylon Genesis account earns the rewards of Bitcoin stakes.";

/// The most gas a simulation may say a claim uses. Claims simulated on
/// Babylon Genesis in December 2026 used 147,403 to 149,036.
const MAX_CLAIM_GAS: u64 = 1_000_000;

/// What a claim of `account`'s would pay it now, in base units: refused
/// where that is nothing, and where the network would pay another address.
async fn claimable_rewards(
    client: &CosmosClient,
    chain: Chain,
    account: &str,
) -> Result<u128, SpectraBridgeError> {
    let paid_to = client.fetch_reward_address(account).await?;
    if paid_to != account {
        return Err(SpectraBridgeError::refused(
            "This account's rewards go to %@, not to this wallet, so Spectra does not claim them.",
            [paid_to],
        ));
    }
    let rewards = client
        .fetch_btc_staker_rewards(account, chain.cosmos_network()?.denom)
        .await?;
    if rewards == 0 {
        return Err(SpectraBridgeError::invalid(
            "This account has no staking rewards to claim.",
        ));
    }
    Ok(rewards)
}

#[uniffi::export(async_runtime = "tokio")]
impl WalletService {
    /// What the Bitcoin stakes the wallet's Babylon Genesis account
    /// registered have earned and it has not claimed.
    pub async fn wallet_staking_rewards(
        &self,
        wallet_id: String,
    ) -> Result<StakingRewards, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let (wallet, chain, account) = this
                .action_wallet(&wallet_id, WalletAction::StakingRewards, NOT_BABYLON)
                .await?;
            let client = this.reward_client(chain).await?;
            let rewards = client
                .fetch_btc_staker_rewards(&account, chain.cosmos_network()?.denom)
                .await?;
            let paid_elsewhere = Some(client.fetch_reward_address(&account).await?)
                .filter(|paid_to| *paid_to != account);
            Ok(StakingRewards {
                claimable: rewards > 0 && paid_elsewhere.is_none() && !wallet.is_watch_only(),
                rewards: crate::amount::decimal::from_units(
                    rewards,
                    u32::from(chain.native_decimals()),
                ),
                paid_elsewhere,
                account,
            })
        })
        .await
    }

    /// Build the transaction that claims them, prepared and stored like any
    /// send, to be signed and broadcast through the same stages. Refused
    /// where there is nothing to claim, and where the network would pay
    /// another address than the account's.
    pub async fn build_staking_reward_claim(
        &self,
        wallet_id: String,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let (wallet, chain, account) = this
                .action_wallet(&wallet_id, WalletAction::StakingRewards, NOT_BABYLON)
                .await?;
            if wallet.is_watch_only() {
                return Err(SpectraBridgeError::invalid(
                    "a watch-only wallet cannot send",
                ));
            }
            let client = this.reward_client(chain).await?;
            let rewards = claimable_rewards(&client, chain, &account).await?;
            let held = existing_account(&client, chain, &account).await?;
            let timeout_height =
                client.fetch_latest_height().await? + chain.cosmos_timeout_blocks()?;
            let terms = |gas_limit: u64, fee: u128| CosmosTerms {
                sender: &account,
                message: CosmosMessage::WithdrawStakingRewards,
                memo: "",
                account_number: held.account_number,
                sequence: held.sequence,
                gas_limit,
                fee,
                timeout_height,
            };
            let unpriced = crate::send::cosmos::prepare(chain, terms(MAX_CLAIM_GAS, 0))?;
            let fees = CosmosClient::new(
                this.endpoints_for(
                    chain,
                    &[EndpointCapability::Fee, EndpointCapability::Balance],
                )
                .await?,
            );
            let used = fees.simulate(&unpriced.simulation_bytes()).await?;
            if used > MAX_CLAIM_GAS {
                return Err(SpectraBridgeError::failure(format!(
                    "The node says a claim uses {used} gas, above the {MAX_CLAIM_GAS} Spectra pays for at most"
                )));
            }
            let limit =
                gas_limit(used).ok_or_else(|| SpectraBridgeError::failure("Gas overflow"))?;
            let fee = gas_price(&fees, chain)
                .await?
                .fee_for(limit)
                .ok_or_else(|| SpectraBridgeError::failure("Fee overflow"))?;
            let decimals = u32::from(chain.native_decimals());
            let network_fee = crate::amount::decimal::from_units(fee, decimals);
            if fees.fetch_spendable(chain, &account).await? < fee {
                return Err(SpectraBridgeError::failed(
                    "This account needs %@ BABY for the network fee: the rewards arrive after it is paid.",
                    [network_fee.as_str()],
                ));
            }
            let prepared = crate::send::cosmos::prepare(chain, terms(limit, fee))?;
            let rewards = crate::amount::decimal::from_units(rewards, decimals);
            let mut request = super::multisig::coin_request(&wallet_id, chain, account.clone());
            request.amount_str = rewards.clone();
            request.fee_amount = Some(network_fee);
            this.save_prepared_send(NewArtifact {
                sender: account,
                asset: chain.coin_symbol().into(),
                symbol: chain.coin_symbol().into(),
                staking: None,
                operation: Some(WalletOperation::ClaimStakingRewards { rewards }),
                review: SendArtifactReview::default(),
                signing_payload_hex: String::new(),
                request,
                prepared: PreparedPayload::Cosmos(prepared),
            })
            .await
        })
        .await
    }
}

impl WalletService {
    async fn reward_client(&self, chain: Chain) -> Result<CosmosClient, SpectraBridgeError> {
        Ok(CosmosClient::new(
            self.endpoints_for(chain, &[EndpointCapability::Verification])
                .await?,
        ))
    }

    /// Before a claim is signed, and before it is first broadcast: it still
    /// pays the account, and no less than was reviewed.
    pub(super) async fn validate_reward_claim(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<(), SpectraBridgeError> {
        let Some(WalletOperation::ClaimStakingRewards { rewards }) = &stored.view.operation else {
            return Ok(());
        };
        let reviewed =
            crate::amount::decimal::to_units(rewards, u32::from(chain.native_decimals()))
                .ok_or_else(|| SpectraBridgeError::invalid("The wallet operation was altered"))?;
        let client = self.reward_client(chain).await?;
        if claimable_rewards(&client, chain, &stored.view.sender).await? < reviewed {
            return Err(SpectraBridgeError::invalid(
                "The rewards are less than reviewed; build and review the claim again.",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "tests/wallet_staking_rewards.rs"]
mod tests;
