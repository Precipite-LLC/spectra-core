//! Staking on Solana, Sui, Aptos and NEAR against a node that answers as
//! each network does: which positions a wallet owns, what a build refuses
//! before anything is stored, and what signing reads again.

use super::*;
use crate::api::endpoint::EndpointApi;
use crate::api::sui_graphql::node as graphql;
use crate::derivation::setup::WalletSetupMethod;
use crate::send::keys::Ed25519Seed;
use crate::send::stages::SendStage;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::sync::Mutex;
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

const STAKE_PROGRAM: &str = "Stake11111111111111111111111111111111111111";

/// What the node holds. Each test changes one fact.
#[derive(Clone)]
struct Node {
    chain: Chain,
    owner: String,
    balance: u128,
    /// Solana's fee for a message, in lamports.
    fee: u64,
    /// Aptos' gas unit price in octas, NEAR's in yoctoNEAR.
    gas_price: u128,
    /// The stake's authority (Solana), the objects' owner (Sui) or the
    /// signing key's permission (NEAR) is another account's.
    foreign: bool,
    simulation: bool,
    unlocked: bool,
    /// Lamports in the stake account beyond its delegation and the
    /// 2,282,880 its `Meta` calls its rent.
    surplus: u64,
    /// What Solana asks of 200 bytes today.
    rent: u64,
    /// The deactivated Solana stake is half of all that deactivates, and the
    /// network has released 9% of it so far.
    cooling: bool,
    /// The Solana stake's lockup ends then; the cluster is at 1,000.
    lockup_time: i64,
    /// The node cannot run a Solana simulation at all.
    simulation_unavailable: bool,
    /// What an Aptos delegation pool moves of the amount asked for.
    moved: fn(u64) -> u64,
    /// The gas units an Aptos simulation reports it used.
    gas_used: u64,
    /// NEAR's protocol charges twice for a function call's execution.
    fee_schedule_doubled: bool,
    /// MIST in the Sui owner's address balance, beside its coin object.
    address_balance: u128,
}

fn b58(byte: u8) -> String {
    bs58::encode([byte; 32]).into_string()
}

fn target(chain: Chain) -> String {
    match chain {
        Chain::Solana => b58(0x22),
        Chain::Near => "validator.poolv1.near".into(),
        _ => format!("0x{}", "22".repeat(32)),
    }
}

fn position(chain: Chain) -> String {
    match chain {
        Chain::Solana => b58(0x44),
        Chain::Sui => format!("0x{}", "44".repeat(32)),
        _ => target(chain),
    }
}

fn solana(node: &Node, method: &str, params: &Value) -> Value {
    let authority = if node.foreign {
        target(Chain::Solana)
    } else {
        node.owner.clone()
    };
    let deactivation = if node.unlocked {
        "9".to_string()
    } else {
        u64::MAX.to_string()
    };
    let lamports = 2_002_282_880 + node.surplus;
    let stake = json!({"lamports": lamports, "owner": STAKE_PROGRAM,
        "data": {"parsed": {"type": "delegated", "info": {
            "meta": {"rentExemptReserve": "2282880",
                "authorized": {"staker": authority, "withdrawer": authority},
                "lockup": {"epoch": 0, "unixTimestamp": node.lockup_time}},
            "stake": {"delegation": {"voter": target(Chain::Solana), "stake": "2000000000",
                "activationEpoch": "8", "deactivationEpoch": deactivation}}}}}});
    match method {
        "getGenesisHash" => json!(Chain::Solana.solana_genesis_hash().unwrap()),
        "getLatestBlockhash" => {
            json!({"context": {"slot": 1},
                "value": {"blockhash": b58(0x33), "lastValidBlockHeight": 1000}})
        }
        "isBlockhashValid" => json!({"value": true}),
        // Of the 2 SOL deactivated in epoch 9, epoch 10 may release 9% of the
        // cluster's effective stake.
        "getMultipleAccounts" => json!({"value": [
            {"data": {"parsed": {"type": "clock", "info": {"epoch": 10, "unixTimestamp": 1_000}}}},
            {"data": {"parsed": {"type": "stakeHistory", "info": [{"epoch": 9, "stakeHistory": {
                "effective": if node.cooling { 4_000_000_000u64 } else { 200_000_000_000 },
                "activating": 0,
                "deactivating": if node.cooling { 4_000_000_000u64 } else { 2_000_000_000 }}}]}}}]}),
        "getVoteAccounts" => json!({"current": [{"votePubkey": target(Chain::Solana),
            "commission": 5, "activatedStake": 2_000_000_000u64}], "delinquent": []}),
        "getStakeMinimumDelegation" => json!({"value": 1_000_000_000u64}),
        // A stake account's 200 bytes, and an empty account's none.
        "getMinimumBalanceForRentExemption" => match params[0].as_u64() {
            Some(200) => json!(node.rent),
            Some(0) => json!(890_880),
            other => panic!("unexpected Solana account size {other:?}"),
        },
        "getBalance" => json!({"value": node.balance}),
        "getFeeForMessage" => json!({"value": node.fee}),
        "simulateTransaction" => {
            if node.simulation_unavailable {
                return json!({"value": {"err": "InsufficientFundsForFee"}});
            }
            let raw = STANDARD.decode(params[0].as_str().unwrap()).unwrap();
            // A Withdraw (instruction 4) ends the message with its lamports.
            let (rest, amount) = raw.split_at(raw.len() - 8);
            let withdrawn = if rest.ends_with(&4u32.to_le_bytes()) {
                u64::from_le_bytes(amount.try_into().unwrap())
            } else {
                0
            };
            let staked = if node.unlocked { 0 } else { 2_000_000_000 };
            let allowed = node.simulation
                && (withdrawn == 0
                    || (node.unlocked && withdrawn == lamports)
                    || withdrawn + node.rent + staked <= lamports);
            json!({"value": {"err": if allowed {
                Value::Null
            } else {
                json!({"InstructionError": [0, "Custom"]})
            }}})
        }
        "getProgramAccounts" => json!([{"pubkey": position(Chain::Solana), "account": stake}]),
        "getAccountInfo" => json!({"value": stake}),
        other => panic!("unexpected Solana call {other}"),
    }
}

