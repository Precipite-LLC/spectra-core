//! Aptos address history and fungible holdings from the public Indexer API.
//! Account versions include incoming and orderless transactions; account REST
//! sequence-number history cannot serve this contract.
use crate::api::history_page::{HistoryAmount, HistoryEntry, HistoryOutcome};
use crate::api::{
    HeldToken, HistoryPage,
    aptos_rest::AptosClient,
    error::{ApiError, OrDecode},
    http::{HttpClient, RetryProfile, race},
};
use futures::{StreamExt, stream};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

/// Rows a paged indexer query asks for at once; and the most rows, and
/// requests, one list read takes before it is refused rather than answered
/// short.
const PAGE: usize = 1000;
const LIST_ROWS: usize = 10_000;
const LIST_REQUESTS: usize = 100;

pub struct AptosIndexerClient {
    endpoints: Arc<Vec<String>>,
    client: Arc<HttpClient>,
}
impl AptosIndexerClient {
    pub fn new(endpoints: Arc<Vec<String>>) -> Self {
        Self {
            endpoints,
            client: HttpClient::shared(),
        }
    }
    async fn query(&self, query: &str, variables: Value) -> Result<Value, ApiError> {
        let variables = &variables;
        race(&self.endpoints, |base| async move {
            self.query_at(&base, query, variables).await
        })
        .await
    }
    /// `query` asked of the indexer at `base` alone.
    async fn query_at(
        &self,
        base: &str,
        query: &str,
        variables: &Value,
    ) -> Result<Value, ApiError> {
        let body = json!({"query":query,"variables":variables});
        let response: Value = self
            .client
            .post_json(base, &body, RetryProfile::ChainRead)
            .await?;
        if response
            .get("errors")
            .is_some_and(|errors| errors.as_array().is_none_or(|errors| !errors.is_empty()))
        {
            return Err(ApiError::Rejected(format!(
                "Aptos indexer: {}",
                response["errors"]
            )));
        }
        Ok(response
            .get("data")
            .or_decode("indexer: missing data")?
            .clone())
    }
    /// Every row of the list `field` that `query` answers, read from one
    /// indexer a page at a time to the first empty page. `query` takes
    /// `$after`, the `key` of the last row read, and `$limit`, [`PAGE`],
    /// and orders by `key` ascending, so each page starts after the one before
    /// it. The indexer documents no row limit and may answer fewer rows
    /// than asked with more after them, so a short page does not end the
    /// list. A list of more than [`LIST_ROWS`] rows, or one not ended in
    /// [`LIST_REQUESTS`] requests, is refused rather than answered short.
    async fn read_all(
        &self,
        query: &str,
        variables: Value,
        field: &str,
        key: &str,
        what: &str,
    ) -> Result<Vec<Value>, ApiError> {
        let variables = &variables;
        race(&self.endpoints, |base| async move {
            let mut rows = Vec::new();
            let mut after = String::new();
            for _ in 0..LIST_REQUESTS {
                let mut variables = variables.clone();
                variables["after"] = json!(after);
                variables["limit"] = json!(PAGE);
                let data = self.query_at(&base, query, &variables).await?;
                let page = data[field]
                    .as_array()
                    .or_decode("Aptos indexer: missing list")?;
                if page.is_empty() {
                    return Ok(rows);
                }
                for row in page {
                    let next = row[key]
                        .as_str()
                        .or_decode("Aptos indexer: missing cursor")?;
                    if next <= after.as_str() {
                        return Err(ApiError::decode("Aptos indexer: a page did not advance"));
                    }
                    after = next.to_string();
                }
                rows.extend(page.iter().cloned());
                if rows.len() > LIST_ROWS {
                    break;
                }
            }
            Err(ApiError::rejected(format!(
                "The Aptos indexer lists more {what} than the {LIST_ROWS} one read takes"
            )))
        })
        .await
    }
    pub(crate) async fn verify_network(
        &self,
        chain: crate::registry::Chain,
    ) -> Result<(), ApiError> {
        let expected = chain.aptos_chain_id()?;
        let data = self
            .query("query { ledger_infos { chain_id } }", json!({}))
            .await?;
        let id = data["ledger_infos"]
            .as_array()
            .and_then(|rows| rows.first())
            .and_then(|row| row["chain_id"].as_u64())
            .or_decode("indexer: missing chain id")?;
        if id != u64::from(expected) {
            return Err(ApiError::wrong_network(format!(
                "Aptos indexer chain id {id}, expected {expected}"
            )));
        }
        Ok(())
    }

