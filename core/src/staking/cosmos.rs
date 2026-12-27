//! Cosmos SDK staking validator queries.

use crate::api::cosmos_rest::{CosmosClient, CosmosValidator};
use crate::api::error::ApiError;
use crate::staking::StakingValidator;

fn entry(validator: CosmosValidator) -> StakingValidator {
    let written = |text: String| Some(text).filter(|text| !text.is_empty());
    StakingValidator {
        display_name: written(validator.moniker)
            .unwrap_or_else(|| super::short_id(&validator.operator).to_string()),
        identifier: validator.operator,
        commission: Some(validator.commission),
        total_stake_smallest_unit: Some(validator.tokens.to_string()),
        is_active: validator.earns,
        tags: vec![],
        min_delegation_smallest_unit: None,
        uptime_pct: None,
        website: written(validator.website),
        description: written(validator.details),
    }
}

/// The active set, the largest stake first.
pub(crate) async fn fetch_validators(
    endpoints: Vec<String>,
) -> Result<Vec<StakingValidator>, ApiError> {
    let mut validators = CosmosClient::new(std::sync::Arc::new(endpoints))
        .fetch_bonded_validators()
        .await?;
    validators.sort_by(|a, b| {
        b.tokens
            .cmp(&a.tokens)
            .then_with(|| a.operator.cmp(&b.operator))
    });
    Ok(validators.into_iter().map(entry).collect())
}