fn sui(node: &Node, operation: &str, variables: &Value) -> Value {
    let owner = if node.foreign {
        target(Chain::Sui)
    } else {
        node.owner.clone()
    };
    let pool = format!("0x{}", "99".repeat(32));
    let coin = || {
        graphql::coin(
            &format!("0x{}", "33".repeat(32)),
            7,
            "0x2::sui::SUI",
            u64::try_from(node.balance).unwrap(),
        )
    };
    let stake = || graphql::staked(&position(Chain::Sui), 8, &pool, 8, 2_000_000_000);
    match operation {
        "Chain" => graphql::chain(Chain::Sui),
        "Epoch" => graphql::epoch(10, 1000),
        "Validators" => graphql::validators(&[(&target(Chain::Sui), &pool)]),
        "Table" if variables["table"] == graphql::rates_of(&pool) => {
            graphql::rates(variables, &[(8, 1_000, 1_000), (10, 1_100, 1_000)])
        }
        "Objects" => match variables["type"].as_str().unwrap() {
            "0x3::staking_pool::StakedSui" => graphql::objects(&owner, vec![stake()]),
            "0x2::coin::Coin<0x2::sui::SUI>" => graphql::objects(&owner, vec![coin()]),
            other => panic!("unexpected Sui objects {other}"),
        },
        "Balance" => graphql::balance(node.balance, node.address_balance),
        "Object" if variables["id"] == "0x5" => graphql::system_state(),
        "Object" => {
            let id = variables["id"].as_str().unwrap();
            if id == position(Chain::Sui) {
                graphql::owned(stake(), &owner)
            } else {
                assert_eq!(id, coin()["address"], "{variables}");
                graphql::owned(coin(), &owner)
            }
        }
        "Simulate" => graphql::simulated(node.simulation, [1_000_000, 2_000_000, 0]),
        other => panic!("unexpected Sui operation {other}"),
    }
}

fn aptos(node: &Node, request: &Request, body: &Value) -> Value {
    if let Some(variables) = body.get("variables") {
        // The indexer, whose one page of pools follows the empty cursor.
        let rows = if variables["after"] == "" {
            json!([{"pool_address": target(Chain::Aptos)}])
        } else {
            json!([])
        };
        return json!({"data": {"ledger_infos": [{"chain_id": 1}],
            "current_delegator_balances": rows}});
    }
    let path = request.url.path();
    match (request.method.as_str(), path) {
        ("GET", "/") => json!({"chain_id": 1, "ledger_version": "100",
            "ledger_timestamp": "1800000000000000"}),
        ("GET", "/estimate_gas_price") => json!({"gas_estimate": node.gas_price}),
        ("GET", path) if path.contains("/resource/") => {
            json!({"data": {"locked_until_secs": "1900000000"}})
        }
        ("GET", path) if path.starts_with("/accounts/") => json!({"sequence_number": "7"}),
        ("POST", "/view") => {
            let function = body["function"]
                .as_str()
                .unwrap()
                .rsplit("::")
                .next()
                .unwrap();
            match function {
                "delegation_pool_exists" => json!([true]),
                "get_stake" => json!(["2000000000", "1000000000", "0"]),
                "get_pending_withdrawal" => json!([node.unlocked, "1000000000"]),
                "operator_commission_percentage" => json!(["500"]),
                "delegator_allowlisted" => json!([true]),
                "get_add_stake_fee" => json!(["1000000"]),
                "balance" => json!([node.balance.to_string()]),
                other => panic!("unexpected Aptos view {other}"),
            }
        }
        ("POST", "/transactions/simulate") => {
            assert_eq!(request.url.query(), None, "no estimate replaces its terms");
            let simulated = crate::send::aptos::decode(&request.body);
            match simulated.fee_payer {
                Some(payer) => assert_eq!(payer, [0; 32], "nobody pays a measuring simulation"),
                None => {
                    let (_, signature) = simulated.authenticator.as_ref().unwrap();
                    assert_eq!(signature, &[0; 64], "a simulation carries no signature");
                }
            }
            let (event, field) = match simulated.function.rsplit("::").next().unwrap() {
                "add_stake" => ("AddStake", "amount_added"),
                "unlock" => ("UnlockStake", "amount_unlocked"),
                _ => ("WithdrawStake", "amount_withdrawn"),
            };
            let asked = u64::from_le_bytes(simulated.arguments[1].clone().try_into().unwrap());
            let moved = (node.moved)(asked);
            json!([{"success": node.simulation,
                "vm_status": if node.simulation { "Executed" } else { "ABORT" },
                "gas_used": node.gas_used.to_string(),
                "max_gas_amount": simulated.max_gas.to_string(),
                // Another module's event of the same name says nothing.
                "events": [{"type": format!("0xbad::delegation_pool::{event}"),
                    "data": {field: "1"}},
                    {"type": format!("0x1::delegation_pool::{event}"),
                    "data": {field: moved.to_string()}}]}])
        }
        other => panic!("unexpected Aptos request {other:?}"),
    }
}

