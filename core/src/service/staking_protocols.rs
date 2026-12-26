//! Account-chain staking uses the same immutable transaction and broadcast journal
//! as transfers. The chain's owned accounts, pools and objects authorise operations.
use super::*;
use crate::api::endpoint::EndpointApi;
use crate::api::{aptos_indexer::AptosIndexerClient, fastnear::FastnearClient};
use crate::send::stages::{PreparedPayload, StoredSend};
use crate::staking::{StakingAction, StakingPosition, StakingPositionStatus, StakingRequest};
use futures::{StreamExt, TryStreamExt, stream};

fn staking_amount(request: &StakingRequest) -> Result<u128, SpectraBridgeError> {
    let value = request
        .amount
        .as_deref()
        .ok_or_else(|| SpectraBridgeError::invalid("Review an explicit staking amount"))?;
    let amount = crate::amount::input::parse_raw_amount(
        value,
        u32::from(request.chain_id.native_decimals()),
    )?;
    if amount == 0 {
        return Err(SpectraBridgeError::invalid(
            "Staking amount must be positive",
        ));
    }
    Ok(amount)
}
fn staking_target(request: &StakingRequest) -> Result<&str, SpectraBridgeError> {
    let target = if request.action == StakingAction::Stake {
        request.validator_id.as_deref()
    } else {
        request.position_id.as_deref()
    };
    target
        .ok_or_else(|| SpectraBridgeError::invalid("Select an owned staking position or validator"))
}
/// The 32-byte Ed25519 key a staking build is signed with, from its hex.
fn staking_public_key(
    hex_key: Option<&str>,
    network: &str,
) -> Result<[u8; 32], SpectraBridgeError> {
    hex::decode(
        hex_key.ok_or_else(|| {
            SpectraBridgeError::refused("Missing %@ staking public key", [network])
        })?,
    )?
    .try_into()
    .map_err(|_| SpectraBridgeError::refused("Invalid %@ public key", [network]))
}

/// The staking-pool call an action makes on NEAR: its method, its JSON
/// arguments and the deposit it attaches. Built and rechecked alike.
fn near_staking_call(
    action: StakingAction,
    amount: u128,
) -> Result<(&'static str, Vec<u8>, u128), SpectraBridgeError> {
    Ok(match action {
        StakingAction::Stake => ("deposit_and_stake", b"{}".to_vec(), amount),
        StakingAction::Unstake => (
            "unstake",
            serde_json::to_vec(&serde_json::json!({"amount": amount.to_string()}))?,
            0,
        ),
        _ => (
            "withdraw",
            serde_json::to_vec(&serde_json::json!({"amount": amount.to_string()}))?,
            0,
        ),
    })
}

async fn prepare_solana_staking(
    client: SolanaClient,
    request: &StakingRequest,
    owner: &str,
    target: &str,
    amount: u128,
) -> Result<PreparedPayload, SpectraBridgeError> {
    let amount = u64::try_from(amount).map_err(SpectraBridgeError::invalid)?;
    let blockhash = client.fetch_recent_blockhash().await?;
    let (rent, seed) = if request.action == StakingAction::Stake {
        let validators = client.fetch_staking_validators().await?;
        if !validators.current.iter().any(|v| v.vote_pubkey == target) {
            return Err(SpectraBridgeError::invalid(
                "Select an active Solana vote account",
            ));
        }
        if amount < client.fetch_stake_minimum().await? {
            return Err(SpectraBridgeError::invalid(
                "Stake is below the live minimum delegation",
            ));
        }
        (
            client.fetch_stake_rent().await?,
            Some(crate::store::new_id().replace('-', "")),
        )
    } else {
        validate_sol_position(&client, owner, target, request.action, amount).await?;
        (0, None)
    };
    let mut prepared = crate::send::solana::prepare_staking_data(
        owner,
        target,
        amount,
        rent,
        &blockhash,
        seed.as_deref(),
        request.action,
    )?;
    let fee = client.fetch_staking_message_fee(&prepared.message).await?;
    prepared.network_fee = Some(fee);
    // Before the simulation, whose refusal would not say the SOL is short.
    crate::send::solana::sender_pays_fee(
        &client,
        &prepared.payer,
        fee,
        solana_staking_debit(request.action, amount, rent),
    )
    .await?;
    if !client.simulate_staking_message(&prepared.message).await? {
        return Err(SpectraBridgeError::invalid(
            "Solana staking simulation refused this authority, amount or unlock state",
        ));
    }
    Ok(PreparedPayload::Solana(prepared))
}

/// What a Solana staking action does to the payer's SOL besides its fee: a
/// stake moves the amount and its new account's rent into that account, a
/// withdrawal returns the amount to the payer, its recipient, and a
/// deactivation moves none.
fn solana_staking_debit(
    action: StakingAction,
    amount: u64,
    rent: u64,
) -> crate::send::solana::SolDebit {
    use crate::send::solana::SolDebit;
    match action {
        StakingAction::Stake => SolDebit::Stake { amount, rent },
        StakingAction::Withdraw => SolDebit::Credit(amount),
        _ => SolDebit::Credit(0),
    }
}

