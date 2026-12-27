use super::*;
use serde_json::json;
use std::sync::Arc;

const OWNER: &str = "cosmos1tehv5km5e9y706rc2gzk9yyun9dljjjnvyt3u0";
const ONE: &str = "cosmosvaloper1tehv5km5e9y706rc2gzk9yyun9dljjjnfslysu";
const OTHER: &str = "cosmosvaloper1qe2s0gguw2khnpfteqy8mhsh5qtmmujfa6fas9";

fn named(status: &str, jailed: bool) -> Value {
    json!({
        "operator_address": ONE, "jailed": jailed, "status": status,
        "tokens": "17950619608545", "delegator_shares": "17950619608545.000000000000000000",
        "description": {"moniker": " Kraken03 ", "identity": "F748A43D5B6066ED",
            "website": "https://www.kraken.com/", "security_contact": "", "details": ""},
        "commission": {"commission_rates": {"rate": "0.100000000000000000",
            "max_rate": "0.200000000000000000", "max_change_rate": "0.020000000000000000"}},
    })
}

/// Only a validator in the active set and not jailed earns, whatever else
/// its record says.
#[test]
fn a_validator_earns_only_bonded_and_not_jailed() {
    let read = validator(&named("BOND_STATUS_BONDED", false)).unwrap();
    assert_eq!(
        (read.moniker.as_str(), read.commission, read.tokens),
        ("Kraken03", 0.1, 17_950_619_608_545)
    );
    assert!(read.earns);
    for (status, jailed) in [
        ("BOND_STATUS_BONDED", true),
        ("BOND_STATUS_UNBONDING", false),
        ("BOND_STATUS_UNBONDED", false),
    ] {
        assert!(
            !validator(&named(status, jailed)).unwrap().earns,
            "{status}"
        );
    }
    let mut unstated = named("BOND_STATUS_BONDED", false);
    unstated.as_object_mut().unwrap().remove("jailed");
    assert!(validator(&unstated).is_err());
}

fn delegated(owner: &str, denom: &str) -> Value {
    json!({"delegation": {"delegator_address": owner, "validator_address": ONE,
            "shares": "21097084.000000000000000000"},
        "balance": {"denom": denom, "amount": "21097084"}})
}

/// A stake is the account's own, in the network's coin; a reward counts in
/// whole units of that coin and no other, an empty list of them as none.
#[tokio::test]
async fn a_stake_is_read_by_validator_in_the_networks_coin() {
    let server = crate::service::send_stage_support::node(|path, _| {
        Some(match path.rsplit('/').next().unwrap() {
            OWNER => json!({"delegation_responses": [delegated(OWNER, "uatom")],
                "pagination": {"next_key": null, "total": "1"}}),
            "unbonding_delegations" => json!({"unbonding_responses": [{
                "delegator_address": OWNER, "validator_address": OTHER, "entries": [
                    {"creation_height": "34350438", "initial_balance": "31912369",
                     "completion_time": "2027-01-06T02:53:11.947068572Z", "balance": "31912000"},
                    {"creation_height": "34350440", "initial_balance": "5",
                     "completion_time": "2027-01-07T00:00:00Z", "balance": "5"},
                ]}], "pagination": {"next_key": null, "total": "1"}}),
            "rewards" => json!({"rewards": [
                {"validator_address": ONE, "reward": [
                    {"denom": "ibc/8E27BA2D5493AF56", "amount": "4389385.000000000000000000"},
                    {"denom": "uatom", "amount": "7055.918348297226567220"}]},
                {"validator_address": OTHER, "reward": null},
            ], "total": []}),
            _ => return None,
        })
    })
    .await;
    let client = CosmosClient::new(Arc::new(vec![server.uri()]));
    let stake = client.fetch_stake(OWNER, "uatom").await.unwrap();
    assert_eq!(stake.delegated, BTreeMap::from([(ONE.into(), 21_097_084)]));
    assert_eq!(
        stake.unbonding[OTHER].entries,
        [(31_912_000, 1_799_203_991), (5, 1_799_280_000)]
    );
    assert_eq!(
        stake.rewards,
        BTreeMap::from([(ONE.into(), 7_055), (OTHER.into(), 0)])
    );
    assert!(delegation(&delegated(OTHER, "uatom"), OWNER, "uatom").is_err());
    assert!(delegation(&delegated(OWNER, "stake"), OWNER, "uatom").is_err());
}