fn near(node: &Node, method: &str, params: &Value) -> Value {
    match method {
        "status" => json!({"chain_id": "mainnet"}),
        "block" if params["finality"] == "optimistic" => {
            json!({"header": {"hash": b58(0x66), "height": 10_001}})
        }
        "block" => json!({"header": {"hash": b58(0x33), "height": 10_000}}),
        "gas_price" => json!({"gas_price": node.gas_price.to_string()}),
        "EXPERIMENTAL_protocol_config" => {
            let mut config: Value = serde_json::from_str(include_str!(
                "../../../tests/fixtures/near-staking-fee-protocol86.json"
            ))
            .unwrap();
            config["transaction_validity_period"] = json!(86_400);
            config["runtime_config"]["storage_amount_per_byte"] = json!("10000000000000000000");
            if node.fee_schedule_doubled {
                let execution = &mut config["runtime_config"]["transaction_costs"]["action_creation_config"]
                    ["function_call_cost"]["execution"];
                *execution = json!(execution.as_u64().unwrap() * 2);
            }
            config
        }
        "query" => match params["request_type"].as_str().unwrap() {
            "view_access_key" => json!({"nonce": 7, "permission": if node.foreign {
                json!({"FunctionCall": {}})
            } else {
                json!("FullAccess")
            }}),
            "view_account" => json!({"amount": node.balance.to_string(), "storage_usage": 1000,
                "locked": "0"}),
            "call_function" => {
                let value = match params["method_name"].as_str().unwrap() {
                    "is_whitelisted" => json!(true),
                    "get_owner_id" => json!("operator.near"),
                    "get_account" => json!({"account_id": node.owner,
                        "staked_balance": (2 * 10u128.pow(24)).to_string(),
                        "unstaked_balance": 10u128.pow(24).to_string(),
                        "can_withdraw": node.unlocked}),
                    "get_reward_fee_fraction" => json!({"numerator": 5, "denominator": 100}),
                    "is_staking_paused" => json!(false),
                    other => panic!("unexpected NEAR view {other}"),
                };
                json!({"result": serde_json::to_vec(&value).unwrap(), "block_height": 100,
                    "logs": []})
            }
            other => panic!("unexpected NEAR query {other}"),
        },
        other => panic!("unexpected NEAR call {other}"),
    }
}

/// A wallet restored from the shared phrase on `chain`, and a node that is
/// that network's only endpoint for every API its staking reads.
struct Staking {
    _server: MockServer,
    node: Arc<Mutex<Node>>,
    service: crate::service::loopback_service::OpenService,
    chain: Chain,
    wallet: String,
}

impl Staking {
    async fn new(chain: Chain) -> Self {
        let service = crate::service::loopback_service::open().await;
        let wallet = service
            .import(crate::derivation::setup::tests::fixture(
                chain,
                WalletSetupMethod::ImportPhrase,
            ))
            .await;
        let owner = service.address(&wallet, chain).await;
        let node = Arc::new(Mutex::new(Node {
            chain,
            owner,
            balance: 100 * 10u128.pow(u32::from(chain.native_decimals())),
            fee: 5_000,
            gas_price: if chain == Chain::Aptos {
                100
            } else {
                100_000_000
            },
            foreign: false,
            simulation: true,
            unlocked: false,
            surplus: 0,
            rent: 2_282_880,
            cooling: false,
            lockup_time: 0,
            simulation_unavailable: false,
            moved: |asked| asked,
            gas_used: 10_000,
            fee_schedule_doubled: false,
            address_balance: 0,
        }));
        let server = MockServer::start().await;
        let answers = node.clone();
        Mock::given(any())
            .respond_with(move |request: &Request| {
                let node = answers.lock().unwrap();
                let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
                if node.chain == Chain::Near && request.url.path().starts_with("/v1/account/") {
                    // fastnear's index of the pools an account staked with.
                    return ResponseTemplate::new(200).set_body_json(json!({
                        "account_id": node.owner, "pools": [{"pool_id": target(Chain::Near)}]}));
                }
                if node.chain == Chain::Aptos {
                    return ResponseTemplate::new(200).set_body_json(aptos(&node, request, &body));
                }
                if node.chain == Chain::Sui {
                    let (operation, variables) = graphql::operation(request);
                    return graphql::respond(sui(&node, &operation, &variables));
                }
                let method = body["method"].as_str().unwrap();
                let params = &body["params"];
                let result = match node.chain {
                    Chain::Solana => solana(&node, method, params),
                    _ => near(&node, method, params),
                };
                ResponseTemplate::new(200)
                    .set_body_json(json!({"jsonrpc": "2.0", "id": body["id"], "result": result}))
            })
            .mount(&server)
            .await;
        use EndpointCapability::*;
        let apis: &[(EndpointApi, &[EndpointCapability])] = match chain {
            Chain::Solana => &[(
                EndpointApi::SolanaJsonRpc,
                &[Staking, Balance, Fee, Verification, Broadcast],
            )],
            Chain::Sui => &[(
                EndpointApi::SuiGraphql,
                &[Staking, Balance, Fee, Verification, Broadcast],
            )],
            Chain::Aptos => &[
                (
                    EndpointApi::AptosRest,
                    &[Staking, Balance, Fee, Verification, Broadcast],
                ),
                (EndpointApi::AptosIndexer, &[History]),
            ],
            _ => &[
                (
                    EndpointApi::NearJsonRpc,
                    &[Staking, Balance, Fee, Verification, Broadcast],
                ),
                (EndpointApi::Fastnear, &[Staking]),
            ],
        };
        for (api, capabilities) in apis {
            service
                .use_endpoint(chain, *api, capabilities, &server.uri())
                .await;
        }
        Self {
            _server: server,
            node,
            service,
            chain,
            wallet,
        }
    }