async fn prepare_sui_staking(
    client: SuiClient,
    request: &StakingRequest,
    owner: &str,
    target: &str,
    amount: u128,
    last_epoch: u64,
) -> Result<PreparedPayload, SpectraBridgeError> {
    let chain = request.chain_id;
    let amount = u64::try_from(amount).map_err(SpectraBridgeError::invalid)?;
    client.validate_staking_system(chain).await?;
    let prepared = if request.action == StakingAction::Stake {
        if amount < chain.sui_staking_minimum()? {
            return Err(SpectraBridgeError::invalid(
                "Sui stake is below the protocol minimum",
            ));
        }
        if !client
            .fetch_staking_validators()
            .await?
            .iter()
            .any(|v| v.sui_address == target)
        {
            return Err(SpectraBridgeError::invalid(
                "Select an active Sui validator",
            ));
        }
        crate::send::sui::prepare_staking(
            &client,
            chain,
            owner,
            Some(target),
            amount,
            None,
            Chain::Sui.sui_staking_gas_budget()?,
            last_epoch,
        )
        .await?
    } else {
        let object = validate_sui_position(&client, owner, target, amount).await?;
        crate::send::sui::prepare_staking(
            &client,
            chain,
            owner,
            None,
            0,
            Some((target, &object)),
            Chain::Sui.sui_staking_gas_budget()?,
            last_epoch,
        )
        .await?
    };
    client.simulate(&prepared.bytes).await?;
    Ok(PreparedPayload::Sui(prepared))
}

async fn prepare_aptos_staking(
    client: AptosClient,
    request: &StakingRequest,
    owner: &str,
    target: &str,
    amount: u128,
    public: [u8; 32],
) -> Result<PreparedPayload, SpectraBridgeError> {
    use crate::send::aptos::{self as aptos, MAX_DELEGATION_GAS, delegation_gas, gas_unit_price};
    let chain = request.chain_id;
    let amount = u64::try_from(amount).map_err(SpectraBridgeError::invalid)?;
    validate_aptos_position(&client, owner, target, request.action, amount).await?;
    let price = gas_unit_price(&client).await?;
    let sequence = client.fetch_account_info(owner).await?.0;
    let expiry = crate::store::now_unix() as u64 + chain.aptos_transaction_lifetime_secs()?;
    let network = chain.aptos_chain_id()?;
    let delegation = |gas| {
        aptos::prepare_delegation(
            owner,
            target,
            amount,
            sequence,
            price,
            gas,
            expiry,
            network,
            request.action,
        )
    };
    let function = aptos::delegation_function(request.action)?;
    // Measured with no account paying its gas, as a transfer's is, so what
    // the owner holds does not limit it, and signed for half as much again.
    let (used, moved) = client
        .simulate_staking(
            &delegation(MAX_DELEGATION_GAS)?.sponsored_simulation()?,
            function,
            MAX_DELEGATION_GAS,
        )
        .await?;
    delegation_moves_the_amount(request.chain_id, request.action, amount, moved)?;
    let gas = delegation_gas(used)?;
    require_balance(
        u128::from(client.fetch_balance(owner).await?.octas),
        if request.action == StakingAction::Stake {
            u128::from(amount)
        } else {
            0
        },
        u128::from(price) * u128::from(gas),
    )?;
    let mut prepared = delegation(gas)?;
    let (_, moved) = client
        .simulate_staking(&prepared.simulation(&public)?, function, gas)
        .await?;
    delegation_moves_the_amount(request.chain_id, request.action, amount, moved)?;
    prepared.staking_public_key = Some(public);
    Ok(PreparedPayload::Aptos(prepared))
}

/// Refuse a delegation-pool action whose simulation moved another amount
/// than the one reviewed, naming the one it would move.
///
/// A pool counts in shares, and an amount turned into shares and back is up
/// to an octa less (`delegation_pool.move`,
/// `coins_to_transfer_to_ensure_min_stake`), which stays staked: every part
/// of a balance that is not all of it comes out so. Past that octa, the pool
/// raised the amount, since a delegator keeps nothing or the minimum in each
/// of its staked and its unlocking balance. The amount it raised it to is one
/// it moves as entered.
fn delegation_moves_the_amount(
    chain: Chain,
    action: StakingAction,
    amount: u64,
    moved: u64,
) -> Result<(), SpectraBridgeError> {
    let shares_round = action != StakingAction::Stake;
    if moved == amount || (shares_round && moved.checked_add(1) == Some(amount)) {
        return Ok(());
    }
    let apt = |octas: u64| {
        format!(
            "{} {}",
            crate::amount::decimal::from_units(
                u128::from(octas),
                u32::from(chain.native_decimals())
            ),
            chain.coin_symbol()
        )
    };
    let (moved, minimum) = (apt(moved), apt(chain.aptos_delegation_minimum()?));
    match action {
        StakingAction::Unstake => Err(SpectraBridgeError::refused(
            "This delegation pool would unlock %@ instead: it keeps nothing or at least %@ staked, and the same unlocking. Enter %@ to unlock that.",
            [&moved, &minimum, &moved],
        )),
        StakingAction::Withdraw => Err(SpectraBridgeError::refused(
            "This delegation pool would withdraw %@ instead: it keeps nothing or at least %@ unlocking. Enter %@ to withdraw that.",
            [&moved, &minimum, &moved],
        )),
        _ => Err(SpectraBridgeError::invalid(
            "Aptos simulation: the delegation pool added another amount",
        )),
    }
}

