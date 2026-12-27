//! A Cosmos Hub account delegates, undelegates and is paid its rewards
//! against a mock node.
use super::*;
use crate::send::stages::SendArtifact;
use crate::service::send_stage_support::{Secret, Wallet, node, refusal};
use base64::Engine as _;
use serde_json::{Value, json};
use sha2::Digest as _;
use std::sync::Mutex;

const PHRASE: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
const VALIDATOR: &str = "cosmosvaloper1tehv5km5e9y706rc2gzk9yyun9dljjjnfslysu";
const RETIRED: &str = "cosmosvaloper1qe2s0gguw2khnpfteqy8mhsh5qtmmujfa6fas9";

/// What the node holds of the account and of its validators.
#[derive(Clone)]
struct Held {
    staked: u64,
    /// Unbondings waiting at `VALIDATOR`, each of 100 units.
    waiting: usize,
    earned: &'static str,
    /// Where its rewards go, itself where none is named.
    paid_to: Option<String>,
    spendable: u64,
    gas_used: u64,
    jailed: bool,
    bond_denom: &'static str,
}

impl Default for Held {
    fn default() -> Self {
        Self {
            staked: 4_000_000,
            waiting: 1,
            earned: "7055.918348297226567220",
            paid_to: None,
            spendable: 10_000_000,
            gas_used: 355_253,
            jailed: false,
            bond_denom: "uatom",
        }
    }
}

fn validator(operator: &str, jailed: bool) -> Value {
    let status = if operator == RETIRED {
        "BOND_STATUS_UNBONDED"
    } else {
        "BOND_STATUS_BONDED"
    };
    json!({"operator_address": operator, "jailed": jailed, "status": status, "tokens": "5000000",
        "description": {"moniker": "One", "website": "", "details": ""},
        "commission": {"commission_rates": {"rate": "0.05"}}})
}

struct Staking {
    wallet: Wallet,
    held: Arc<Mutex<Held>>,
    _server: wiremock::MockServer,
}