    fn set(&self, change: impl FnOnce(&mut Node)) {
        change(&mut self.node.lock().unwrap());
    }

    fn owner(&self) -> String {
        self.node.lock().unwrap().owner.clone()
    }

    async fn positions(
        &self,
        targets: Vec<String>,
    ) -> Result<Vec<crate::staking::StakingPosition>, SpectraBridgeError> {
        self.service
            .fetch_staking_positions(self.wallet.clone(), self.chain, targets, None)
            .await
    }

    fn request(&self, action: StakingAction, amount: &str) -> StakingRequest {
        let stake = action == StakingAction::Stake;
        StakingRequest {
            wallet_id: self.wallet.clone(),
            chain_id: self.chain,
            action,
            validator_id: stake.then(|| target(self.chain)),
            position_id: (!stake).then(|| position(self.chain)),
            amount: Some(amount.into()),
            lockup_seconds: None,
            registration_wallet_id: None,
        }
    }

    async fn build(
        &self,
        action: StakingAction,
        amount: &str,
    ) -> Result<crate::send::stages::SendArtifact, SpectraBridgeError> {
        self.service
            .build_staking(self.request(action, amount), None)
            .await
    }

    /// `build` refused with `words`, and nothing stored.
    async fn refused(&self, action: StakingAction, amount: &str, words: &str) {
        let error = self.build(action, amount).await.unwrap_err().to_string();
        assert!(error.contains(words), "{:?}: {error}", self.chain);
        assert!(self.service.list_sends().await.unwrap().is_empty());
    }

    async fn sign(
        &self,
        artifact: &crate::send::stages::SendArtifact,
    ) -> Result<crate::send::stages::SendArtifact, SpectraBridgeError> {
        self.service
            .sign_send(
                artifact.id.clone(),
                artifact.review_digest.clone(),
                None,
                None,
            )
            .await
    }

    /// Signing `artifact` refused with `words`, and it is still unsigned.
    async fn sign_refused(&self, artifact: &crate::send::stages::SendArtifact, words: &str) {
        let error = self.sign(artifact).await.unwrap_err().to_string();
        assert!(error.contains(words), "{:?}: {error}", self.chain);
        let stored = self
            .service
            .inspect_send(artifact.id.clone())
            .await
            .unwrap();
        assert_eq!(stored.stage, SendStage::Prepared);
        assert!(stored.signed_payload.is_none());
    }
}

fn json_of(positions: &[crate::staking::StakingPosition]) -> Value {
    serde_json::to_value(positions).unwrap()
}

/// The positions a wallet owns are found without naming them: by stake
/// account on Solana, by object on Sui, through the Aptos indexer and
/// fastnear. Naming the pool finds the same one, owned by the wallet.
#[tokio::test]
async fn owned_positions_are_discovered_and_naming_their_pool_finds_the_same() {
    for chain in [Chain::Solana, Chain::Sui, Chain::Aptos, Chain::Near] {
        let staking = Staking::new(chain).await;
        let discovered = staking.positions(vec![]).await.unwrap();
        assert_eq!(discovered.len(), 1, "{chain:?}");
        assert_eq!(discovered[0].id, position(chain));
        assert_eq!(discovered[0].owner, staking.owner());
        let named = staking.positions(vec![position(chain)]).await.unwrap();
        assert_eq!(json_of(&named), json_of(&discovered), "{chain:?}");
        if chain == Chain::Sui {
            // Earning since epoch 8, with its validator still active: its
            // pool is worth a tenth more now, paid once it is withdrawn.
            assert_eq!(
                discovered[0].status,
                crate::staking::StakingPositionStatus::Active
            );
            assert_eq!(discovered[0].validator_identifier, target(Chain::Sui));
            assert_eq!(discovered[0].claimable_rewards_smallest_unit, None);
            assert_eq!(
                discovered[0].pending_rewards_smallest_unit.as_deref(),
                Some("200000000")
            );
        }
    }
}

/// Lamports a Solana stake account holds beyond its delegation and rent
/// can leave while the stake stays active.
#[tokio::test]
async fn a_solana_stakes_surplus_is_withdrawable_while_it_stays_active() {
    let staking = Staking::new(Chain::Solana).await;
    staking.set(|node| node.surplus = 1_000_000_000);
    let [position] = <[_; 1]>::try_from(staking.positions(vec![]).await.unwrap()).unwrap();
    assert_eq!(
        position.status,
        crate::staking::StakingPositionStatus::Active
    );
    assert_eq!(position.staked_amount_smallest_unit, "2000000000");
    assert_eq!(position.withdrawable_amount_smallest_unit, "1000000000");
    assert_eq!(
        position.available_actions,
        [StakingAction::Unstake, StakingAction::Withdraw]
    );
}

