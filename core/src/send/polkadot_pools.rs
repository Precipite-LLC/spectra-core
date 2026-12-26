//! The nomination-pool calls core makes, encoded by the pinned runtime's types.
use crate::api::error::ApiError;
use crate::api::substrate_json_rpc::PoolCalls;
use serde_json::json;

#[derive(Debug, Clone)]
pub enum PoolCall {
    Join {
        amount: u128,
        pool_id: u32,
    },
    BondExtra {
        amount: u128,
    },
    Unbond {
        member: [u8; 32],
        points: u128,
    },
    Withdraw {
        member: [u8; 32],
        slashing_spans: u32,
    },
    Claim,
    MigratePool {
        pool_id: u32,
    },
    MigrateMember {
        member: [u8; 32],
    },
    ApplySlash {
        member: [u8; 32],
    },
    BatchAll(Vec<PoolCall>),
}

/// `call` as the runtime behind `calls` lays it out. A batch is one to four
/// calls, none of them a batch.
pub fn encode_pool_call(calls: &PoolCalls<'_>, call: &PoolCall) -> Result<Vec<u8>, ApiError> {
    let account = |id: &[u8; 32]| json!({"variant": "Id", "fields": [hex::encode(id)]});
    match call {
        PoolCall::Join { amount, pool_id } => calls.call(
            "join",
            &[json!(amount.to_string()), json!(pool_id.to_string())],
        ),
        PoolCall::BondExtra { amount } => calls.call(
            "bond_extra",
            &[json!({"variant": "FreeBalance", "fields": [amount.to_string()]})],
        ),
        PoolCall::Unbond { member, points } => {
            calls.call("unbond", &[account(member), json!(points.to_string())])
        }
        PoolCall::Withdraw {
            member,
            slashing_spans,
        } => calls.call(
            "withdraw_unbonded",
            &[account(member), json!(slashing_spans.to_string())],
        ),
        PoolCall::Claim => calls.call("claim_payout", &[]),
        PoolCall::MigratePool { pool_id } => calls.call(
            "migrate_pool_to_delegate_stake",
            &[json!(pool_id.to_string())],
        ),
        PoolCall::MigrateMember { member } => calls.call("migrate_delegation", &[account(member)]),
        PoolCall::ApplySlash { member } => calls.call("apply_slash", &[account(member)]),
        PoolCall::BatchAll(batched) => {
            if !(1..=4).contains(&batched.len())
                || batched
                    .iter()
                    .any(|call| matches!(call, PoolCall::BatchAll(_)))
            {
                return Err(ApiError::decode("Invalid nomination-pool batch"));
            }
            let batched = batched
                .iter()
                .map(|call| encode_pool_call(calls, call))
                .collect::<Result<Vec<_>, _>>()?;
            calls.batch_all(&batched)
        }
    }
}