impl Staking {
    async fn new() -> Self {
        let held = Arc::new(Mutex::new(Held::default()));
        let state = held.clone();
        let server = node(move |path, body| {
            let held = state.lock().unwrap().clone();
            let account = path.split('/').find(|part| part.starts_with("cosmos1"));
            let whole = json!({"next_key": null, "total": "0"});
            Some(match path {
                "/cosmos/base/tendermint/v1beta1/blocks/latest" => json!({
                    "block": {"header": {"chain_id": "cosmoshub-4", "height": "1000"}}
                }),
                "/cosmos/tx/v1beta1/simulate" => {
                    json!({"gas_info": {"gas_used": held.gas_used.to_string()}})
                }
                "/cosmos/tx/v1beta1/txs" => {
                    let raw = base64::engine::general_purpose::STANDARD
                        .decode(body["tx_bytes"].as_str().unwrap())
                        .unwrap();
                    json!({"tx_response": {"code": 0,
                        "txhash": hex::encode_upper(sha2::Sha256::digest(&raw))}})
                }
                "/feemarket/v1/gas_price/uatom" => {
                    json!({"price": {"denom": "uatom", "amount": "0.005"}})
                }
                "/cosmos/staking/v1beta1/params" => {
                    json!({"params": {"bond_denom": held.bond_denom, "max_entries": 7}})
                }
                "/cosmos/staking/v1beta1/validators" => json!({
                    "validators": [validator(VALIDATOR, held.jailed)], "pagination": whole
                }),
                _ if path.ends_with("/unbonding_delegations") => {
                    let entry = |at: usize| {
                        json!({"balance": "100",
                            "completion_time": format!("2027-01-{:02}T00:00:00Z", 20 - at)})
                    };
                    let entries: Vec<_> = (0..held.waiting).map(entry).collect();
                    json!({"unbonding_responses": if entries.is_empty() { json!([]) } else {
                        json!([{"delegator_address": account?, "validator_address": VALIDATOR,
                            "entries": entries}])
                    }, "pagination": whole})
                }
                _ if path.starts_with("/cosmos/staking/v1beta1/delegations/") => {
                    let one = |operator: &str, amount: u64| {
                        json!({"delegation": {"delegator_address": account.unwrap(),
                                "validator_address": operator},
                            "balance": {"denom": "uatom", "amount": amount.to_string()}})
                    };
                    let mut all = vec![one(RETIRED, 50)];
                    if held.staked > 0 {
                        all.push(one(VALIDATOR, held.staked));
                    }
                    json!({"delegation_responses": all, "pagination": whole})
                }
                _ if path.starts_with("/cosmos/staking/v1beta1/delegators/") => json!({
                    "validators": [validator(VALIDATOR, held.jailed), validator(RETIRED, false)],
                    "pagination": whole
                }),
                _ if path.starts_with("/cosmos/staking/v1beta1/validators/") => {
                    let operator = path.rsplit('/').next()?;
                    if ![VALIDATOR, RETIRED].contains(&operator) {
                        return None;
                    }
                    json!({"validator": validator(operator, held.jailed)})
                }
                _ if path.ends_with("/rewards") => json!({"rewards": [
                    {"validator_address": VALIDATOR,
                     "reward": [{"denom": "uatom", "amount": held.earned}]},
                ], "total": []}),
                _ if path.ends_with("/withdraw_address") => json!({
                    "withdraw_address": held.paid_to.as_deref().or(account)?
                }),
                _ if path.starts_with("/cosmos/auth/v1beta1/accounts/") => json!({"account": {
                    "@type": "/cosmos.auth.v1beta1.BaseAccount",
                    "address": account?, "account_number": "12", "sequence": "3",
                }}),
                _ if path.starts_with("/cosmos/bank/v1beta1/spendable_balances/") => json!({
                    "balance": {"denom": "uatom", "amount": held.spendable.to_string()}
                }),
                _ => return None,
            })
        })
        .await;
        let wallet = Wallet::import(Chain::CosmosHub, &server.uri(), Secret::Phrase(PHRASE)).await;
        Self {
            wallet,
            held,
            _server: server,
        }
    }

    fn set(&self, change: impl FnOnce(&mut Held)) {
        let mut held = Held::default();
        change(&mut held);
        *self.held.lock().unwrap() = held;
    }

    async fn build(
        &self,
        action: StakingAction,
        operator: &str,
        amount: Option<&str>,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let named = Some(operator.to_string());
        let (validator_id, position_id) = match action {
            StakingAction::Stake => (named, None),
            _ => (None, named),
        };
        let request = StakingRequest {
            wallet_id: self.wallet.id.clone(),
            chain_id: Chain::CosmosHub,
            action,
            validator_id,
            position_id,
            amount: amount.map(Into::into),
            lockup_seconds: None,
            registration_wallet_id: None,
        };
        self.wallet.service.build_staking(request, None).await
    }

    async fn message(&self, artifact: &SendArtifact) -> CosmosMessage {
        let PreparedPayload::Cosmos(prepared) =
            self.wallet.service.prepared_payload(artifact).await
        else {
            panic!("not a Cosmos transaction");
        };
        assert_eq!((prepared.sequence, prepared.memo.as_str()), (3, ""));
        prepared.message
    }

    async fn positions(&self) -> Vec<StakingPosition> {
        self.wallet
            .service
            .fetch_staking_positions(self.wallet.id.clone(), Chain::CosmosHub, vec![], None)
            .await
            .unwrap()
    }
}