/// A position is read from the stake account and the cluster, not from a
/// simulation: a node that cannot run one, as when the payer is short of its
/// fee, changes nothing.
#[tokio::test]
async fn a_solana_position_is_read_whatever_its_payer_holds() {
    let staking = Staking::new(Chain::Solana).await;
    for unlocked in [false, true] {
        staking.set(|node| node.unlocked = unlocked);
        let read = json_of(&staking.positions(vec![]).await.unwrap());
        staking.set(|node| {
            node.balance = 0;
            node.simulation_unavailable = true;
        });
        assert_eq!(json_of(&staking.positions(vec![]).await.unwrap()), read);
        staking.set(|node| node.simulation_unavailable = false);
    }
}

/// The stake program holds back today's rent, whatever the account's `Meta`
/// says: what an account made at a higher one holds beyond it is
/// withdrawable while the stake stays active, and leaves with the rest once
/// the stake is inactive. Where the two agree there is nothing beyond it.
#[tokio::test]
async fn a_solana_stake_keeps_the_rent_the_network_asks_today() {
    use crate::staking::StakingPositionStatus::{Active, Withdrawable};
    for (rent, beyond, partial) in [(844_600, "1438280", "2.00143828"), (2_282_880, "0", "2")] {
        let staking = Staking::new(Chain::Solana).await;
        staking.set(|node| node.rent = rent);
        let [active] = <[_; 1]>::try_from(staking.positions(vec![]).await.unwrap()).unwrap();
        assert_eq!(active.status, Active);
        assert_eq!(active.staked_amount_smallest_unit, "2000000000");
        assert_eq!(active.unbonding_amount_smallest_unit, "0");
        assert_eq!(active.withdrawable_amount_smallest_unit, beyond);

        staking.set(|node| node.unlocked = true);
        let [inactive] = <[_; 1]>::try_from(staking.positions(vec![]).await.unwrap()).unwrap();
        assert_eq!(inactive.status, Withdrawable);
        assert_eq!(inactive.staked_amount_smallest_unit, "0");
        assert_eq!(inactive.unbonding_amount_smallest_unit, "0");
        assert_eq!(inactive.withdrawable_amount_smallest_unit, "2002282880");
        // The whole account, and all but its rent; not into its rent.
        for amount in ["2.00228288", partial] {
            staking
                .build(StakingAction::Withdraw, amount)
                .await
                .unwrap();
        }
        let staking = Staking::new(Chain::Solana).await;
        staking.set(|node| {
            node.rent = rent;
            node.unlocked = true;
        });
        staking
            .refused(
                StakingAction::Withdraw,
                &format!(
                    "{partial}{}",
                    if beyond == "0" { ".000000001" } else { "1" }
                ),
                "Solana withdrawal authority or amount is invalid",
            )
            .await;
    }
}

/// A deactivated stake cools down over epochs: what still counts is
/// unbonding, what does not is withdrawable at once, and a lockup keeps both
/// back until it ends.
#[tokio::test]
async fn a_cooling_solana_stake_is_split_between_unbonding_and_withdrawable() {
    use crate::staking::StakingPositionStatus::Unbonding;
    let staking = Staking::new(Chain::Solana).await;
    staking.set(|node| {
        node.unlocked = true;
        node.cooling = true;
        node.rent = 844_600;
    });
    for (lockup_time, unbonding, withdrawable, actions) in [
        // 2 of the 4 SOL deactivating, of which 0.36 have cooled down.
        (
            1_000,
            "1820000000",
            "181438280",
            vec![StakingAction::Withdraw],
        ),
        (1_001, "2001438280", "0", vec![]),
    ] {
        staking.set(|node| node.lockup_time = lockup_time);
        let [position] = <[_; 1]>::try_from(staking.positions(vec![]).await.unwrap()).unwrap();
        assert_eq!(position.status, Unbonding);
        assert_eq!(position.staked_amount_smallest_unit, "0");
        assert_eq!(position.unbonding_amount_smallest_unit, unbonding);
        assert_eq!(position.withdrawable_amount_smallest_unit, withdrawable);
        assert_eq!(position.available_actions, actions);
    }
}

/// A stake the balance cannot cover with its fee is refused, and nothing
/// is stored.
#[tokio::test]
async fn a_stake_the_balance_cannot_cover_is_refused() {
    for (chain, amount, words) in [
        (
            Chain::Solana,
            "2",
            "Insufficient native balance for staking and network fee",
        ),
        (Chain::Sui, "2", "Insufficient 0x2::sui::SUI balance"),
        (
            Chain::Aptos,
            "20",
            "Insufficient native balance for staking and network fee",
        ),
        (
            Chain::Near,
            "2",
            "Insufficient native balance for staking and network fee",
        ),
    ] {
        let staking = Staking::new(chain).await;
        staking.set(|node| node.balance = 0);
        staking.refused(StakingAction::Stake, amount, words).await;
    }
}

/// A Sui stake takes from the address balance what its coin object lacks of
/// the stake and the gas budget, and signs only while the balance still holds
/// that.
#[tokio::test]
async fn a_sui_stake_draws_on_the_address_balance() {
    let staking = Staking::new(Chain::Sui).await;
    staking.set(|node| {
        node.balance = 1_000_000_000;
        node.address_balance = 2_000_000_000;
    });
    let built = staking.build(StakingAction::Stake, "2").await.unwrap();
    let prepared = staking.service.prepared_json(&built).await;
    let drawn = &prepared["Sui"]["draw"]["gas"];
    let budget = prepared["Sui"]["gas_budget"].as_u64().unwrap();
    assert_eq!(drawn.as_u64().unwrap(), 1_000_000_000 + budget);
    staking.set(|node| node.address_balance = 1_000_000_000);
    staking
        .sign_refused(&built, "Insufficient 0x2::sui::SUI balance")
        .await;
    staking.set(|node| node.address_balance = 2_000_000_000);
    staking.sign(&built).await.unwrap();
}

