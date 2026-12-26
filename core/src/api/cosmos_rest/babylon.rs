//! Babylon Genesis's Bitcoin staking modules, read through the same REST
//! gateway as its bank and auth: the staking parameters in force at a
//! Bitcoin height, the Bitcoin light client's tip, the finality providers
//! and the active set, one delegation by its staking transaction, and what
//! an account's stakes have earned.

use std::sync::Arc;

use serde_json::Value;

use super::{CosmosClient, is_not_found};
use crate::api::error::{ApiError, OrDecode};

/// One version of the staking parameters, as `x/btcstaking` holds it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct BabylonStakingParams {
    pub version: u32,
    /// The covenant committee's x-only keys, in the chain's order.
    pub covenant_keys: Vec<[u8; 32]>,
    pub covenant_quorum: u32,
    pub min_staking_value: u64,
    pub max_staking_value: u64,
    pub min_staking_time: u32,
    pub max_staking_time: u32,
    /// Where a slashing transaction burns or sends the slashed share.
    pub slashing_script: Vec<u8>,
    pub min_slashing_fee: u64,
    /// The share slashed, as the chain writes it (`0.001000000000000000`).
    pub slashing_rate: String,
    pub unbonding_time: u32,
    pub unbonding_fee: u64,
    /// The gas a pre-staking registration pays on top of what it uses.
    pub delegation_creation_base_gas_fee: u64,
    /// The Babylon height until which only allow-listed stakes register.
    pub allow_list_expiration_height: u64,
    /// The Bitcoin height these parameters take effect at.
    pub btc_activation_height: u32,
}

/// A finality provider a delegation may name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FinalityProvider {
    pub btc_key: [u8; 32],
    pub moniker: String,
    pub website: String,
    pub details: String,
    /// Its commission as the chain writes it.
    pub commission: String,
    pub slashed: bool,
    pub jailed: bool,
    pub soft_deleted: bool,
}

/// A finality provider in the active set at a height, with its power.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActiveFinalityProvider {
    pub btc_key: [u8; 32],
    pub voting_power: u64,
    pub jailed: bool,
}

/// Where a delegation stands on Babylon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DelegationStatus {
    /// Registered, waiting for the covenant committee's signatures.
    Pending,
    /// The committee has signed; the staking transaction is not yet
    /// confirmed deep enough on Bitcoin.
    Verified,
    Active,
    Unbonded,
    Expired,
}

/// A covenant member's signature over the unbonding transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CovenantSignature {
    pub key: [u8; 32],
    pub signature: [u8; 64],
}

/// One BTC delegation, by its staking transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BtcDelegation {
    pub staker_address: String,
    pub staker_key: [u8; 32],
    pub finality_providers: Vec<[u8; 32]>,
    pub staking_time: u32,
    pub unbonding_time: u32,
    pub total: u64,
    pub staking_tx: Vec<u8>,
    pub staking_output_index: u32,
    pub status: DelegationStatus,
    pub params_version: u32,
    /// How many covenant members have signed its slashing transactions.
    pub covenant_signers: usize,
    /// The members' signatures over its unbonding transaction.
    pub unbonding_signatures: Vec<CovenantSignature>,
}

impl BtcDelegation {
    /// Whether two servers say the same of a delegation. Its committee's
    /// signatures are left out: they come in one at a time, so one server
    /// may list fewer, and each is proved by its member's key.
    pub(crate) fn same(&self, other: &Self) -> bool {
        let unsigned = |held: &Self| Self {
            covenant_signers: 0,
            unbonding_signatures: Vec::new(),
            ..held.clone()
        };
        unsigned(self) == unsigned(other)
    }
}

fn key(text: &str) -> Result<[u8; 32], ApiError> {
    hex::decode(text)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .or_decode("Babylon: not a 32-byte key")
}

fn number(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
}

fn field(value: &Value, name: &str) -> Result<u64, ApiError> {
    number(&value[name]).or_decode(&format!("Babylon: missing {name}"))
}