async fn prepare_near_staking(
    client: NearClient,
    request: &StakingRequest,
    owner: &str,
    target: &str,
    amount: u128,
    public: [u8; 32],
) -> Result<PreparedPayload, SpectraBridgeError> {
    validate_near_position(&client, owner, target, request.action, amount).await?;
    let nonce = client
        .fetch_full_access_key_nonce(owner, &bs58::encode(public).into_string())
        .await?
        .checked_add(1)
        .ok_or_else(|| SpectraBridgeError::invalid("NEAR access-key nonce overflow"))?;
    let (method, args, deposit) = near_staking_call(request.action, amount)?;
    let fee = client
        .function_call_fee_budget(
            owner,
            target,
            method,
            args.len(),
            Chain::Near.near_staking_gas_limit()?,
        )
        .await?;
    require_balance(client.fetch_spendable_balance(owner).await?, deposit, fee)?;
    let hash = crate::derivation::solana::decode_b58_32(&client.fetch_latest_block_hash().await?)?;
    let mut prepared = crate::send::near::PreparedNearFunctionCall::prepare(
        owner,
        public,
        nonce,
        target,
        method,
        args,
        Chain::Near.near_staking_gas_limit()?,
        deposit,
        hash,
    );
    prepared.fee_budget = fee;
    Ok(PreparedPayload::NearFunctionCall(prepared))
}

fn require_balance(balance: u128, amount: u128, fee: u128) -> Result<(), SpectraBridgeError> {
    let required = amount
        .checked_add(fee)
        .ok_or_else(|| SpectraBridgeError::invalid("Staking balance overflow"))?;
    if balance < required {
        return Err(SpectraBridgeError::invalid(
            "Insufficient native balance for staking and network fee",
        ));
    }
    Ok(())
}
fn require_supported_action(request: &StakingRequest) -> Result<(), SpectraBridgeError> {
    if request.chain_id.staking_model() != Some(crate::registry::StakingModel::Delegation) {
        return Err(SpectraBridgeError::invalid("Unsupported staking network"));
    }
    if request.action == StakingAction::ClaimRewards {
        return Err(SpectraBridgeError::invalid(
            "This protocol compounds rewards into stake; unstake and withdraw the owned position",
        ));
    }
    if request.action == StakingAction::Stake && request.position_id.is_some() {
        return Err(SpectraBridgeError::invalid(
            "A new stake selects a validator, not an existing position",
        ));
    }
    Ok(())
}

impl WalletService {
    async fn account_staking_endpoints(
        &self,
        chain: Chain,
    ) -> Result<Arc<Vec<String>>, SpectraBridgeError> {
        Ok(Arc::new(self.staking_endpoints(chain).await?))
    }

    pub(super) async fn prepare_account_staking(
        &self,
        request: &StakingRequest,
        owner: &str,
        public_key_hex: Option<&str>,
    ) -> Result<PreparedPayload, SpectraBridgeError> {
        require_supported_action(request)?;
        let amount = staking_amount(request)?;
        let target = staking_target(request)?;
        let chain = request.chain_id;
        if !crate::send::flow::is_valid_send_address(chain, target.to_string()) {
            return Err(SpectraBridgeError::invalid(
                "Invalid staking target for selected network",
            ));
        }
        let endpoints = self.account_staking_endpoints(chain).await?;
        crate::api::http::race(&endpoints, |endpoint| async move {
            let endpoints = Arc::new(vec![endpoint]);
            match chain {
                Chain::Solana => {
                    prepare_solana_staking(
                        SolanaClient::new(endpoints),
                        request,
                        owner,
                        target,
                        amount,
                    )
                    .await
                }
                Chain::Sui => {
                    prepare_sui_staking(
                        SuiClient::new(endpoints),
                        request,
                        owner,
                        target,
                        amount,
                        self.sui_last_epoch(chain, 1).await?,
                    )
                    .await
                }
                Chain::Aptos => {
                    let public = staking_public_key(public_key_hex, "Aptos")?;
                    prepare_aptos_staking(
                        AptosClient::new(endpoints),
                        request,
                        owner,
                        target,
                        amount,
                        public,
                    )
                    .await
                }
                Chain::Near => {
                    let public = staking_public_key(public_key_hex, "NEAR")?;
                    prepare_near_staking(
                        NearClient::new(endpoints),
                        request,
                        owner,
                        target,
                        amount,
                        public,
                    )
                    .await
                }
                _ => Err(SpectraBridgeError::invalid("Unsupported staking network")),
            }
        })
        .await
    }