/// What a Solana staking action leaves its payer, after the fee and after
/// the whole transaction, is nothing or at least an empty account's
/// rent-exempt minimum, read before the simulation, whose refusal would not
/// say why: a stake leaving a lamport, a deactivation whose fee leaves a
/// lamport, and a withdrawal to a payer the fee empties that returns less
/// than the minimum are refused, and nothing is stored. A stake that empties
/// the payer or leaves it the minimum, and a withdrawal that returns the
/// minimum, are built.
#[tokio::test]
async fn a_solana_staking_action_that_leaves_its_payer_below_rent_exemption_is_refused() {
    const FEE: u128 = 5_000;
    const KEPT: u128 = 890_880;
    // Two SOL, the stake account's rent and the fee.
    const STAKE: u128 = 2_000_000_000 + 2_282_880 + FEE;
    let staking = Staking::new(Chain::Solana).await;
    staking.set(|node| {
        node.balance = STAKE + 1;
        node.simulation = false;
    });
    staking
        .refused(
            StakingAction::Stake,
            "2",
            "Insufficient SOL to leave the 0.00089088 SOL the account must keep after this send (requires 2.00317876 SOL).",
        )
        .await;
    staking.set(|node| node.balance = FEE + 1);
    staking
        .refused(
            StakingAction::Unstake,
            "2",
            "Insufficient SOL to leave the 0.00089088 SOL the account must keep after this send (requires 0.00089588 SOL).",
        )
        .await;
    staking.set(|node| {
        node.balance = FEE;
        node.surplus = 500_000;
        node.simulation = true;
    });
    staking
        .refused(
            StakingAction::Withdraw,
            "0.0005",
            "Insufficient SOL to leave the 0.00089088 SOL the account must keep after this send (requires 0.00089588 SOL).",
        )
        .await;
    for balance in [STAKE, STAKE + KEPT] {
        staking.set(|node| node.balance = balance);
        staking.build(StakingAction::Stake, "2").await.unwrap();
    }
    let staking = Staking::new(Chain::Solana).await;
    staking.set(|node| {
        node.balance = FEE;
        node.surplus = 890_880;
    });
    staking
        .build(StakingAction::Withdraw, "0.00089088")
        .await
        .unwrap();
}

/// Solana's live minimum delegation and Sui's protocol minimum.
#[tokio::test]
async fn a_stake_below_the_networks_minimum_is_refused() {
    for (chain, words) in [
        (Chain::Solana, "Stake is below the live minimum delegation"),
        (Chain::Sui, "Sui stake is below the protocol minimum"),
    ] {
        let staking = Staking::new(chain).await;
        staking.refused(StakingAction::Stake, "0.5", words).await;
    }
}

/// A stake account whose authorities, or a stake object whose owner, is
/// another account's is no position of this wallet's.
#[tokio::test]
async fn a_position_under_another_accounts_authority_is_refused() {
    for (chain, words) in [
        (Chain::Solana, "account authority mismatch"),
        (Chain::Sui, "owner differs from wallet"),
    ] {
        let staking = Staking::new(chain).await;
        staking.set(|node| node.foreign = true);
        let error = staking
            .positions(vec![position(chain)])
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(words), "{chain:?}: {error}");
    }
}

/// Stake still locked is refused before anything is stored; the same
/// withdrawal once unlocked is built.
#[tokio::test]
async fn locked_stake_cannot_be_withdrawn() {
    for (chain, amount, words) in [
        (
            Chain::Solana,
            "2.00228288",
            "Solana staking simulation refused this authority, amount or unlock state",
        ),
        (
            Chain::Aptos,
            "10",
            "Aptos stake is still locked or withdrawal exceeds owned stake",
        ),
        (
            Chain::Near,
            "1",
            "NEAR withdrawal is not available for this owned position",
        ),
    ] {
        let staking = Staking::new(chain).await;
        staking
            .refused(StakingAction::Withdraw, amount, words)
            .await;
        staking.set(|node| node.unlocked = true);
        staking
            .build(StakingAction::Withdraw, amount)
            .await
            .unwrap();
    }
}

/// A delegation pool counts in shares, which cost an unlock or a withdrawal
/// of part of a balance an octa: it is built and signed all the same.
#[tokio::test]
async fn an_octa_lost_to_a_pools_shares_does_not_refuse_an_unlock() {
    for action in [StakingAction::Unstake, StakingAction::Withdraw] {
        let staking = Staking::new(Chain::Aptos).await;
        staking.set(|node| {
            node.unlocked = true;
            node.moved = |asked| asked - 1;
        });
        let built = staking.build(action, "10").await.unwrap();
        staking.sign(&built).await.unwrap();
    }
}