fn small(value: &Value, name: &str) -> Result<u32, ApiError> {
    u32::try_from(field(value, name)?)
        .ok()
        .or_decode(&format!("Babylon: {name} out of range"))
}

pub(crate) fn staking_params(
    params: &Value,
    version: u32,
) -> Result<BabylonStakingParams, ApiError> {
    use base64::Engine as _;
    let covenant_keys = params["covenant_pks"]
        .as_array()
        .or_decode("Babylon params: missing covenant keys")?
        .iter()
        .map(|key_text| key(key_text.as_str().unwrap_or_default()))
        .collect::<Result<Vec<_>, _>>()?;
    let slashing_script = base64::engine::general_purpose::STANDARD
        .decode(params["slashing_pk_script"].as_str().unwrap_or_default())
        .ok()
        .filter(|script| !script.is_empty())
        .or_decode("Babylon params: missing slashing script")?;
    let slashing_rate = params["slashing_rate"]
        .as_str()
        .filter(|rate| !rate.is_empty())
        .or_decode("Babylon params: missing slashing rate")?
        .to_string();
    Ok(BabylonStakingParams {
        version,
        covenant_keys,
        covenant_quorum: small(params, "covenant_quorum")?,
        min_staking_value: field(params, "min_staking_value_sat")?,
        max_staking_value: field(params, "max_staking_value_sat")?,
        min_staking_time: small(params, "min_staking_time_blocks")?,
        max_staking_time: small(params, "max_staking_time_blocks")?,
        slashing_script,
        min_slashing_fee: field(params, "min_slashing_tx_fee_sat")?,
        slashing_rate,
        unbonding_time: small(params, "unbonding_time_blocks")?,
        unbonding_fee: field(params, "unbonding_fee_sat")?,
        delegation_creation_base_gas_fee: field(params, "delegation_creation_base_gas_fee")?,
        allow_list_expiration_height: field(params, "allow_list_expiration_height")?,
        btc_activation_height: small(params, "btc_activation_height")?,
    })
}

pub(crate) fn finality_provider(provider: &Value) -> Result<FinalityProvider, ApiError> {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    let description = &provider["description"];
    Ok(FinalityProvider {
        btc_key: key(provider["btc_pk"].as_str().unwrap_or_default())?,
        moniker: text(&description["moniker"]),
        website: text(&description["website"]),
        details: text(&description["details"]),
        commission: text(&provider["commission"]),
        slashed: number(&provider["slashed_babylon_height"]).unwrap_or(0) > 0
            || number(&provider["slashed_btc_height"]).unwrap_or(0) > 0,
        jailed: provider["jailed"].as_bool().unwrap_or(false),
        soft_deleted: provider["soft_deleted"].as_bool().unwrap_or(false),
    })
}

pub(crate) fn active_finality_provider(
    provider: &Value,
) -> Result<ActiveFinalityProvider, ApiError> {
    Ok(ActiveFinalityProvider {
        btc_key: key(provider["btc_pk_hex"].as_str().unwrap_or_default())?,
        voting_power: field(provider, "voting_power")?,
        jailed: provider["jailed"].as_bool().unwrap_or(false),
    })
}

