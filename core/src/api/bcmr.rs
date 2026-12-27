//! The BCMR adapter: an indexer of the Bitcoin Cash Metadata Registries that
//! CashToken issuers publish on chain (CHIP-2022-10), Paytaca's
//! `bcmr-indexer`. An output names a category and an amount, never a
//! symbol or how the amount is divided: only the registry says that.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::Deserialize;

use crate::api::error::ApiError;
use crate::api::http::HttpClient;

pub(crate) struct BcmrClient {
    endpoints: Arc<Vec<String>>,
    client: Arc<HttpClient>,
}

/// The parts of a registry core reads: each identity's snapshots by the time
/// they took effect.
#[derive(Deserialize)]
struct Registry {
    #[serde(default)]
    identities: BTreeMap<String, BTreeMap<String, Snapshot>>,
}

#[derive(Deserialize)]
struct Snapshot {
    token: Option<Token>,
}

#[derive(Deserialize)]
struct Token {
    category: String,
    /// Left out for a token that is not divided.
    #[serde(default)]
    decimals: u64,
}

impl BcmrClient {
    pub(crate) fn new(endpoints: Arc<Vec<String>>) -> Self {
        Self {
            endpoints,
            client: HttpClient::shared(),
        }
    }

    /// The decimal places the issuer of `category` gives its fungible
    /// tokens. Refused for a category with no registry, and for one whose
    /// snapshots give it different places: which of them an amount was
    /// written under cannot be told.
    pub(crate) async fn fetch_decimals(&self, category: &str) -> Result<u8, ApiError> {
        let registry: Registry = self
            .client
            .get_path(
                &self.endpoints,
                &format!("/api/registries/{category}/latest/"),
            )
            .await?;
        let mut stated = registry
            .identities
            .into_values()
            .flat_map(BTreeMap::into_values)
            .filter_map(|snapshot| snapshot.token)
            .filter(|token| token.category.eq_ignore_ascii_case(category))
            .map(|token| token.decimals);
        let decimals = stated
            .next()
            .ok_or_else(|| ApiError::decode("a token registry without the token"))?;
        if stated.any(|other| other != decimals) {
            return Err(ApiError::decode(
                "a token registry whose snapshots divide the token differently",
            ));
        }
        crate::api::checked_token_decimals(u128::from(decimals))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const CATEGORY: &str = "b38a33f750f84c5c169a6f23cb873e6e79605021585d4f3408789689ed87f366";

    async fn decimals_of(identities: serde_json::Value) -> Result<u8, ApiError> {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(format!("/api/registries/{CATEGORY}/latest/")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({ "identities": identities })),
            )
            .mount(&server)
            .await;
        BcmrClient::new(Arc::new(vec![server.uri()]))
            .fetch_decimals(CATEGORY)
            .await
    }

    /// The places come from the category's own token entries, under whatever
    /// identity the registry files them, none stated meaning none.
    #[tokio::test]
    async fn a_registry_states_its_categorys_places() {
        let entry = |category: &str, decimals: u64| {
            json!({"name": "MUSD", "token":
                {"category": category, "symbol": "MUSD", "decimals": decimals}})
        };
        let agreed = json!({ CATEGORY: {
            "2024-04-16T00:00:00.000Z": entry(CATEGORY, 2),
            "2024-09-01T00:00:00.000Z": entry(CATEGORY, 2),
        }, "aa": {"2024-04-16T00:00:00.000Z": entry(&"aa".repeat(32), 8)}});
        assert_eq!(decimals_of(agreed).await.unwrap(), 2);
        let undivided = json!({ "authbase": { "2024-04-16T00:00:00.000Z":
            {"name": "One", "token": {"category": CATEGORY, "symbol": "ONE"}}}});
        assert_eq!(decimals_of(undivided).await.unwrap(), 0);
        for unusable in [
            json!({}),
            json!({ CATEGORY: {"2024-04-16T00:00:00.000Z": {"name": "No token"}}}),
            json!({ CATEGORY: {"2024-04-16T00:00:00.000Z": entry(&"aa".repeat(32), 2)}}),
            json!({ CATEGORY: {
                "2024-04-16T00:00:00.000Z": entry(CATEGORY, 2),
                "2024-09-01T00:00:00.000Z": entry(CATEGORY, 8),
            }}),
        ] {
            assert!(decimals_of(unusable).await.is_err());
        }
    }
}