    pub(super) async fn fetch_account_staking_positions(
        &self,
        chain: Chain,
        owner: &str,
        known_targets: &[String],
    ) -> Result<Vec<StakingPosition>, SpectraBridgeError> {
        let owner = owner.to_string();
        let endpoints = self.account_staking_endpoints(chain).await?;
        let mut targets = known_targets.to_vec();
        if chain == Chain::Aptos {
            let urls = self
                .api_endpoints(
                    chain,
                    EndpointApi::AptosIndexer,
                    &[EndpointCapability::History],
                )
                .await?;
            targets.extend(
                AptosIndexerClient::new(Arc::new(urls))
                    .fetch_delegation_pool_ids(&owner)
                    .await?,
            );
        } else if chain == Chain::Near {
            let urls = self
                .api_endpoints(chain, EndpointApi::Fastnear, &[EndpointCapability::Staking])
                .await?;
            targets.extend(
                FastnearClient::new(Arc::new(urls))
                    .fetch_staking_pool_ids(&owner)
                    .await?,
            );
        }
        targets.sort();
        targets.dedup();
        crate::api::http::race(&endpoints, |endpoint| {
            let targets = targets.clone();
            let owner = owner.clone();
            Box::pin(async move {
                let endpoints = Arc::new(vec![endpoint]);
                match chain {
                    Chain::Solana => {
                        let client = SolanaClient::new(endpoints);
                        let clock = client.fetch_stake_clock().await?;
                        let accounts = client.fetch_stake_accounts(&owner).await?;
                        Ok(accounts
                            .into_iter()
                            .map(|account| solana_position(account, &owner, &clock))
                            .collect())
                    }
                    Chain::Sui => Ok(SuiClient::new(endpoints)
                        .fetch_stakes(&owner)
                        .await?
                        .into_iter()
                        .map(|stake| StakingPosition {
                            id: stake.id,
                            owner: owner.clone(),
                            status: match (stake.elected, stake.active) {
                                (false, _) => StakingPositionStatus::Inactive,
                                (true, true) => StakingPositionStatus::Active,
                                (true, false) => StakingPositionStatus::Activating,
                            },
                            // The pool of a validator not yet in the active
                            // set is named by its own id.
                            validator_identifier: stake.validator.unwrap_or(stake.object.pool_id),
                            vote_delegate_identifier: None,
                            staked_amount_smallest_unit: stake.object.principal.to_string(),
                            unstakable_amount_smallest_unit: None,
                            unbonding_amount_smallest_unit: "0".into(),
                            withdrawable_amount_smallest_unit: "0".into(),
                            claimable_rewards_smallest_unit: None,
                            pending_rewards_smallest_unit: stake.reward.map(|v| v.to_string()),
                            rewards_unlock_time_unix: None,
                            unlock_epoch: None,
                            unlock_time_unix: None,
                            available_actions: vec![StakingAction::Unstake],
                        })
                        .collect()),
                    Chain::Aptos => {
                        let client = Arc::new(AptosClient::new(endpoints));
                        stream::iter(targets)
                            .map(|pool| {
                                let client = client.clone();
                                let owner = owner.clone();
                                async move {
                                    let value = client
                                        .fetch_delegation(&pool, &owner)
                                        .await?
                                        .ok_or_else(|| {
                                            SpectraBridgeError::invalid(
                                                "Indexed Aptos position is not a delegation pool",
                                            )
                                        })?;
                                    let unlocked = value
                                        .inactive
                                        .checked_add(value.pending_inactive)
                                        .ok_or_else(|| {
                                            SpectraBridgeError::invalid("Aptos stake overflow")
                                        })?;
                                    let mut actions = Vec::new();
                                    if value.active > 0 {
                                        actions.push(StakingAction::Unstake);
                                    }
                                    if value.withdrawable > 0 {
                                        actions.push(StakingAction::Withdraw);
                                    }
                                    Ok::<_, SpectraBridgeError>(
                                        (value.active > 0 || unlocked > 0).then(|| {
                                            StakingPosition {
                                                id: pool.clone(),
                                                owner: owner.clone(),
                                                validator_identifier: pool.clone(),
                                                vote_delegate_identifier: None,
                                                status: if value.withdrawable > 0 {
                                                    StakingPositionStatus::Withdrawable
                                                } else if unlocked > 0 {
                                                    StakingPositionStatus::Unbonding
                                                } else {
                                                    StakingPositionStatus::Active
                                                },
                                                staked_amount_smallest_unit: value
                                                    .active
                                                    .to_string(),
                                                unstakable_amount_smallest_unit: None,
                                                unbonding_amount_smallest_unit: unlocked
                                                    .saturating_sub(value.withdrawable)
                                                    .to_string(),
                                                withdrawable_amount_smallest_unit: value
                                                    .withdrawable
                                                    .to_string(),
                                                claimable_rewards_smallest_unit: None,
                                                pending_rewards_smallest_unit: None,
                                                rewards_unlock_time_unix: None,
                                                unlock_epoch: None,
                                                unlock_time_unix: (value.withdrawable == 0
                                                    && unlocked > 0)
                                                    .then_some(value.locked_until),
                                                available_actions: actions,
                                            }
                                        }),
                                    )
                                }
                            })
                            .buffer_unordered(8)
                            .try_collect::<Vec<_>>()
                            .await
                            .map(|positions| positions.into_iter().flatten().collect())
                    }
                    Chain::Near => {
                        let client = Arc::new(NearClient::new(endpoints));
                        stream::iter(targets)
                            .map(|pool| {
                                let client = client.clone();
                                let owner = owner.clone();
                                async move {
                                    let value =
                                        client.fetch_staking_pool(chain, &pool, &owner).await?;
                                    let active = value
                                        .account
                                        .staked_balance
                                        .parse::<u128>()
                                        .map_err(SpectraBridgeError::invalid)?;
                                    let unlocked = value
                                        .account
                                        .unstaked_balance
                                        .parse::<u128>()
                                        .map_err(SpectraBridgeError::invalid)?;
                                    let ready = value.account.can_withdraw && unlocked > 0;
                                    let mut actions = Vec::new();
                                    if active > 0 {
                                        actions.push(StakingAction::Unstake);
                                    }
                                    if ready {
                                        actions.push(StakingAction::Withdraw);
                                    }
                                    Ok::<_, SpectraBridgeError>((active > 0 || unlocked > 0).then(
                                        || StakingPosition {
                                            id: pool.clone(),
                                            owner: owner.clone(),
                                            validator_identifier: pool.clone(),
                                            vote_delegate_identifier: None,
                                            status: if ready {
                                                StakingPositionStatus::Withdrawable
                                            } else if unlocked > 0 {
                                                StakingPositionStatus::Unbonding
                                            } else {
                                                StakingPositionStatus::Active
                                            },
                                            staked_amount_smallest_unit: active.to_string(),
                                            unstakable_amount_smallest_unit: None,
                                            unbonding_amount_smallest_unit: if ready {
                                                "0".into()
                                            } else {
                                                unlocked.to_string()
                                            },
                                            withdrawable_amount_smallest_unit: if ready {
                                                unlocked.to_string()
                                            } else {
                                                "0".into()
                                            },
                                            claimable_rewards_smallest_unit: None,
                                            pending_rewards_smallest_unit: None,
                                            rewards_unlock_time_unix: None,
                                            unlock_epoch: None,
                                            unlock_time_unix: None,
                                            available_actions: actions,
                                        },
                                    ))
                                }
                            })
                            .buffer_unordered(8)
                            .try_collect::<Vec<_>>()
                            .await
                            .map(|positions| positions.into_iter().flatten().collect())
                    }
                    _ => Err(SpectraBridgeError::invalid("Unsupported staking network")),
                }
            })
                as futures::future::BoxFuture<'_, Result<Vec<StakingPosition>, SpectraBridgeError>>
        })
        .await
    }