/// A simulation that would move another amount than the one reviewed is
/// refused with the amount the pool would move, at the build and at the
/// signature, and a stake that would add less by even an octa is refused.
#[tokio::test]
async fn an_aptos_delegation_that_would_move_another_amount_is_refused() {
    for (action, words) in [
        (
            StakingAction::Unstake,
            "This delegation pool would unlock 12.5 APT instead: it keeps nothing or at least 10 APT staked, and the same unlocking. Enter 12.5 APT to unlock that.",
        ),
        (
            StakingAction::Withdraw,
            "This delegation pool would withdraw 12.5 APT instead: it keeps nothing or at least 10 APT unlocking. Enter 12.5 APT to withdraw that.",
        ),
    ] {
        let staking = Staking::new(Chain::Aptos).await;
        staking.set(|node| {
            node.unlocked = true;
            node.moved = |_| 1_250_000_000;
        });
        staking.refused(action, "10", words).await;
        staking.set(|node| node.moved = |asked| asked);
        let built = staking.build(action, "10").await.unwrap();
        staking.set(|node| node.moved = |_| 1_250_000_000);
        staking.sign_refused(&built, words).await;
    }
    let staking = Staking::new(Chain::Aptos).await;
    staking.set(|node| node.moved = |asked| asked - 1);
    staking
        .refused(StakingAction::Stake, "20", "added another amount")
        .await;
}

/// An Aptos stake, unlock or withdrawal is signed for the gas a simulation
/// with nobody paying measures and half as much again, at the node's gas
/// unit price, and one whose half again is past 60,000 units is refused
/// rather than signed for less; a price above 10,000 octas is refused, and
/// so is an answer saying more gas was used than the simulation carried, and
/// nothing is stored. (One using more than 13,333 was signed for 20,000.)
#[tokio::test]
async fn an_aptos_staking_action_is_signed_for_its_measured_gas_within_the_ceilings() {
    for (action, amount) in [
        (StakingAction::Stake, "20"),
        (StakingAction::Unstake, "10"),
        (StakingAction::Withdraw, "10"),
    ] {
        for (used, signed) in [(10_000, 15_000), (19_000, 28_500), (40_000, 60_000)] {
            let staking = Staking::new(Chain::Aptos).await;
            staking.set(|node| {
                node.unlocked = true;
                node.gas_used = used;
            });
            let built = staking.build(action, amount).await.unwrap();
            let message = hex::decode(&built.signing_payload_hex).unwrap();
            let terms = crate::send::aptos::decode(&message[32..]);
            assert_eq!(
                (terms.max_gas, terms.gas_price),
                (signed, 100),
                "{action:?}"
            );
        }
        let staking = Staking::new(Chain::Aptos).await;
        staking.set(|node| {
            node.unlocked = true;
            node.gas_used = 40_001;
        });
        staking
            .refused(
                action,
                amount,
                "This transaction pays for up to 60001 gas units, above the 60000 Spectra signs for at most.",
            )
            .await;
        staking.set(|node| node.gas_used = 60_001);
        staking
            .refused(
                action,
                amount,
                "Aptos simulation: more gas used than the transaction carries",
            )
            .await;
        staking.set(|node| {
            node.gas_used = 10_000;
            node.gas_price = 10_001;
        });
        staking
            .refused(
                action,
                amount,
                "Aptos asks a gas unit price of 10001 octas, above the 10000 octas Spectra pays at most.",
            )
            .await;
    }
}

/// Signing reads the network again and refuses a reviewed stake whose fee
/// rose, whose gas coin changed hands, whose simulation now fails, or whose
/// key, gas price or fee schedule changed; once the network is as reviewed
/// it signs.
#[tokio::test]
async fn signing_refuses_a_stake_the_network_no_longer_allows_as_reviewed() {
    type Change = fn(&mut Node);
    let cases: [(Chain, &str, &[(Change, &str)]); 4] = [
        (
            Chain::Solana,
            "2",
            &[
                (
                    |node| node.fee = 10_000,
                    "Solana fee or rent exceeds reviewed amount",
                ),
                // The stake, its account's rent and the fee, and a lamport.
                (
                    |node| node.balance = 2_002_287_881,
                    "Insufficient SOL to leave the 0.00089088 SOL the account must keep",
                ),
            ],
        ),
        (
            Chain::Sui,
            "2",
            &[(
                |node| node.foreign = true,
                "Reviewed Sui gas object changed or is not owned by this wallet",
            )],
        ),
        (
            Chain::Aptos,
            "20",
            &[(
                |node| node.simulation = false,
                "Aptos staking simulation refused",
            )],
        ),
        (
            Chain::Near,
            "2",
            &[
                (
                    |node| node.foreign = true,
                    "NEAR requires the wallet's full-access key",
                ),
                (
                    |node| node.gas_price *= 2,
                    "NEAR fee exceeds reviewed budget",
                ),
                (
                    |node| node.fee_schedule_doubled = true,
                    "NEAR fee exceeds reviewed budget",
                ),
            ],
        ),
    ];
    for (chain, amount, changes) in cases {
        let staking = Staking::new(chain).await;
        let built = staking.build(StakingAction::Stake, amount).await.unwrap();
        for (change, words) in changes {
            let before = staking.node.lock().unwrap().clone();
            staking.set(change);
            staking.sign_refused(&built, words).await;
            staking.set(|node| *node = before);
        }
        let signed = staking.sign(&built).await.unwrap();
        assert_eq!(signed.stage, SendStage::Signed, "{chain:?}");
    }
}

fn fixtures() -> serde_json::Value {
    serde_json::from_str(include_str!(
        "../../../tests/fixtures/account-staking-vectors.json"
    ))
    .unwrap()
}
fn key() -> Ed25519Seed {
    Ed25519Seed::from_hex(&hex::encode([1u8; 32])).unwrap()
}

