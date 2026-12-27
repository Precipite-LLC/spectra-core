//! Staking through the Cosmos SDK's own module. A delegation, an
//! undelegation and a payout of rewards are each one message of an ordinary
//! transaction, built, signed and followed as a send is. An undelegated
//! amount returns to the account by itself once the network's unbonding time
//! passes, so nothing is withdrawn. The module pays a validator's rewards
//! out with every delegation to it and undelegation from it.
use super::send_stage::cosmos::{existing_account, priced_transaction};
use super::*;
use crate::api::cosmos_rest::{CosmosClient, CosmosStake, CosmosValidator};
use crate::send::cosmos::CosmosMessage;
use crate::send::stages::{PreparedPayload, StoredSend};
use crate::staking::{StakingAction, StakingPosition, StakingPositionStatus, StakingRequest};

/// The most gas a simulation may say a staking message uses: five times what
/// the dearest simulated on the networks in December 2026 did (420,729, an
/// Osmosis undelegation).
const MAX_STAKING_GAS: u64 = 2_100_000;

/// One validator's position, or `None` where the account has nothing there.
fn position(
    owner: &str,
    operator: &str,
    stake: &CosmosStake,
    earns: bool,
    max_entries: usize,
    pays_owner: bool,
) -> Option<StakingPosition> {
    let staked = stake.delegated.get(operator).copied().unwrap_or(0);
    let waiting = stake.unbonding.get(operator).cloned().unwrap_or_default();
    let unbonding: u128 = waiting.entries.iter().map(|(amount, _)| amount).sum();
    let rewards = stake.rewards.get(operator).copied().unwrap_or(0);
    if staked == 0 && unbonding == 0 && rewards == 0 {
        return None;
    }
    let mut available_actions = Vec::new();
    if staked > 0 && waiting.entries.len() < max_entries {
        available_actions.push(StakingAction::Unstake);
    }
    if rewards > 0 && pays_owner {
        available_actions.push(StakingAction::ClaimRewards);
    }
    Some(StakingPosition {
        id: operator.to_string(),
        owner: owner.to_string(),
        validator_identifier: operator.to_string(),
        vote_delegate_identifier: None,
        status: match (staked > 0, unbonding > 0) {
            (true, _) if earns => StakingPositionStatus::Active,
            (false, true) => StakingPositionStatus::Unbonding,
            _ => StakingPositionStatus::Inactive,
        },
        staked_amount_smallest_unit: staked.to_string(),
        unstakable_amount_smallest_unit: (staked > 0 && waiting.entries.len() >= max_entries)
            .then(|| "0".into()),
        unbonding_amount_smallest_unit: unbonding.to_string(),
        withdrawable_amount_smallest_unit: "0".into(),
        claimable_rewards_smallest_unit: Some(rewards.to_string()),
        pending_rewards_smallest_unit: None,
        rewards_unlock_time_unix: None,
        unlock_epoch: None,
        // The next to return, where several wait.
        unlock_time_unix: waiting.entries.iter().map(|(_, at)| *at).min(),
        available_actions,
    })
}

/// The message `request` makes of `owner`'s stake as the node has it, and
/// the base units it concerns: those delegated or undelegated, or the
/// rewards a payout brings now. Refused where the network would refuse it,
/// or would do another thing than was asked.
async fn plan(
    client: &CosmosClient,
    request: &StakingRequest,
    owner: &str,
) -> Result<(CosmosMessage, u128), SpectraBridgeError> {
    let refused = SpectraBridgeError::invalid;
    let chain = request.chain_id;
    let denom = chain.cosmos_network()?.denom;
    let target = match request.action {
        StakingAction::Stake if request.position_id.is_some() => {
            return Err(refused(
                "A new stake selects a validator, not an existing position",
            ));
        }
        StakingAction::Stake => request.validator_id.as_deref(),
        StakingAction::Unstake | StakingAction::ClaimRewards => request.position_id.as_deref(),
        _ => {
            return Err(refused(
                "Unstaked coins return to the account by themselves; there is nothing to withdraw",
            ));
        }
    };
    let target = target.ok_or_else(|| refused("Select an owned staking position or validator"))?;
    crate::derivation::cosmos::decode_validator_address(chain, target)?;
    let validator = target.to_string();
    let entered = request
        .amount
        .as_deref()
        .map(|amount| {
            crate::amount::input::parse_raw_amount(amount, u32::from(chain.native_decimals()))
        })
        .transpose()?;
    if entered == Some(0) {
        return Err(refused("Staking amount must be positive"));
    }
    let params = client.fetch_staking_params().await?;
    if params.bond_denom != denom {
        return Err(refused("The node stakes another coin than the network's"));
    }
    if request.action == StakingAction::Stake {
        let amount = entered.ok_or_else(|| refused("Staking amount is required"))?;
        if !client
            .fetch_validator(target)
            .await?
            .is_some_and(|validator| validator.earns)
        {
            return Err(refused("Select an active validator"));
        }
        return Ok((CosmosMessage::Delegate { validator, amount }, amount));
    }
    let stake = client.fetch_stake(owner, denom).await?;
    if request.action == StakingAction::Unstake {
        let staked = stake.delegated.get(target).copied().unwrap_or(0);
        if staked == 0 {
            return Err(refused("Select an owned staking position"));
        }
        if stake
            .unbonding
            .get(target)
            .is_some_and(|waiting| waiting.entries.len() >= params.max_entries)
        {
            return Err(refused(
                "This validator already holds as many unbondings of this account as the network allows; wait for one to return",
            ));
        }
        let amount = entered.unwrap_or(staked);
        if amount > staked {
            return Err(refused("Amount exceeds what is staked with this validator"));
        }
        return Ok((CosmosMessage::Undelegate { validator, amount }, amount));
    }
    if entered.is_some() {
        return Err(refused("A payout brings all the rewards; give no amount"));
    }
    let rewards = stake.rewards.get(target).copied().unwrap_or(0);
    if rewards == 0 {
        return Err(refused("This account has no staking rewards to claim."));
    }
    let paid_to = client.fetch_staking_reward_address(owner).await?;
    if paid_to != owner {
        return Err(SpectraBridgeError::refused(
            "This account's rewards go to %@, not to this wallet, so Spectra does not claim them.",
            [paid_to],
        ));
    }
    Ok((CosmosMessage::WithdrawReward { validator }, rewards))
}