pub(crate) fn btc_delegation(delegation: &Value) -> Result<BtcDelegation, ApiError> {
    use base64::Engine as _;
    let status = match delegation["status_desc"].as_str() {
        Some("PENDING") => DelegationStatus::Pending,
        Some("VERIFIED") => DelegationStatus::Verified,
        Some("ACTIVE") => DelegationStatus::Active,
        Some("UNBONDED") => DelegationStatus::Unbonded,
        Some("EXPIRED") => DelegationStatus::Expired,
        _ => return Err(ApiError::decode("Babylon delegation: unknown status")),
    };
    let unbonding_signatures = delegation["undelegation_response"]["covenant_unbonding_sig_list"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|entry| {
            let signature = base64::engine::general_purpose::STANDARD
                .decode(entry["sig"].as_str().unwrap_or_default())
                .ok()
                .and_then(|bytes| <[u8; 64]>::try_from(bytes).ok())
                .or_decode("Babylon delegation: covenant signature is not 64 bytes")?;
            Ok(CovenantSignature {
                key: key(entry["pk"].as_str().unwrap_or_default())?,
                signature,
            })
        })
        .collect::<Result<Vec<_>, ApiError>>()?;
    Ok(BtcDelegation {
        staker_address: delegation["staker_addr"]
            .as_str()
            .or_decode("Babylon delegation: missing staker")?
            .to_string(),
        staker_key: key(delegation["btc_pk"].as_str().unwrap_or_default())?,
        finality_providers: delegation["fp_btc_pk_list"]
            .as_array()
            .or_decode("Babylon delegation: missing finality providers")?
            .iter()
            .map(|provider| key(provider.as_str().unwrap_or_default()))
            .collect::<Result<_, _>>()?,
        staking_time: small(delegation, "staking_time")?,
        unbonding_time: small(delegation, "unbonding_time")?,
        total: field(delegation, "total_sat")?,
        staking_tx: hex::decode(delegation["staking_tx_hex"].as_str().unwrap_or_default())
            .ok()
            .filter(|tx| !tx.is_empty())
            .or_decode("Babylon delegation: missing staking transaction")?,
        staking_output_index: small(delegation, "staking_output_idx").unwrap_or(0),
        status,
        params_version: small(delegation, "params_version")?,
        covenant_signers: delegation["covenant_sigs"].as_array().map_or(0, Vec::len),
        unbonding_signatures,
    })
}

/// What a reward gauge still holds of `denom`: what was earned less what was
/// withdrawn.
fn unclaimed(gauge: &Value, denom: &str) -> Result<u128, ApiError> {
    let total = |coins: &Value| {
        coins
            .as_array()
            .into_iter()
            .flatten()
            .filter(|coin| coin["denom"] == denom)
            .try_fold(0u128, |total, coin| {
                total.checked_add(coin["amount"].as_str()?.parse().ok()?)
            })
            .or_decode("Babylon rewards: bad amount")
    };
    total(&gauge["coins"])?
        .checked_sub(total(&gauge["withdrawn_coins"])?)
        .or_decode("Babylon rewards: more withdrawn than earned")
}

/// The reward gauges a Bitcoin staker's claim empties together: what its
/// Bitcoin stakes earned, and what they earned for BABY staked beside them.
const BTC_STAKER_GAUGES: [&str; 2] = ["BTC_STAKER", "COSTAKER"];

impl CosmosClient {
    /// What `read` answers alike on two servers, or on the only one there is
    /// ([`agreed`](crate::api::http::agreed)): for what bitcoin is locked
    /// by, which one server's word does not decide. Everything one `read`
    /// asks, one server answers.
    pub(crate) async fn agreed<T, F, Fut>(
        &self,
        same: impl Fn(&T, &T) -> bool,
        read: F,
    ) -> Result<T, ApiError>
    where
        F: Fn(CosmosClient) -> Fut,
        Fut: std::future::Future<Output = Result<T, ApiError>>,
    {
        crate::api::http::agreed(&self.endpoints, same, |endpoint| {
            read(CosmosClient::new(Arc::new(vec![endpoint])))
        })
        .await
    }

    /// The staking parameters in force at Bitcoin height `height`.
    pub(crate) async fn fetch_babylon_params_at(
        &self,
        height: u32,
    ) -> Result<BabylonStakingParams, ApiError> {
        let response = self
            .get(&format!(
                "/babylon/btcstaking/v1/params/btc_height/{height}"
            ))
            .await?;
        let version = small(&response, "version")?;
        staking_params(&response["params"], version)
    }

    /// One version of the staking parameters.
    pub(crate) async fn fetch_babylon_params(
        &self,
        version: u32,
    ) -> Result<BabylonStakingParams, ApiError> {
        let response = self
            .get(&format!("/babylon/btcstaking/v1/params/{version}"))
            .await?;
        staking_params(&response["params"], version)
    }

    /// The height of the Bitcoin block Babylon's light client is at.
    pub(crate) async fn fetch_babylon_btc_tip(&self) -> Result<u32, ApiError> {
        let response = self.get("/babylon/btclightclient/v1/tip").await?;
        small(&response["header"], "height")
    }