#[test]
fn solana_staking_matches_official_sdk_messages_signatures_and_derived_account() {
    for vector in fixtures()["solana"].as_array().unwrap() {
        let action = match vector["name"].as_str().unwrap() {
            "stake" => StakingAction::Stake,
            "unstake" => StakingAction::Unstake,
            _ => StakingAction::Withdraw,
        };
        let owner = vector["owner"].as_str().unwrap();
        let seed = vector["seed"].as_str().unwrap();
        assert_eq!(
            crate::send::solana::stake_account_address(owner, seed).unwrap(),
            vector["account"]
        );
        let prepared = crate::send::solana::prepare_staking_data(
            owner,
            vector[if action == StakingAction::Stake {
                "vote"
            } else {
                "account"
            }]
            .as_str()
            .unwrap(),
            2_000_000_000,
            if action == StakingAction::Stake {
                2_282_880
            } else {
                0
            },
            &crate::api::solana_json_rpc::SolanaBlockhash {
                hash: vector["blockhash"].as_str().unwrap().into(),
                last_valid_block_height: 150,
                slot: 1,
            },
            (action == StakingAction::Stake).then_some(seed),
            action,
        )
        .unwrap();
        assert_eq!(hex::encode(&prepared.message), vector["message"]);
        assert_eq!(
            hex::encode(prepared.sign(&key()).unwrap()),
            vector["signed"]
        );
        assert!(
            prepared
                .sign(&Ed25519Seed::from_hex(&hex::encode([2u8; 32])).unwrap())
                .is_err()
        );
    }
}

#[test]
fn aptos_delegation_calls_match_official_sdk_signatures_and_local_hashes() {
    for vector in fixtures()["aptos"].as_array().unwrap() {
        let action = match vector["name"].as_str().unwrap() {
            "add_stake" => StakingAction::Stake,
            "unlock" => StakingAction::Unstake,
            _ => StakingAction::Withdraw,
        };
        let prepared = crate::send::aptos::prepare_delegation(
            vector["owner"].as_str().unwrap(),
            &format!("0x{}", "22".repeat(32)),
            2_000_000_000,
            7,
            100,
            12_000,
            1_800_000_000,
            1,
            action,
        )
        .unwrap();
        assert_eq!(hex::encode(&prepared.message), vector["message"]);
        let (signed, hash) = prepared.clone().sign(&key()).unwrap();
        assert_eq!(
            hex::encode(&signed[signed.len() - 64..]),
            vector["signature"].as_str().unwrap()
        );
        assert_eq!(hash, vector["hash"]);
        assert!(
            prepared
                .sign(&Ed25519Seed::from_hex(&hex::encode([2u8; 32])).unwrap())
                .is_err()
        );
    }
}

#[test]
fn sui_owned_object_staking_matches_official_sdk_ptbs_signatures_and_hashes() {
    let gas = [crate::send::sui::GasCoin {
        id: [0x33; 32],
        version: 7,
        digest: [0; 32],
        balance: 3_000_000_000,
    }];
    let object = crate::api::sui_graphql::SuiStakedObject {
        version: 8,
        digest: [0; 32],
        principal: 2_000_000_000,
        pool_id: "0x99".into(),
        activation_epoch: 10,
    };
    let validator = format!("0x{}", "22".repeat(32));
    let stake = format!("0x{}", "44".repeat(32));
    for vector in fixtures()["sui"].as_array().unwrap() {
        let add = vector["name"] == "stake";
        let prepared = crate::send::sui::prepare_staking_data(
            vector["owner"].as_str().unwrap(),
            add.then_some(validator.as_str()),
            if add { 2_000_000_000 } else { 0 },
            (!add).then_some((stake.as_str(), &object)),
            10_000_000,
            1000,
            &gas,
            Some(11),
            None,
        )
        .unwrap();
        assert_eq!(hex::encode(&prepared.bytes), vector["raw"]);
        assert_eq!(prepared.transaction_digest(), vector["hash"]);
        assert_eq!(
            prepared.clone().sign(&key()).unwrap().1,
            vector["signature"]
        );
        assert!(
            prepared
                .sign(&Ed25519Seed::from_hex(&hex::encode([2u8; 32])).unwrap())
                .is_err()
        );
    }
}

#[test]
fn near_pool_calls_match_official_sdk_and_reject_message_field_tampering() {
    for vector in fixtures()["near"].as_array().unwrap() {
        let method = vector["name"].as_str().unwrap();
        let add = method == "deposit_and_stake";
        let mut prepared = crate::send::near::PreparedNearFunctionCall::prepare(
            "alice.near",
            key().public_key(),
            7,
            "validator.poolv1.near",
            method,
            if add {
                b"{}".to_vec()
            } else {
                br#"{"amount":"2000000000"}"#.to_vec()
            },
            Chain::Near.near_staking_gas_limit().unwrap(),
            if add { 2_000_000_000 } else { 0 },
            [0x33; 32],
        );
        assert_eq!(hex::encode(&prepared.message), vector["message"]);
        let (signed, hash) = prepared.sign(&key()).unwrap();
        assert_eq!(hex::encode(signed), vector["signed"]);
        assert_eq!(hash, vector["hash"]);
        prepared.receiver = "foreign.poolv1.near".into();
        assert!(prepared.sign(&key()).is_err());
    }
}
