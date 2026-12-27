//! The Cosmos SDK's `x/staking` and `x/distribution` reads: the network's
//! staking parameters, its validators, and what an account has delegated,
//! is unbonding and has earned.

use std::collections::BTreeMap;

use serde_json::Value;

use super::{CosmosClient, is_not_found};
use crate::api::error::{ApiError, OrDecode};

/// What the network's staking module is set to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CosmosStakingParams {
    /// The coin a delegation is made in.
    pub bond_denom: String,
    /// How many unbondings one account may have waiting at one validator.
    pub max_entries: usize,
}

/// A validator, by its operator's address.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CosmosValidator {
    pub operator: String,
    pub moniker: String,
    pub website: String,
    pub details: String,
    /// The share of its delegators' rewards it keeps, as a fraction.
    pub commission: f64,
    /// What is staked with it, in the coin's base units.
    pub tokens: u128,
    /// In the active set, and not jailed: only such a validator earns.
    pub earns: bool,
}

/// What one account has waiting at one validator: each unbonding's amount
/// and when it returns to the account, in Unix seconds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CosmosUnbonding {
    pub entries: Vec<(u128, u64)>,
}

/// Everything an account has staked, by validator.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct CosmosStake {
    pub delegated: BTreeMap<String, u128>,
    pub unbonding: BTreeMap<String, CosmosUnbonding>,
    /// The network's own coin earned and not yet paid out, in whole base
    /// units.
    pub rewards: BTreeMap<String, u128>,
}

/// How many items a staking list is asked for at a time.
const PAGE: u32 = 200;

fn text<'a>(value: &'a Value, name: &str) -> Result<&'a str, ApiError> {
    value[name]
        .as_str()
        .or_decode(&format!("Cosmos staking: missing {name}"))
}

fn units(value: &Value, name: &str) -> Result<u128, ApiError> {
    text(value, name)?
        .parse()
        .ok()
        .or_decode(&format!("Cosmos staking: bad {name}"))
}

fn params(answer: &Value) -> Result<CosmosStakingParams, ApiError> {
    let params = &answer["params"];
    Ok(CosmosStakingParams {
        bond_denom: text(params, "bond_denom")?.to_string(),
        max_entries: params["max_entries"]
            .as_u64()
            .and_then(|most| usize::try_from(most).ok())
            .or_decode("Cosmos staking: missing max_entries")?,
    })
}

fn validator(value: &Value) -> Result<CosmosValidator, ApiError> {
    let described = |name: &str| {
        value["description"][name]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_string()
    };
    Ok(CosmosValidator {
        operator: text(value, "operator_address")?.to_string(),
        moniker: described("moniker"),
        website: described("website"),
        details: described("details"),
        commission: text(&value["commission"]["commission_rates"], "rate")?
            .parse()
            .ok()
            .filter(|rate| (0.0..=1.0).contains(rate))
            .or_decode("Cosmos staking: bad commission rate")?,
        tokens: units(value, "tokens")?,
        earns: text(value, "status")? == "BOND_STATUS_BONDED"
            && !value["jailed"]
                .as_bool()
                .or_decode("Cosmos staking: missing jailed")?,
    })
}

/// A delegation's validator and amount, of `owner`'s in `denom`.
fn delegation(value: &Value, owner: &str, denom: &str) -> Result<(String, u128), ApiError> {
    let held = &value["delegation"];
    if text(held, "delegator_address")? != owner {
        return Err(ApiError::decode("Cosmos staking: another account's stake"));
    }
    if text(&value["balance"], "denom")? != denom {
        return Err(ApiError::decode("Cosmos staking: another coin's stake"));
    }
    Ok((
        text(held, "validator_address")?.to_string(),
        units(&value["balance"], "amount")?,
    ))
}

fn unbonding(value: &Value, owner: &str) -> Result<(String, CosmosUnbonding), ApiError> {
    if text(value, "delegator_address")? != owner {
        return Err(ApiError::decode("Cosmos staking: another account's stake"));
    }
    let entries = value["entries"]
        .as_array()
        .or_decode("Cosmos staking: missing entries")?
        .iter()
        .map(|entry| {
            let completes =
                crate::api::time::parse_iso8601_timestamp(text(entry, "completion_time")?)
                    .filter(|at| *at >= 0.0)
                    .or_decode("Cosmos staking: bad completion_time")?;
            Ok((units(entry, "balance")?, completes as u64))
        })
        .collect::<Result<_, ApiError>>()?;
    Ok((
        text(value, "validator_address")?.to_string(),
        CosmosUnbonding { entries },
    ))
}