impl WalletService {
    /// What `owner` has at each validator: staked, unbonding or earned.
    pub(super) async fn fetch_cosmos_staking_positions(
        &self,
        chain: Chain,
        owner: &str,
    ) -> Result<Vec<StakingPosition>, SpectraBridgeError> {
        let denom = chain.cosmos_network()?.denom;
        let endpoints = self.staking_endpoints(chain).await?;
        crate::api::http::race(&endpoints, |endpoint| async move {
            let client = CosmosClient::new(Arc::new(vec![endpoint]));
            let stake = client.fetch_stake(owner, denom).await?;
            let operators: std::collections::BTreeSet<&String> = stake
                .delegated
                .keys()
                .chain(stake.unbonding.keys())
                .chain(stake.rewards.keys())
                .collect();
            if operators.is_empty() {
                return Ok(Vec::new());
            }
            let params = client.fetch_staking_params().await?;
            let validators = client.fetch_delegated_validators(owner).await?;
            let earns = |operator: &str| {
                validators.iter().any(|validator: &CosmosValidator| {
                    validator.operator == operator && validator.earns
                })
            };
            let pays_owner = client.fetch_staking_reward_address(owner).await? == owner;
            Ok(operators
                .into_iter()
                .filter_map(|operator| {
                    position(
                        owner,
                        operator,
                        &stake,
                        earns(operator),
                        params.max_entries,
                        pays_owner,
                    )
                })
                .collect())
        })
        .await
    }

    /// The transaction `request` makes of `owner`'s account, and the base
    /// units it concerns.
    pub(super) async fn prepare_cosmos_staking(
        &self,
        request: &StakingRequest,
        owner: &str,
    ) -> Result<(PreparedPayload, u128), SpectraBridgeError> {
        let chain = request.chain_id;
        let client = CosmosClient::new(Arc::new(self.staking_endpoints(chain).await?));
        let (message, units) = plan(&client, request, owner).await?;
        let account = existing_account(&client, chain, owner).await?;
        let fees = CosmosClient::new(
            self.endpoints_for(
                chain,
                &[EndpointCapability::Fee, EndpointCapability::Balance],
            )
            .await?,
        );
        let spendable = fees.fetch_spendable(chain, owner).await?;
        let spends = message.spends();
        // Before the simulation, whose refusal would not say the coin is
        // short.
        if spendable <= spends {
            return Err(SpectraBridgeError::failed(
                "Insufficient %@ for the amount plus the network fee.",
                [chain.coin_symbol()],
            ));
        }
        let height = client.fetch_latest_height().await?;
        let prepared = priced_transaction(
            &fees,
            chain,
            owner,
            account,
            height,
            message,
            MAX_STAKING_GAS,
        )
        .await?;
        let required = spends
            .checked_add(prepared.fee)
            .ok_or_else(|| SpectraBridgeError::failure("Amount overflow"))?;
        if spendable < required {
            let required =
                crate::amount::decimal::from_units(required, u32::from(chain.native_decimals()));
            return Err(SpectraBridgeError::failed(
                "Insufficient %@ for the amount plus the network fee (requires %@ %@).",
                [chain.coin_symbol(), required.as_str(), chain.coin_symbol()],
            ));
        }
        Ok((PreparedPayload::Cosmos(prepared), units))
    }

    /// The transaction is still the one `request` makes of the account: its
    /// message, no memo, the stake or the rewards it needs still there, and
    /// the account as [`WalletService::validate_cosmos_state`] checks it.
    pub(super) async fn validate_cosmos_staking_state(
        &self,
        stored: &StoredSend,
    ) -> Result<(), SpectraBridgeError> {
        let request = stored
            .view
            .staking
            .as_ref()
            .ok_or_else(|| SpectraBridgeError::invalid("Missing staking intent"))?;
        let chain = stored.view.chain_id;
        let PreparedPayload::Cosmos(prepared) = &stored.prepared else {
            return Err(SpectraBridgeError::invalid("Not a Cosmos transaction"));
        };
        if request.chain_id != chain
            || request.wallet_id != stored.view.wallet_id
            || prepared.sender != stored.view.sender
            || !prepared.memo.is_empty()
        {
            return Err(SpectraBridgeError::invalid(
                "Staking wallet or network differs from the reviewed artifact",
            ));
        }
        let client = CosmosClient::new(Arc::new(self.staking_endpoints(chain).await?));
        let (current, units) = plan(&client, request, &prepared.sender).await?;
        // Rewards grow with every block: a payout brings what was reviewed,
        // or more. An amount left out is the stake whole, as it was then.
        let reviewed = crate::amount::decimal::to_units(
            &stored.view.amount,
            u32::from(chain.native_decimals()),
        )
        .ok_or_else(|| SpectraBridgeError::invalid("Invalid staking position amount"))?;
        if prepared.message != current || units < reviewed {
            return Err(SpectraBridgeError::invalid(
                "The stake or its rewards changed; build and review again",
            ));
        }
        self.validate_cosmos_state(chain, stored).await
    }
}

#[cfg(test)]
#[path = "tests/staking_cosmos.rs"]
mod tests;