    pub(super) async fn validate_account_staking_state(
        &self,
        stored: &StoredSend,
    ) -> Result<(), SpectraBridgeError> {
        let request = stored
            .view
            .staking
            .as_ref()
            .ok_or_else(|| SpectraBridgeError::invalid("Missing staking intent"))?;
        require_supported_action(request)?;
        let owner = &stored.view.sender;
        let chain = request.chain_id;
        if chain != stored.view.chain_id || request.wallet_id != stored.view.wallet_id {
            return Err(SpectraBridgeError::invalid(
                "Staking wallet or network differs from the reviewed artifact",
            ));
        }
        let amount = staking_amount(request)?;
        let target = staking_target(request)?;
        let endpoints = self.account_staking_endpoints(chain).await?;
        crate::api::http::race(&endpoints, |endpoint| async move {
            let endpoints = Arc::new(vec![endpoint]);
            match &stored.prepared {
                PreparedPayload::Solana(prepared) if chain == Chain::Solana => {
                    let client = SolanaClient::new(endpoints);
                    let amount = u64::try_from(amount).map_err(SpectraBridgeError::invalid)?;
                    let rent = if request.action == StakingAction::Stake {
                        if amount < client.fetch_stake_minimum().await?
                            || !client
                                .fetch_staking_validators()
                                .await?
                                .current
                                .iter()
                                .any(|v| v.vote_pubkey == target)
                        {
                            return Err(SpectraBridgeError::invalid(
                                "Solana validator or minimum delegation changed",
                            ));
                        }
                        client.fetch_stake_rent().await?
                    } else {
                        validate_sol_position(&client, owner, target, request.action, amount)
                            .await?;
                        0
                    };
                    let expected = crate::send::solana::prepare_staking_data(
                        owner,
                        target,
                        amount,
                        rent,
                        &prepared.recent_blockhash(),
                        prepared.account_seed.as_deref(),
                        request.action,
                    )?;
                    if expected.message != prepared.message {
                        return Err(SpectraBridgeError::invalid(
                            "Solana staking data or rent changed; review again",
                        ));
                    }
                    let fee = client.fetch_staking_message_fee(&prepared.message).await?;
                    if prepared.network_fee.is_none_or(|reviewed| fee > reviewed)
                        || prepared.stake_rent != Some(rent)
                    {
                        return Err(SpectraBridgeError::invalid(
                            "Solana fee or rent exceeds reviewed amount",
                        ));
                    }
                    crate::send::solana::sender_pays_fee(
                        &client,
                        &crate::derivation::solana::decode_b58_32(owner)?,
                        fee,
                        solana_staking_debit(request.action, amount, rent),
                    )
                    .await?;
                    if !client.simulate_staking_message(&prepared.message).await? {
                        return Err(SpectraBridgeError::invalid(
                            "Solana staking authority or withdrawal is no longer valid",
                        ));
                    }
                }
                PreparedPayload::Sui(prepared) if chain == Chain::Sui => {
                    self.require_sui_epoch(chain, stored).await?;
                    let client = SuiClient::new(endpoints);
                    let amount = u64::try_from(amount).map_err(SpectraBridgeError::invalid)?;
                    client.validate_staking_system(chain).await?;
                    let mut gas = prepared.objects.clone();
                    let object = if request.action == StakingAction::Stake {
                        if !client
                            .fetch_staking_validators()
                            .await?
                            .iter()
                            .any(|v| v.sui_address == target)
                        {
                            return Err(SpectraBridgeError::invalid(
                                "Sui validator is no longer active",
                            ));
                        }
                        if amount < chain.sui_staking_minimum()? {
                            return Err(SpectraBridgeError::invalid(
                                "Sui stake is below the protocol minimum",
                            ));
                        }
                        None
                    } else {
                        let object = validate_sui_position(&client, owner, target, amount).await?;
                        let id = hex::decode(target.trim_start_matches("0x"))?;
                        let stored = gas.pop().ok_or_else(|| {
                            SpectraBridgeError::invalid("Missing reviewed Sui stake object")
                        })?;
                        if stored.id.as_slice() != id
                            || stored.version != object.version
                            || stored.digest != object.digest
                        {
                            return Err(SpectraBridgeError::invalid(
                                "Sui stake object changed; review again",
                            ));
                        }
                        Some(object)
                    };
                    for coin in &gas {
                        let address = format!("0x{}", hex::encode(coin.id));
                        // Fetch exact object metadata rather than assuming a coin is
                        // still owned because it was on a previous bounded page.
                        client
                            .validate_owned_sui_coin(
                                &address,
                                owner,
                                coin.version,
                                &coin.digest,
                                coin.balance,
                            )
                            .await?;
                    }
                    if let Some(draw) = &prepared.draw {
                        crate::send::sui::require_address_balance(
                            &client,
                            owner,
                            crate::api::sui_graphql::SUI_COIN_TYPE,
                            draw.gas,
                        )
                        .await?;
                    }
                    let expected = crate::send::sui::prepare_staking_data(
                        owner,
                        (request.action == StakingAction::Stake).then_some(target),
                        if request.action == StakingAction::Stake {
                            amount
                        } else {
                            0
                        },
                        object.as_ref().map(|o| (target, o)),
                        Chain::Sui.sui_staking_gas_budget()?,
                        client.fetch_reference_gas_price().await?,
                        &gas,
                        prepared.last_epoch,
                        prepared.draw,
                    )?;
                    if expected.bytes != prepared.bytes
                        || prepared.gas_budget != Chain::Sui.sui_staking_gas_budget()?
                    {
                        return Err(SpectraBridgeError::invalid(
                            "Sui staking object, amount or gas changed; review again",
                        ));
                    }
                    client.simulate(&prepared.bytes).await?;
                }
                PreparedPayload::Aptos(prepared) if chain == Chain::Aptos => {
                    let client = AptosClient::new(endpoints);
                    let amount = u64::try_from(amount).map_err(SpectraBridgeError::invalid)?;
                    validate_aptos_position(&client, owner, target, request.action, amount).await?;
                    let (sequence, price, gas, expiry) = (
                        prepared.sequence,
                        prepared.gas_price,
                        prepared.max_gas,
                        prepared.expiration,
                    );
                    if client.fetch_account_info(owner).await?.0 != sequence
                        || expiry <= crate::store::now_unix() as u64
                    {
                        return Err(SpectraBridgeError::invalid(
                            "Aptos staking sequence or expiration changed",
                        ));
                    }
                    let expected = crate::send::aptos::prepare_delegation(
                        owner,
                        target,
                        amount,
                        sequence,
                        price,
                        gas,
                        expiry,
                        chain.aptos_chain_id()?,
                        request.action,
                    )?;
                    if expected.message != prepared.message {
                        return Err(SpectraBridgeError::invalid(
                            "Aptos staking data differs from reviewed intent",
                        ));
                    }
                    let (_, moved) = client
                        .simulate_staking(
                            &prepared.simulation(
                                prepared.staking_public_key.as_ref().ok_or_else(|| {
                                    SpectraBridgeError::invalid("Missing Aptos simulation key")
                                })?,
                            )?,
                            crate::send::aptos::delegation_function(request.action)?,
                            gas,
                        )
                        .await?;
                    delegation_moves_the_amount(chain, request.action, amount, moved)?;
                    require_balance(
                        u128::from(client.fetch_balance(owner).await?.octas),
                        if request.action == StakingAction::Stake {
                            u128::from(amount)
                        } else {
                            0
                        },
                        u128::from(price)
                            .checked_mul(u128::from(gas))
                            .ok_or_else(|| SpectraBridgeError::invalid("Aptos gas overflow"))?,
                    )?;
                }
                PreparedPayload::NearFunctionCall(prepared) if chain == Chain::Near => {
                    let client = NearClient::new(endpoints);
                    validate_near_position(&client, owner, target, request.action, amount).await?;
                    let nonce = client
                        .fetch_full_access_key_nonce(
                            owner,
                            &bs58::encode(prepared.public_key).into_string(),
                        )
                        .await?
                        .checked_add(1)
                        .ok_or_else(|| SpectraBridgeError::invalid("NEAR nonce overflow"))?;
                    let (method, args, deposit) = near_staking_call(request.action, amount)?;
                    let expected = crate::send::near::PreparedNearFunctionCall::prepare(
                        owner,
                        prepared.public_key,
                        nonce,
                        target,
                        method,
                        args,
                        Chain::Near.near_staking_gas_limit()?,
                        deposit,
                        prepared.block_hash,
                    );
                    if expected.message != prepared.message {
                        return Err(SpectraBridgeError::invalid(
                            "NEAR staking intent or nonce changed; review again",
                        ));
                    }
                    let fee = client
                        .function_call_fee_budget(
                            owner,
                            target,
                            &prepared.method,
                            prepared.args.len(),
                            prepared.gas,
                        )
                        .await?;
                    if fee > prepared.fee_budget {
                        return Err(SpectraBridgeError::invalid(
                            "NEAR fee exceeds reviewed budget",
                        ));
                    }
                    require_balance(client.fetch_spendable_balance(owner).await?, deposit, fee)?;
                }
                _ => {
                    return Err(SpectraBridgeError::invalid(
                        "Staking protocol differs from reviewed network",
                    ));
                }
            }
            Ok(())
        })
        .await
    }
}