/// The whole base units of `denom` each validator owes. A reward is a
/// decimal, of which a payout leaves the fraction.
fn rewards(answer: &Value, denom: &str) -> Result<BTreeMap<String, u128>, ApiError> {
    answer["rewards"]
        .as_array()
        .or_decode("Cosmos staking: missing rewards")?
        .iter()
        .map(|owed| {
            // A gateway writes an empty list as `null` or `[]`.
            let coins = owed["reward"].as_array().map_or(&[][..], Vec::as_slice);
            let mut held = 0;
            for coin in coins {
                if text(coin, "denom")? == denom {
                    let amount = text(coin, "amount")?;
                    held = amount
                        .split_once('.')
                        .map_or(amount, |(whole, _)| whole)
                        .parse()
                        .ok()
                        .or_decode("Cosmos staking: bad reward")?;
                }
            }
            Ok((text(owed, "validator_address")?.to_string(), held))
        })
        .collect()
}

impl CosmosClient {
    pub(crate) async fn fetch_staking_params(&self) -> Result<CosmosStakingParams, ApiError> {
        params(&self.get("/cosmos/staking/v1beta1/params").await?)
    }

    /// The validators of the active set, in the node's order.
    pub(crate) async fn fetch_bonded_validators(&self) -> Result<Vec<CosmosValidator>, ApiError> {
        self.get_all(
            &format!(
                "/cosmos/staking/v1beta1/validators?status=BOND_STATUS_BONDED&pagination.limit={PAGE}"
            ),
            "validators",
        )
        .await?
        .iter()
        .map(validator)
        .collect()
    }

    /// The validator at `operator`, or `None` where the network has none.
    pub(crate) async fn fetch_validator(
        &self,
        operator: &str,
    ) -> Result<Option<CosmosValidator>, ApiError> {
        let answer = match self
            .get(&format!("/cosmos/staking/v1beta1/validators/{operator}"))
            .await
        {
            Ok(answer) => answer,
            Err(error) if is_not_found(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        let found = validator(&answer["validator"])?;
        if found.operator != operator {
            return Err(ApiError::decode("Cosmos staking: another validator"));
        }
        Ok(Some(found))
    }

    /// The validators `owner` has delegated to.
    pub(crate) async fn fetch_delegated_validators(
        &self,
        owner: &str,
    ) -> Result<Vec<CosmosValidator>, ApiError> {
        self.get_all(
            &format!(
                "/cosmos/staking/v1beta1/delegators/{owner}/validators?pagination.limit={PAGE}"
            ),
            "validators",
        )
        .await?
        .iter()
        .map(validator)
        .collect()
    }

    /// What `owner` has delegated, is unbonding and has earned, in `denom`.
    pub(crate) async fn fetch_stake(
        &self,
        owner: &str,
        denom: &str,
    ) -> Result<CosmosStake, ApiError> {
        let delegated = self
            .get_all(
                &format!("/cosmos/staking/v1beta1/delegations/{owner}?pagination.limit={PAGE}"),
                "delegation_responses",
            )
            .await?;
        let waiting = self
            .get_all(
                &format!(
                    "/cosmos/staking/v1beta1/delegators/{owner}/unbonding_delegations?pagination.limit={PAGE}"
                ),
                "unbonding_responses",
            )
            .await?;
        let owed = self
            .get(&format!(
                "/cosmos/distribution/v1beta1/delegators/{owner}/rewards"
            ))
            .await?;
        Ok(CosmosStake {
            delegated: delegated
                .iter()
                .map(|held| delegation(held, owner, denom))
                .collect::<Result<_, _>>()?,
            unbonding: waiting
                .iter()
                .map(|held| unbonding(held, owner))
                .collect::<Result<_, _>>()?,
            rewards: rewards(&owed, denom)?,
        })
    }

    /// The address the network pays `owner`'s staking rewards to: its own
    /// unless the account named another.
    pub(crate) async fn fetch_staking_reward_address(
        &self,
        owner: &str,
    ) -> Result<String, ApiError> {
        let answer = self
            .get(&format!(
                "/cosmos/distribution/v1beta1/delegators/{owner}/withdraw_address"
            ))
            .await?;
        text(&answer, "withdraw_address")
            .ok()
            .filter(|address| !address.is_empty())
            .map(str::to_string)
            .or_decode("Cosmos staking: missing withdraw_address")
    }
}

#[cfg(test)]
#[path = "../tests/cosmos_staking.rs"]
mod tests;