    /// Every pool with nonzero delegator shares, including pools outside the
    /// current validator set. Amounts remain REST Move-view authority.
    pub(crate) async fn fetch_delegation_pool_ids(
        &self,
        owner: &str,
    ) -> Result<Vec<String>, ApiError> {
        let owner = padded_address(owner)?;
        self.read_all(
            "query Stakes($owner:String!,$after:String!,$limit:Int!){current_delegator_balances(where:{delegator_address:{_eq:$owner},shares:{_gt:0},pool_address:{_gt:$after}},distinct_on:[pool_address],order_by:{pool_address:asc},limit:$limit){pool_address}}",
            json!({"owner": owner}),
            "current_delegator_balances",
            "pool_address",
            "delegation pools",
        )
        .await?
        .iter()
        .map(|row| {
            padded_address(
                row["pool_address"]
                    .as_str()
                    .or_decode("Aptos staking: missing pool address")?,
            )
        })
        .collect()
    }
    pub async fn fetch_holdings(&self, address: &str) -> Result<Vec<HeldToken>, ApiError> {
        let address = padded_address(address)?;
        let mut holdings = BTreeMap::<String, (u128, u8)>::new();
        let rows = self
            .read_all(
                "query Holdings($owner:String!,$after:String!,$limit:Int!){current_fungible_asset_balances(where:{owner_address:{_eq:$owner},storage_id:{_gt:$after}},order_by:{storage_id:asc},limit:$limit){storage_id asset_type amount metadata{decimals}}}",
                json!({"owner": address}),
                "current_fungible_asset_balances",
                "storage_id",
                "storage objects",
            )
            .await?;
        for row in &rows {
            let asset = asset_identifier(
                row["asset_type"]
                    .as_str()
                    .or_decode("holding: missing asset type")?,
            )?;
            if native_asset(&asset) {
                continue;
            }
            let amount = units(&row["amount"])?;
            let decimals = precision(row)?;
            let holding = holdings.entry(asset).or_insert((0, decimals));
            if holding.1 != decimals {
                return Err(ApiError::Decode(
                    "inconsistent Aptos token precision".into(),
                ));
            }
            holding.0 = holding
                .0
                .checked_add(amount)
                .or_decode("Aptos holdings overflow")?;
        }
        Ok(holdings
            .into_iter()
            .filter(|(_, (amount, _))| *amount > 0)
            .map(|(contract, (balance_raw, decimals))| HeldToken {
                standard: None,
                contract,
                balance_raw,
                decimals: Some(decimals),
            })
            .collect())
    }
    pub async fn fetch_history_page(
        &self,
        address: &str,
        cursor: Option<&str>,
        node: &AptosClient,
    ) -> Result<HistoryPage<HistoryEntry>, ApiError> {
        let address = padded_address(address)?;
        let before = cursor
            .map(|value| {
                value
                    .parse::<u64>()
                    .map_err(|_| ApiError::invalid("invalid Aptos history cursor"))
            })
            .transpose()?;
        let predicate = if before.is_some() {
            ",transaction_version:{_lt:$before}"
        } else {
            ""
        };
        let declaration = if before.is_some() {
            ",$before:bigint!"
        } else {
            ""
        };
        let query = format!(
            "query History($owner:String!{declaration}){{account_transactions(where:{{account_address:{{_eq:$owner}}{predicate}}},order_by:{{transaction_version:desc}},limit:50){{transaction_version fungible_asset_activities(where:{{owner_address:{{_eq:$owner}}}},limit:1001){{amount asset_type type is_gas_fee is_transaction_success metadata{{decimals}}}}}}}}"
        );
        let data = self
            .query(
                &query,
                json!({"owner":address,"before":before.map(|v|v.to_string())}),
            )
            .await?;
        let rows = data["account_transactions"]
            .as_array()
            .or_decode("indexer: missing account versions")?;
        let mut versions = Vec::new();
        let mut previous = before.unwrap_or(u64::MAX);
        for row in rows {
            let version = units(&row["transaction_version"])
                .and_then(|v| u64::try_from(v).map_err(ApiError::decode))?;
            if version >= previous {
                return Err(ApiError::Decode(
                    "indexer account versions are not descending".into(),
                ));
            }
            previous = version;
            let activities = row["fungible_asset_activities"]
                .as_array()
                .or_decode("indexer: missing activities")?;
            if activities.len() > 1000 {
                return Err(ApiError::Rejected(
                    "Aptos transaction exceeds 1000 asset activities".into(),
                ));
            }
            versions.push((version, activities.clone()));
        }
        let next_cursor = (rows.len() == 50).then(|| previous.to_string());
        let batches: Vec<_> = stream::iter(versions)
            .map(|(version, activities)| {
                let address = &address;
                async move {
                    let transaction = node.fetch_transaction_version(version).await?;
                    decode_transaction(version, activities, &transaction, address)
                }
            })
            .buffer_unordered(4)
            .collect()
            .await;
        let mut items = Vec::new();
        for batch in batches {
            items.extend(batch?);
        }
        Ok(HistoryPage {
            items,
            next_cursor,
            truncated_before: None,
        })
    }
}
fn padded_address(address: &str) -> Result<String, ApiError> {
    let raw = address
        .strip_prefix("0x")
        .or_decode("Aptos address must start with 0x")?;
    if raw.is_empty() || raw.len() > 64 || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ApiError::invalid("invalid Aptos address"));
    }
    Ok(format!("0x{raw:0>64}").to_ascii_lowercase())
}
fn asset_identifier(asset: &str) -> Result<String, ApiError> {
    if let Some((address, rest)) = asset.split_once("::") {
        let address = padded_address(address)?;
        Ok(format!(
            "0x{}::{rest}",
            address[2..].trim_start_matches('0')
        ))
    } else {
        padded_address(asset)
    }
}
fn native_asset(asset: &str) -> bool {
    asset == "0x1::aptos_coin::AptosCoin" || asset == format!("0x{:0>64}", "a")
}
fn units(value: &Value) -> Result<u128, ApiError> {
    value
        .as_u64()
        .map(u128::from)
        .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
        .or_decode("indexer: malformed integer amount")
}
fn precision(row: &Value) -> Result<u8, ApiError> {
    crate::api::checked_token_decimals(units(&row["metadata"]["decimals"])?)
}
fn decode_transaction(
    version: u64,
    activities: Vec<Value>,
    tx: &Value,
    address: &str,
) -> Result<Vec<HistoryEntry>, ApiError> {
    if units(&tx["version"])? != u128::from(version) {
        return Err(ApiError::Decode(
            "Aptos transaction version mismatch".into(),
        ));
    }
    let hash = tx["hash"]
        .as_str()
        .or_decode("Aptos transaction: missing hash")?;
    if hash.len() != 66
        || !hash.starts_with("0x")
        || !hash[2..].bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(ApiError::Decode("invalid Aptos transaction hash".into()));
    }
    let timestamp = u64::try_from(units(&tx["timestamp"])?).map_err(ApiError::decode)?;
    if timestamp == 0 {
        return Err(ApiError::Decode(
            "Aptos transaction: missing timestamp".into(),
        ));
    }
    if tx["success"].as_bool() != Some(true) {
        return Ok(Vec::new());
    }
    let sender = padded_address(
        tx["sender"]
            .as_str()
            .or_decode("Aptos transaction: missing sender")?,
    )?;
    let mut totals = BTreeMap::<String, (u128, u128, u8)>::new();
    for activity in activities {
        if activity["is_gas_fee"]
            .as_bool()
            .or_decode("Aptos activity: missing gas flag")?
        {
            continue;
        }
        if activity["is_transaction_success"].as_bool() != Some(true) {
            return Err(ApiError::Decode("Aptos indexer success mismatch".into()));
        }
        let kind = activity["type"]
            .as_str()
            .or_decode("Aptos activity: missing type")?;
        let incoming = if kind.ends_with("::DepositEvent") || kind.ends_with("::Deposit") {
            true
        } else if kind.ends_with("::WithdrawEvent") || kind.ends_with("::Withdraw") {
            false
        } else {
            continue;
        };
        let asset = asset_identifier(
            activity["asset_type"]
                .as_str()
                .or_decode("Aptos activity: missing asset")?,
        )?;
        let decimals = if native_asset(&asset) {
            8
        } else {
            precision(&activity)?
        };
        let amount = units(&activity["amount"])?;
        let total = totals.entry(asset).or_insert((0, 0, decimals));
        if total.2 != decimals {
            return Err(ApiError::Decode(
                "inconsistent Aptos activity precision".into(),
            ));
        }
        let leg = if incoming { &mut total.0 } else { &mut total.1 };
        *leg = leg
            .checked_add(amount)
            .or_decode("Aptos history amount overflow")?;
    }
    Ok(totals
        .into_iter()
        .filter(|(_, (received, spent, _))| received != spent)
        .map(|(asset, (received, spent, decimals))| {
            let incoming = received > spent;
            HistoryEntry {
                txid: hash.to_string(),
                amount: HistoryAmount::Decimal(crate::amount::decimal::from_units(
                    received.abs_diff(spent),
                    u32::from(decimals),
                )),
                contract: (!native_asset(&asset)).then_some(asset),
                incoming,
                outcome: HistoryOutcome::Confirmed,
                block_height: None,
                // Microseconds.
                timestamp: Some(timestamp as f64 / 1e6),
                // The sender names the other party only of what came in.
                counterparty: if incoming && sender != address {
                    sender.clone()
                } else {
                    String::new()
                },
            }
        })
        .collect())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn incoming_and_orderless_assets_use_activities_and_exact_precision() {
        let address = padded_address("0x12").unwrap();
        let tx = json!({"version":"7","hash":format!("0x{}","ab".repeat(32)),"timestamp":"1700000000000000","success":true,"sender":"0x34","replay_protection_nonce":"99"});
        let activities = vec![
            json!({"amount":"1200000","asset_type":"0xbeef","type":"0x1::fungible_asset::Deposit","is_gas_fee":false,"is_transaction_success":true,"metadata":{"decimals":6}}),
            json!({"amount":"500","asset_type":"0x1::aptos_coin::AptosCoin","type":"0x1::coin::WithdrawEvent","is_gas_fee":true,"is_transaction_success":true}),
        ];
        let entries = decode_transaction(7, activities, &tx, &address).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].amount, HistoryAmount::Decimal("1.2".into()));
        assert!(entries[0].incoming);
        assert_eq!(
            entries[0].contract.as_deref(),
            Some(padded_address("0xbeef").unwrap().as_str())
        );
    }
    /// An indexer holding `rows` (in `storage_id` order), which answers a
    /// page as Hasura does: the rows after `$after`, at most `$limit` and
    /// never more than `max_rows`.
    async fn indexer(rows: Vec<Value>, max_rows: usize) -> wiremock::MockServer {
        use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(move |request: &Request| {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                let after = body["variables"]["after"].as_str().unwrap();
                let limit = body["variables"]["limit"].as_u64().unwrap() as usize;
                let page: Vec<Value> = rows
                    .iter()
                    .filter(|row| row["storage_id"].as_str().unwrap() > after)
                    .take(limit.min(max_rows))
                    .cloned()
                    .collect();
                ResponseTemplate::new(200)
                    .set_body_json(json!({"data": {"current_fungible_asset_balances": page}}))
            })
            .mount(&server)
            .await;
        server
    }

    /// `count` storage objects of APT, then the token at `decimals`.
    fn storage(count: usize, decimals: u64) -> Vec<Value> {
        let mut rows: Vec<Value> = (0..count)
            .map(|n| {
                json!({"storage_id": format!("{n:05}"),
                    "asset_type": "0x1::aptos_coin::AptosCoin", "amount": "1"})
            })
            .collect();
        rows.push(json!({"storage_id": format!("{count:05}"),
            "asset_type": format!("0x{}", "44".repeat(32)), "amount": "2500000",
            "metadata": {"decimals": decimals}}));
        rows
    }

    async fn holdings_from(server: &wiremock::MockServer) -> Result<Vec<HeldToken>, ApiError> {
        AptosIndexerClient::new(Arc::new(vec![server.uri()]))
            .fetch_holdings(&format!("0x{}", "11".repeat(32)))
            .await
    }

    async fn holdings(decimals: u64) -> Result<Vec<HeldToken>, ApiError> {
        holdings_from(&indexer(storage(1000, decimals), 1000).await).await
    }

    /// A full page is followed from its last storage object to the next;
    /// APT is the native coin, not a token held.
    #[tokio::test]
    async fn holdings_are_read_past_every_full_page() {
        let held = holdings(6).await.unwrap();
        assert_eq!(
            held.iter()
                .map(|token| (token.contract.clone(), token.balance_raw, token.decimals))
                .collect::<Vec<_>>(),
            [(format!("0x{}", "44".repeat(32)), 2_500_000, Some(6))]
        );
    }

    /// An indexer answering fewer rows than asked, with more after them, is
    /// read on to its empty page: the token past its short pages is held.
    #[tokio::test]
    async fn holdings_are_read_past_a_page_shorter_than_asked() {
        let server = indexer(storage(1000, 6), 100).await;
        let held = holdings_from(&server).await.unwrap();
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].balance_raw, 2_500_000);
        assert_eq!(server.received_requests().await.unwrap().len(), 12);
    }

    /// Holdings past the storage objects one read takes are refused rather
    /// than listed short.
    #[tokio::test]
    async fn holdings_past_the_read_bound_are_refused() {
        let server = indexer(storage(LIST_ROWS, 6), 1000).await;
        assert!(matches!(
            holdings_from(&server).await,
            Err(ApiError::Rejected(_))
        ));
        let server = indexer(storage(LIST_ROWS - 1, 6), 1000).await;
        assert_eq!(holdings_from(&server).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_holding_past_38_decimals_refuses_the_listing() {
        let error = holdings(39).await.unwrap_err().to_string();
        assert!(error.contains("precision limit (38)"), "{error}");
    }

    #[test]
    fn unknown_precision_and_network_identity_are_refused() {
        assert!(precision(&json!({"metadata":{"decimals":39}})).is_err());
        assert!(padded_address("0xnot_hex").is_err());
    }
}

#[cfg(test)]
mod paging_tests {
    use super::*;
    use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

    /// A full page of versions none of which moved an asset for the address
    /// decodes to nothing and is still not the end: its cursor is the last
    /// version read. The next page asks for versions before it, and a short
    /// page ends the history. A cursor that is not a version is refused
    /// before anything is asked.
    #[tokio::test]
    async fn an_empty_decoded_page_is_not_the_end_and_pages_on_before_its_last_version() {
        let owner = padded_address("0x12").unwrap();
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(|request: &Request| {
                let body = if request.url.path() == "/graphql" {
                    let query: Value = request.body_json().unwrap();
                    let versions: Vec<u64> = if query["variables"]["before"].is_null() {
                        (51..=100).rev().collect()
                    } else {
                        vec![50]
                    };
                    let deposit = json!({"amount": "1250000", "asset_type": "0xbeef",
                        "type": "0x1::fungible_asset::Deposit", "is_gas_fee": false,
                        "is_transaction_success": true, "metadata": {"decimals": 6}});
                    let gas = json!({"amount": "100", "asset_type": "0x1::aptos_coin::AptosCoin",
                        "type": "0x1::coin::WithdrawEvent", "is_gas_fee": true,
                        "is_transaction_success": true});
                    let rows: Vec<_> = versions
                        .into_iter()
                        .map(|version| json!({"transaction_version": version.to_string(),
                            "fungible_asset_activities": if version == 50 { json!([deposit, gas]) } else { json!([]) }}))
                        .collect();
                    json!({"data": {"account_transactions": rows}})
                } else {
                    let version = request.url.path().strip_prefix("/v1/transactions/by_version/");
                    let version: u64 = version.unwrap().parse().unwrap();
                    json!({"version": version.to_string(), "hash": format!("0x{version:064x}"),
                        "timestamp": "1700000000000000", "success": true, "sender": "0x99",
                        "replay_protection_nonce": "123"})
                };
                ResponseTemplate::new(200).set_body_json(body)
            })
            .mount(&server)
            .await;
        let indexer = AptosIndexerClient::new(Arc::new(vec![format!("{}/graphql", server.uri())]));
        let node = AptosClient::new(Arc::new(vec![format!("{}/v1", server.uri())]));

        let first = indexer
            .fetch_history_page(&owner, None, &node)
            .await
            .unwrap();
        assert!(first.items.is_empty());
        assert_eq!(first.next_cursor.as_deref(), Some("51"));
        let second = indexer
            .fetch_history_page(&owner, first.next_cursor.as_deref(), &node)
            .await
            .unwrap();
        assert_eq!(second.next_cursor, None);
        let rows: Vec<_> = second
            .items
            .iter()
            .map(|row| (row.amount.clone(), row.incoming))
            .collect();
        assert_eq!(rows, [(HistoryAmount::Decimal("1.25".into()), true)]);
        let asked: Vec<Value> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| request.url.path() == "/graphql")
            .map(|request| request.body_json::<Value>().unwrap())
            .collect();
        assert_eq!(
            asked
                .iter()
                .map(|query| query["variables"]["before"].clone())
                .collect::<Vec<_>>(),
            [Value::Null, json!("51")]
        );
        assert!(
            asked[1]["query"]
                .as_str()
                .unwrap()
                .contains("transaction_version:{_lt:$before}")
        );

        let asked_before = server.received_requests().await.unwrap().len();
        assert_eq!(
            indexer
                .fetch_history_page(&owner, Some("not-a-version"), &node)
                .await
                .unwrap_err(),
            ApiError::invalid("invalid Aptos history cursor")
        );
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            asked_before
        );
    }
}