/// A stake account as the stake program would treat it now, from its own
/// state and the cluster's: no simulation, whose fee payer's balance would
/// decide whether the position can be read at all. Every lamport the owner
/// can withdraw, now or later, is in one of the three amounts, but for the
/// rent, which leaves with the last of the rest.
fn solana_position(
    account: crate::api::solana_json_rpc::SolanaStakeAccount,
    owner: &str,
    clock: &crate::api::solana_json_rpc::StakeClock,
) -> StakingPosition {
    let delegated = account.deactivation_epoch == Some(u64::MAX);
    let staked = account.staked(clock);
    let releasable = if account.withdrawer == owner {
        account.releasable(clock)
    } else {
        0
    };
    // A lockup keeps back what the stake program would otherwise release.
    let (withdrawable, locked) = if account.locked(clock) {
        (0, releasable)
    } else {
        (releasable, 0)
    };
    let mut actions = Vec::new();
    if delegated && account.staker == owner {
        actions.push(StakingAction::Unstake);
    }
    if withdrawable > 0 {
        actions.push(StakingAction::Withdraw);
    }
    StakingPosition {
        id: account.address,
        owner: owner.into(),
        validator_identifier: account.vote.unwrap_or_default(),
        vote_delegate_identifier: None,
        status: if withdrawable > 0 && staked == 0 {
            StakingPositionStatus::Withdrawable
        } else if staked == 0 && locked == 0 {
            StakingPositionStatus::Inactive
        } else if !delegated {
            StakingPositionStatus::Unbonding
        } else if account.activation_epoch.is_some_and(|v| v >= clock.epoch) {
            StakingPositionStatus::Activating
        } else {
            StakingPositionStatus::Active
        },
        staked_amount_smallest_unit: if delegated { staked } else { 0 }.to_string(),
        unstakable_amount_smallest_unit: None,
        unbonding_amount_smallest_unit: if delegated { 0 } else { staked }
            .saturating_add(locked)
            .to_string(),
        withdrawable_amount_smallest_unit: withdrawable.to_string(),
        claimable_rewards_smallest_unit: None,
        pending_rewards_smallest_unit: None,
        rewards_unlock_time_unix: None,
        unlock_epoch: (account.lockup_epoch > 0).then_some(account.lockup_epoch),
        unlock_time_unix: u64::try_from(account.lockup_time).ok().filter(|v| *v > 0),
        available_actions: actions,
    }
}