/// Each action is the staking module's own message for what was reviewed,
/// priced by its simulation, and goes through the send stages to a history
/// record of its kind.
#[tokio::test]
async fn each_action_is_reviewed_signed_and_recorded() {
    use crate::store::wallet_domain::TransactionKind;
    let validator = || VALIDATOR.to_string();
    for (action, entered, amount, message, kind) in [
        (
            StakingAction::Stake,
            Some("2.5"),
            "2.5",
            CosmosMessage::Delegate {
                validator: validator(),
                amount: 2_500_000,
            },
            TransactionKind::Stake,
        ),
        (
            StakingAction::Unstake,
            None,
            "4",
            CosmosMessage::Undelegate {
                validator: validator(),
                amount: 4_000_000,
            },
            TransactionKind::Unstake,
        ),
        (
            StakingAction::ClaimRewards,
            None,
            "0.007055",
            CosmosMessage::WithdrawReward {
                validator: validator(),
            },
            TransactionKind::ClaimRewards,
        ),
    ] {
        let staking = Staking::new().await;
        let built = staking.build(action, VALIDATOR, entered).await.unwrap();
        assert_eq!(
            (built.recipient.as_str(), built.amount.as_str()),
            (VALIDATOR, amount)
        );
        assert_eq!(staking.message(&built).await, message);
        // 355,253 gas and two fifths more, at the network's 0.01 uatom.
        assert_eq!(
            built.review.network_fee.as_ref().unwrap().amount,
            "0.004974"
        );
        let signed = staking.wallet.sign(&built).await.unwrap();
        staking.wallet.broadcast(&signed).await.unwrap();
        let record = staking
            .wallet
            .service
            .history_record(&signed.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!((record.kind, record.amount.as_str()), (kind, amount));
    }
}

/// A position is what the account has at one validator: earning or not,
/// what is on its way back and when the next of it returns, and the actions
/// the network would take now.
#[tokio::test]
async fn a_position_says_what_the_network_would_take_now() {
    let staking = Staking::new().await;
    staking.set(|held| held.waiting = 2);
    let both = [StakingAction::Unstake, StakingAction::ClaimRewards];
    let positions = staking.positions().await;
    let [retired, position] = positions.as_slice() else {
        panic!("{positions:?}")
    };
    assert_eq!(
        (retired.id.as_str(), retired.status),
        (RETIRED, StakingPositionStatus::Inactive)
    );
    assert_eq!(retired.available_actions, [StakingAction::Unstake]);
    assert_eq!(
        (position.id.as_str(), position.status),
        (VALIDATOR, StakingPositionStatus::Active)
    );
    assert_eq!(
        (
            position.staked_amount_smallest_unit.as_str(),
            position.unbonding_amount_smallest_unit.as_str(),
            position.claimable_rewards_smallest_unit.as_deref(),
        ),
        ("4000000", "200", Some("7055"))
    );
    // The entry that returns first: 19 January 2027.
    assert_eq!(position.unlock_time_unix, Some(1_800_316_800));
    assert_eq!(position.available_actions, both);

    // Jailed, with as many unbondings as the network takes, and with
    // rewards that go to another address.
    staking.set(|held| {
        held.jailed = true;
        held.waiting = 7;
        held.paid_to = Some("cosmos1tehv5km5e9y706rc2gzk9yyun9dljjjnvyt3u0".into());
    });
    let position = &staking.positions().await[1];
    assert_eq!(position.status, StakingPositionStatus::Inactive);
    assert_eq!(
        position.unstakable_amount_smallest_unit.as_deref(),
        Some("0")
    );
    assert_eq!(position.available_actions, []);

    staking.set(|held| {
        held.staked = 0;
        held.earned = "0.9";
    });
    let position = &staking.positions().await[1];
    assert_eq!(position.status, StakingPositionStatus::Unbonding);
    assert_eq!(position.available_actions, []);
}

/// What the network would refuse, or do otherwise than asked, is not built.
#[tokio::test]
async fn what_the_network_would_refuse_is_not_built() {
    use StakingAction::{ClaimRewards, Stake, Unstake, Withdraw};
    let staking = Staking::new().await;
    let foreign = "osmovaloper1tehv5km5e9y706rc2gzk9yyun9dljjjn7gsza6";
    let account = staking.wallet.address.clone();
    let unknown = crate::derivation::cosmos::encode_address(Chain::CosmosHub, &[7; 20]).unwrap();
    for (action, operator, amount, why) in [
        (Stake, foreign, Some("1"), "validator address"),
        (Stake, account.as_str(), Some("1"), "validator address"),
        (Stake, unknown.as_str(), Some("1"), "validator address"),
        (Stake, RETIRED, Some("1"), "active validator"),
        (Stake, VALIDATOR, None, "amount is required"),
        (Stake, VALIDATOR, Some("0"), "must be positive"),
        (Stake, VALIDATOR, Some("10"), "Insufficient ATOM"),
        (Stake, VALIDATOR, Some("9.996"), "requires 10.000974 ATOM"),
        (
            Unstake,
            VALIDATOR,
            Some("4.000001"),
            "exceeds what is staked",
        ),
        (ClaimRewards, RETIRED, None, "no staking rewards"),
        (ClaimRewards, VALIDATOR, Some("0.001"), "give no amount"),
        (Withdraw, VALIDATOR, None, "nothing to withdraw"),
    ] {
        let refused = refusal(staking.build(action, operator, amount).await);
        assert!(refused.contains(why), "{action:?} {operator}: {refused}");
    }

    staking.set(|held| held.jailed = true);
    let refused = refusal(staking.build(Stake, VALIDATOR, Some("1")).await);
    assert!(refused.contains("active validator"), "{refused}");
    staking.set(|held| held.waiting = 7);
    let refused = refusal(staking.build(Unstake, VALIDATOR, None).await);
    assert!(refused.contains("wait for one to return"), "{refused}");
    let elsewhere = "cosmos1tehv5km5e9y706rc2gzk9yyun9dljjjnvyt3u0";
    staking.set(|held| held.paid_to = Some(elsewhere.into()));
    let refused = refusal(staking.build(ClaimRewards, VALIDATOR, None).await);
    assert!(refused.contains(elsewhere), "{refused}");
    staking.set(|held| held.bond_denom = "stake");
    let refused = refusal(staking.build(Stake, VALIDATOR, Some("1")).await);
    assert!(refused.contains("another coin"), "{refused}");
    staking.set(|held| held.gas_used = MAX_STAKING_GAS + 1);
    let refused = refusal(staking.build(Stake, VALIDATOR, Some("1")).await);
    assert!(refused.contains("above the"), "{refused}");
    assert!(staking.wallet.built_nothing().await);
}

/// Between the review and the signature the validator may be jailed, the
/// stake slashed or the rewards paid out; more rewards are no reason to stop.
#[tokio::test]
async fn a_stake_that_changed_since_the_review_is_not_signed() {
    let staking = Staking::new().await;
    let sign = async |artifact| staking.wallet.sign(artifact).await;
    let built = staking
        .build(StakingAction::Stake, VALIDATOR, Some("1"))
        .await
        .unwrap();
    staking.set(|held| held.jailed = true);
    assert!(refusal(sign(&built).await).contains("active validator"));
    staking.set(|held| held.spendable = 1_004_973);
    assert!(refusal(sign(&built).await).contains("Insufficient ATOM"));

    staking.set(|_| {});
    let built = staking
        .build(StakingAction::Unstake, VALIDATOR, None)
        .await
        .unwrap();
    staking.set(|held| held.staked = 3_999_999);
    assert!(refusal(sign(&built).await).contains("changed"));

    staking.set(|_| {});
    let built = staking
        .build(StakingAction::ClaimRewards, VALIDATOR, None)
        .await
        .unwrap();
    staking.set(|held| held.earned = "7054.9");
    assert!(refusal(sign(&built).await).contains("changed"));
    staking.set(|held| held.earned = "9000.1");
    sign(&built).await.unwrap();
}

/// Babylon Genesis queues a delegation in messages of another module, so its
/// own coin is not staked.
#[test]
fn babylon_genesis_does_not_stake_through_the_module() {
    assert_eq!(Chain::Babylon.staking_model(), None);
    assert_eq!(
        Chain::Osmosis.staking_model(),
        Some(crate::registry::StakingModel::CosmosDelegation)
    );
}