    /// Every finality provider Babylon knows, read to the end of the list.
    pub(crate) async fn fetch_finality_providers(&self) -> Result<Vec<FinalityProvider>, ApiError> {
        self.get_all(
            "/babylon/btcstaking/v1/finality_providers?pagination.limit=500",
            "finality_providers",
        )
        .await?
        .iter()
        .map(finality_provider)
        .collect()
    }

    /// The finality providers with voting power at Babylon height `height`,
    /// read to the end of the list.
    pub(crate) async fn fetch_active_finality_providers(
        &self,
        height: u64,
    ) -> Result<Vec<ActiveFinalityProvider>, ApiError> {
        self.get_all(
            &format!("/babylon/finality/v1/finality_providers/{height}?pagination.limit=1000"),
            "finality_providers",
        )
        .await?
        .iter()
        .map(active_finality_provider)
        .collect()
    }

    /// The finality provider whose Bitcoin key is `key`; `None` for one
    /// Babylon does not hold.
    pub(crate) async fn fetch_finality_provider(
        &self,
        key: &[u8; 32],
    ) -> Result<Option<FinalityProvider>, ApiError> {
        match self
            .get(&format!(
                "/babylon/btcstaking/v1/finality_providers/{}/finality_provider",
                hex::encode(key)
            ))
            .await
        {
            Ok(response) => finality_provider(&response["finality_provider"]).map(Some),
            Err(error) if is_not_found(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The delegation staked by `staking_txid`; `None` for one Babylon does
    /// not hold.
    pub(crate) async fn fetch_btc_delegation(
        &self,
        staking_txid: &str,
    ) -> Result<Option<BtcDelegation>, ApiError> {
        match self
            .get(&format!(
                "/babylon/btcstaking/v1/btc_delegation/{staking_txid}"
            ))
            .await
        {
            Ok(response) => btc_delegation(&response["btc_delegation"]).map(Some),
            Err(error) if is_not_found(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// [`Self::fetch_btc_delegation`] as two servers answer it
    /// ([`Self::agreed`]).
    pub(crate) async fn fetch_agreed_btc_delegation(
        &self,
        staking_txid: &str,
    ) -> Result<Option<BtcDelegation>, ApiError> {
        self.agreed(
            |one: &Option<BtcDelegation>, other| match (one, other) {
                (Some(one), Some(other)) => one.same(other),
                (one, other) => one.is_none() && other.is_none(),
            },
            |node| async move { node.fetch_btc_delegation(staking_txid).await },
        )
        .await
    }
    /// What a Bitcoin staker's claim would pay `address` now, in base units
    /// of `denom`. Zero for an account that never earned any.
    pub(crate) async fn fetch_btc_staker_rewards(
        &self,
        address: &str,
        denom: &str,
    ) -> Result<u128, ApiError> {
        let response = match self
            .get(&format!(
                "/babylon/incentive/address/{address}/reward_gauge"
            ))
            .await
        {
            Ok(response) => response,
            Err(error) if is_not_found(&error) => return Ok(0),
            Err(error) => return Err(error),
        };
        let gauges = response["reward_gauges"]
            .as_object()
            .or_decode("Babylon rewards: missing gauges")?;
        BTC_STAKER_GAUGES
            .iter()
            .filter_map(|name| gauges.get(*name))
            .try_fold(0u128, |total, gauge| {
                total
                    .checked_add(unclaimed(gauge, denom)?)
                    .or_decode("Babylon rewards: amount overflows")
            })
    }

    /// The address the chain pays `address`'s rewards to: its own unless the
    /// account named another.
    pub(crate) async fn fetch_reward_address(&self, address: &str) -> Result<String, ApiError> {
        self.get(&format!(
            "/babylon/incentive/delegators/{address}/withdraw_address"
        ))
        .await?["withdraw_address"]
            .as_str()
            .filter(|address| !address.is_empty())
            .map(str::to_string)
            .or_decode("Babylon rewards: missing withdraw address")
    }
}