async fn validate_sol_position(
    client: &SolanaClient,
    owner: &str,
    target: &str,
    action: StakingAction,
    amount: u64,
) -> Result<(), SpectraBridgeError> {
    let account = client.fetch_stake_account(target).await?;
    if action == StakingAction::Unstake {
        if account.staker != owner
            || account.deactivation_epoch != Some(u64::MAX)
            || amount != account.delegated
        {
            return Err(SpectraBridgeError::invalid(
                "Solana unstake needs the stake authority and the complete delegated amount",
            ));
        }
    } else if account.withdrawer != owner
        || (amount != account.lamports
            && amount
                > account
                    .lamports
                    .saturating_sub(client.fetch_stake_rent().await?))
    {
        return Err(SpectraBridgeError::invalid(
            "Solana withdrawal authority or amount is invalid",
        ));
    }
    Ok(())
}
async fn validate_sui_position(
    client: &SuiClient,
    owner: &str,
    target: &str,
    amount: u64,
) -> Result<crate::api::sui_graphql::SuiStakedObject, SpectraBridgeError> {
    let object = client.fetch_staked_object(target, owner).await?;
    if object.principal != amount {
        return Err(SpectraBridgeError::invalid(
            "Sui unstake returns the complete StakedSui object; review its exact principal",
        ));
    }
    Ok(object)
}
async fn validate_aptos_position(
    client: &AptosClient,
    owner: &str,
    target: &str,
    action: StakingAction,
    amount: u64,
) -> Result<(), SpectraBridgeError> {
    let pool = client
        .fetch_delegation(target, owner)
        .await?
        .ok_or_else(|| SpectraBridgeError::invalid("Aptos target is not a delegation pool"))?;
    let minimum = Chain::Aptos.aptos_delegation_minimum()?;
    if action == StakingAction::Stake {
        let fee = client.fetch_add_stake_fee(target, amount).await?;
        if pool
            .active
            .checked_add(amount - fee)
            .is_none_or(|v| v < minimum)
        {
            return Err(SpectraBridgeError::invalid(
                "Aptos delegated shares would fall below the protocol minimum after add-stake fee",
            ));
        }
    }
    match action {
        StakingAction::Stake if !pool.allowlisted => Err(SpectraBridgeError::invalid(
            "Delegator is not allowed by this Aptos pool",
        )),
        StakingAction::Unstake if amount > pool.active => Err(SpectraBridgeError::invalid(
            "Aptos unlock exceeds owned active stake",
        )),
        StakingAction::Withdraw if amount > pool.withdrawable => Err(SpectraBridgeError::invalid(
            "Aptos stake is still locked or withdrawal exceeds owned stake",
        )),
        _ => Ok(()),
    }
}
async fn validate_near_position(
    client: &NearClient,
    owner: &str,
    target: &str,
    action: StakingAction,
    amount: u128,
) -> Result<(), SpectraBridgeError> {
    let pool = client
        .fetch_staking_pool(Chain::Near, target, owner)
        .await?;
    let active = pool
        .account
        .staked_balance
        .parse::<u128>()
        .map_err(SpectraBridgeError::invalid)?;
    let unstaked = pool
        .account
        .unstaked_balance
        .parse::<u128>()
        .map_err(SpectraBridgeError::invalid)?;
    match action {
        StakingAction::Stake if !pool.approved => Err(SpectraBridgeError::invalid(
            "NEAR staking pool is not in the protocol whitelist",
        )),
        StakingAction::Stake if pool.paused => {
            Err(SpectraBridgeError::invalid("NEAR staking pool is paused"))
        }
        StakingAction::Unstake if amount > active => Err(SpectraBridgeError::invalid(
            "NEAR unstake exceeds owned stake",
        )),
        StakingAction::Withdraw if !pool.account.can_withdraw || amount > unstaked => Err(
            SpectraBridgeError::invalid("NEAR withdrawal is not available for this owned position"),
        ),
        _ => Ok(()),
    }
}

#[cfg(test)]
#[path = "tests/staking_protocols.rs"]
mod tests;
