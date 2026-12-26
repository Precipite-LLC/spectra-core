//! The WhatsOnChain adapter for Bitcoin SV. A base URL is rooted at
//! `/v1/bsv/main` (or `/v1/bsv/test`); the paths below it:
//!
//! - `GET /address/{addr}/balance` → `{confirmed, unconfirmed}`
//! - `GET /address/{addr}/unspent/all` → `{result: [{tx_hash, tx_pos, value,
//!   height, isSpentInMempoolTx}], nextPageToken, error}`, a page at a time
//!   (`?token=` the last page's `nextPageToken`). The unpaged
//!   `/address/{addr}/unspent` stops at 1,000 outputs without saying so.
//! - `GET /tx/{hash}/hex` → a transaction's bytes, as text
//! - `POST /tx/raw`                 → body `{"txhex": "..."}` returning a txid string
//!
//! `api::utxo` decides which adapter serves a request.

use crate::api::error::ApiError;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::api::http::{HttpClient, RetryProfile, race};
use crate::api::utxo::{Txid, Utxo, UtxoBalance, UtxoHistoryEntry, UtxoStatus, UtxoTxStatus};
use crate::registry::Chain;

// ── WhatsOnChain response types

#[derive(Debug, Deserialize)]
pub(crate) struct WocBalance {
    #[serde(default)]
    pub(crate) confirmed: i64,
    #[serde(default)]
    pub(crate) unconfirmed: i64,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WocUtxo {
    pub(crate) tx_hash: String,
    pub(crate) tx_pos: u32,
    pub(crate) value: u64,
    #[serde(default)]
    pub(crate) height: i64,
    /// Whether a transaction in the mempool already spends it.
    #[serde(default, rename = "isSpentInMempoolTx")]
    pub(crate) spent_in_mempool: bool,
}

/// A page of `/address/{addr}/unspent/all`.
#[derive(Debug, Deserialize)]
struct WocUnspentPage {
    #[serde(default)]
    result: Vec<WocUtxo>,
    #[serde(default, rename = "nextPageToken")]
    next_page_token: Option<String>,
    #[serde(default)]
    error: String,
}

/// The most pages of unspent outputs one read takes, a thousand outputs
/// each; an address with more is refused rather than listed short.
const UNSPENT_PAGES: usize = 10;

/// The longest transaction read, in hex: 16 MB. Bitcoin SV limits none.
const RAW_TRANSACTION_HEX_LIMIT: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct WocHistoryItem {
    pub(crate) tx_hash: String,
    #[serde(default)]
    pub(crate) height: i64,
}

/// Full tx JSON returned by WoC `/tx/hash/{hash}`. Only the fields we
/// actually use are modeled — `#[serde(default)]` lets unknown/missing
/// fields fall through cleanly.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct WocTxDetail {
    #[serde(default)]
    pub(crate) txid: String,
    #[serde(default)]
    pub(crate) time: Option<u64>,
    #[serde(default)]
    pub(crate) blocktime: Option<u64>,
    #[serde(default)]
    pub(crate) blockheight: Option<i64>,
    #[serde(default)]
    pub(crate) vin: Vec<WocTxVin>,
    #[serde(default)]
    pub(crate) vout: Vec<WocTxVout>,
}

/// An input names the output it spends; WoC gives neither its address nor
/// its value.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct WocTxVin {
    #[serde(skip)]
    pub(crate) resolved_output: Option<WocTxVout>,
    #[serde(default)]
    pub(crate) txid: String,
    #[serde(default)]
    pub(crate) vout: u32,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct WocTxVout {
    /// Satoshis, from the number of BSV WoC writes.
    #[serde(default, deserialize_with = "crate::api::coin_amount::satoshis")]
    pub(crate) value: u64,
    #[serde(default)]
    pub(crate) n: u32,
    #[serde(default)]
    #[serde(rename = "scriptPubKey")]
    pub(crate) script_pub_key: Option<WocTxVoutScriptPubKey>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct WocTxVoutScriptPubKey {
    #[serde(default)]
    pub(crate) addresses: Option<Vec<String>>,
}

// ── Public result types

// ── Client

pub struct WhatsonchainClient {
    pub(crate) endpoints: std::sync::Arc<Vec<String>>,
    pub(crate) client: std::sync::Arc<HttpClient>,
}

impl WhatsonchainClient {
    pub fn new(endpoints: std::sync::Arc<Vec<String>>) -> Self {
        Self {
            endpoints,
            client: HttpClient::shared(),
        }
    }

    pub(crate) async fn get<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
    ) -> Result<T, ApiError> {
        self.client.get_path(&self.endpoints, path).await
    }
}
// BSV fetch paths (WhatsOnChain REST): balance, UTXOs, history (with per-tx
// enrichment), and tx status.

impl WhatsonchainClient {
    /// Whether every base URL named `chain`'s network
    /// ([`named_as`](crate::api::network::named_as)): `GET /chain/info`'s
    /// `chain`. WhatsOnChain serves Bitcoin SV alone.
    pub(crate) async fn verify_network(&self, chain: Chain) -> Result<bool, ApiError> {
        #[derive(Deserialize)]
        struct Info {
            chain: Option<String>,
            #[serde(rename = "blocks")]
            _blocks: serde::de::IgnoredAny,
        }
        let expected = if chain.is_testnet() { "test" } else { "main" };
        if self.endpoints.is_empty() {
            return Err(ApiError::NoEndpoint);
        }
        let mut all = true;
        for url in self.endpoints.iter() {
            let named = self
                .client
                .get_path(std::slice::from_ref(url), "/chain/info")
                .await
                .map(|info: Info| info.chain);
            all &= crate::api::network::named_as(chain, url, named, expected)?;
        }
        Ok(all)
    }

    /// The height of the chain's tip: `GET /chain/info`'s block count.
    pub(crate) async fn fetch_tip_height(&self) -> Result<u64, ApiError> {
        #[derive(serde::Deserialize)]
        struct Info {
            blocks: u64,
        }
        Ok(self.get::<Info>("/chain/info").await?.blocks)
    }

    pub(crate) async fn has_activity(&self, address: &str) -> Result<bool, ApiError> {
        let balance = self.fetch_balance(address).await?;
        if balance.confirmed_sats > 0 || balance.unconfirmed_sats != 0 {
            return Ok(true);
        }
        // Only the history index is needed; never enrich every transaction.
        let list: Vec<WocHistoryItem> = self.get(&format!("/address/{address}/history")).await?;
        Ok(!list.is_empty())
    }

    /// The confirmed balance and the mempool's net change to it.
    pub async fn fetch_balance(&self, address: &str) -> Result<UtxoBalance, ApiError> {
        let bal: WocBalance = self.get(&format!("/address/{address}/balance")).await?;
        Ok(UtxoBalance {
            confirmed_sats: bal.confirmed.max(0) as u64,
            unconfirmed_sats: bal.unconfirmed,
        })
    }

    /// Every unspent output, the mempool's included and those a mempool
    /// transaction already spends left out, read page by page from one
    /// node to the page that names no next one.
    pub async fn fetch_utxos(&self, address: &str) -> Result<Vec<Utxo>, ApiError> {
        race(&self.endpoints, |base| async move {
            let base = base.trim_end_matches('/');
            let mut utxos = Vec::new();
            let mut seen = std::collections::HashSet::new();
            let mut token: Option<String> = None;
            for _ in 0..UNSPENT_PAGES {
                let continuation = token
                    .as_deref()
                    .map(|token| format!("?token={}", crate::api::history_page::query_value(token)))
                    .unwrap_or_default();
                let page: WocUnspentPage = self
                    .client
                    .get_json(
                        &format!("{base}/address/{address}/unspent/all{continuation}"),
                        RetryProfile::ChainRead,
                    )
                    .await?;
                if !page.error.is_empty() {
                    return Err(ApiError::rejected(page.error));
                }
                for utxo in page.result {
                    if !seen.insert((utxo.tx_hash.clone(), utxo.tx_pos)) {
                        return Err(ApiError::decode("WhatsOnChain: an output listed twice"));
                    }
                    if !utxo.spent_in_mempool {
                        utxos.push(Utxo {
                            txid: utxo.tx_hash,
                            vout: utxo.tx_pos,
                            value: utxo.value,
                            status: UtxoStatus {
                                confirmed: utxo.height > 0,
                                block_height: (utxo.height > 0).then_some(utxo.height as u64),
                            },
                        });
                    }
                }
                match page.next_page_token.filter(|next| !next.is_empty()) {
                    None => return Ok(utxos),
                    Some(next) if token.as_ref() == Some(&next) => {
                        return Err(ApiError::decode("WhatsOnChain: a page repeated its token"));
                    }
                    Some(next) => token = Some(next),
                }
            }
            Err(ApiError::rejected(format!(
                "WhatsOnChain lists more unspent outputs than the {} one read takes",
                UNSPENT_PAGES * 1000
            )))
        })
        .await
    }

    /// A page of transactions for `address` via WhatsOnChain.
    ///
    /// WoC exposes `/address/{addr}/history` as a flat list of
    /// `{tx_hash, height}` entries. To populate amounts and timestamps we
    /// issue a sequential `/tx/hash/{hash}` fetch per entry.
    pub async fn fetch_history_page(
        &self,
        address: &str,
        cursor: Option<&str>,
    ) -> Result<crate::api::HistoryPage<UtxoHistoryEntry>, ApiError> {
        #[derive(Default, Serialize, Deserialize)]
        struct Cursor {
            pending: Vec<WocHistoryItem>,
            confirmed_started: bool,
            token: Option<String>,
        }
        #[derive(Deserialize)]
        struct Index {
            result: Vec<WocHistoryItem>,
            #[serde(default, rename = "nextPageToken")]
            next: Option<String>,
            #[serde(default)]
            error: String,
        }
        let mut position: Cursor = cursor
            .map(serde_json::from_str)
            .transpose()?
            .unwrap_or_default();
        if cursor.is_none() {
            let index: Index = self
                .get(&format!("/address/{address}/unconfirmed/history"))
                .await?;
            if !index.error.is_empty() {
                return Err(ApiError::Rejected(index.error));
            }
            position.pending = index.result;
        }
        let (list, more) = if !position.pending.is_empty() {
            let count = position.pending.len().min(50);
            (position.pending.drain(..count).collect::<Vec<_>>(), true)
        } else {
            let continuation = position
                .token
                .as_ref()
                .map(|token| format!("&token={}", crate::api::history_page::query_value(token)))
                .unwrap_or_default();
            let (index, headers): (Index, _) = race(&self.endpoints, |base| {
                let continuation = &continuation;
                async move { self.client.get_json_with_response_headers(&format!("{}/address/{address}/confirmed/history?limit=50&order=desc{continuation}", base.trim_end_matches('/')), RetryProfile::ChainRead).await }
            }).await?;
            if !index.error.is_empty() {
                return Err(ApiError::Rejected(index.error));
            }
            let next = index.next.or_else(|| {
                headers
                    .get("next-page")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string)
            });
            if next.is_some() && next == position.token {
                return Err(ApiError::Decode(
                    "WhatsOnChain repeated its history cursor".into(),
                ));
            }
            if index.result.len() == 50 && next.is_none() {
                return Err(ApiError::Decode(
                    "WhatsOnChain full history page omitted its continuation".into(),
                ));
            }
            let more = next.is_some();
            position.confirmed_started = true;
            position.token = next;
            (index.result, more)
        };
        let mut details = Vec::with_capacity(list.len());
        let mut previous = std::collections::HashMap::<String, WocTxDetail>::new();
        for item in list {
            let mut tx: WocTxDetail = self.get(&format!("/tx/hash/{}", item.tx_hash)).await?;
            for input in &mut tx.vin {
                if input.txid.is_empty() {
                    continue;
                } // coinbase
                if !previous.contains_key(&input.txid) {
                    if previous.len() >= 256 {
                        return Err(ApiError::Rejected(
                            "WhatsOnChain history page exceeds 256 previous transactions".into(),
                        ));
                    }
                    let parent = self.get(&format!("/tx/hash/{}", input.txid)).await?;
                    previous.insert(input.txid.clone(), parent);
                }
                let parent = &previous[&input.txid];
                let output = parent
                    .vout
                    .iter()
                    .find(|output| output.n == input.vout)
                    .ok_or_else(|| {
                        ApiError::Decode("WhatsOnChain previous outpoint missing".into())
                    })?;
                input.resolved_output = Some(output.clone());
            }
            details.push((item, tx));
        }
        let next_cursor = more.then(|| serde_json::to_string(&position)).transpose()?;
        Ok(crate::api::HistoryPage {
            items: bsv_history_from_details(details, address)?,
            next_cursor,
            truncated_before: None,
        })
    }

    /// A transaction's bytes: `GET /tx/{txid}/hex`, as text.
    pub(crate) async fn fetch_raw_transaction(&self, txid: Txid) -> Result<Vec<u8>, ApiError> {
        race(&self.endpoints, |base| async move {
            let url = format!("{}/tx/{txid}/hex", base.trim_end_matches('/'));
            let text = self
                .client
                .get_bytes(&url, RAW_TRANSACTION_HEX_LIMIT)
                .await?;
            Ok(hex::decode(text.trim_ascii())?)
        })
        .await
    }

    /// Fetch confirmation status for a single txid via WoC `/tx/hash/{txid}`.
    pub async fn fetch_tx_status(&self, txid: &str) -> Result<UtxoTxStatus, ApiError> {
        let txid = txid.to_string();
        race(&self.endpoints, |base| {
            let client = self.client.clone();
            let txid = txid.clone();
            async move {
                let url = format!("{}/tx/hash/{}", base.trim_end_matches('/'), txid);
                let tx: WocTxDetail = client.get_json(&url, RetryProfile::ChainRead).await?;
                let confirmed = tx.blockheight.map(|h| h >= 0).unwrap_or(false);
                let block_height = tx.blockheight.filter(|&h| h >= 0).map(|h| h as u64);
                let block_time = tx.blocktime.or(tx.time);
                Ok(UtxoTxStatus {
                    txid: txid.clone(),
                    confirmed,
                    block_height,
                    block_time,
                    confirmations: None,
                })
            }
        })
        .await
    }
}

/// Each transaction's net effect on `address`: the outputs paying it less
/// the outputs of its own that the transaction spends.
///
/// WoC's inputs carry no address or value, only the output they spend, so an
/// input is the address's when it spends an output the address received in
/// this same history. Without that, no input was ever recognized: a send
/// with change read as receiving the change, and one without read as 0.
fn bsv_history_from_details(
    details: Vec<(WocHistoryItem, WocTxDetail)>,
    address: &str,
) -> Result<Vec<UtxoHistoryEntry>, ApiError> {
    let pays_address = |vout: &WocTxVout| {
        vout.script_pub_key
            .as_ref()
            .and_then(|spk| spk.addresses.as_ref())
            .is_some_and(|addrs| addrs.iter().any(|a| a == address))
    };
    let owned: std::collections::HashMap<(String, u32), u64> = details
        .iter()
        .flat_map(|(item, tx)| {
            let txid = if tx.txid.is_empty() {
                &item.tx_hash
            } else {
                &tx.txid
            };
            tx.vout
                .iter()
                .filter(|vout| pays_address(vout))
                .map(move |vout| ((txid.clone(), vout.n), vout.value))
        })
        .collect();
    let entries: Result<Vec<Option<UtxoHistoryEntry>>, ApiError> = details
        .into_iter()
        .map(|(item, tx)| {
            let received = tx.vout.iter().filter(|v| pays_address(v)).map(|v| v.value);
            let spent = tx.vin.iter().filter_map(|vin| match &vin.resolved_output {
                Some(output) => pays_address(output).then_some(output.value),
                None => owned.get(&(vin.txid.clone(), vin.vout)).copied(),
            });
            let net_sats =
                crate::api::history_page::net_change(received, spent, "WhatsOnChain history")?;
            let block_height = Some(tx.blockheight.unwrap_or(item.height))
                .filter(|height| *height > 0)
                .map(|height| height as u64);
            let block_time = crate::api::time::history_time(
                block_height.is_some(),
                tx.blocktime.or(tx.time),
                &item.tx_hash,
            )?;
            Ok((net_sats != 0).then_some(UtxoHistoryEntry {
                txid: item.tx_hash,
                confirmed: block_height.is_some(),
                block_height,
                block_time,
                net_sats,
                fee_sats: None,
            }))
        })
        .collect();
    Ok(entries?.into_iter().flatten().collect())
}

impl WhatsonchainClient {
    pub async fn broadcast_raw_tx(&self, hex_tx: &str) -> Result<String, ApiError> {
        let hex = hex_tx.to_string();
        race(&self.endpoints, |base| {
            let client = self.client.clone();
            let hex = hex.clone();
            let url = format!("{}/tx/raw", base.trim_end_matches('/'));
            async move {
                // WhatsOnChain /tx/raw expects `{"txhex": "<hex>"}` and
                // responds with a bare JSON string containing the txid.
                let body = json!({ "txhex": hex });
                let txid: String = client
                    .post_json(&url, &body, RetryProfile::ChainWrite)
                    .await?;
                Ok(txid.trim().trim_matches('"').to_string())
            }
        })
        .await
    }
}

#[cfg(test)]
mod history_tests {
    use super::*;

    const ME: &str = "1KGHhLTQaPr4LErrvbAuGE62yPpDoRwrob";
    const THEM: &str = "14oJKtCNjEM7Sx4eFReaiHfqRFVVLDNBMG";

    fn detail(
        txid: &str,
        vin: serde_json::Value,
        vout: serde_json::Value,
    ) -> (WocHistoryItem, WocTxDetail) {
        let tx: WocTxDetail = serde_json::from_value(
            serde_json::json!({"txid": txid, "vin": vin, "vout": vout, "blocktime": 1}),
        )
        .unwrap();
        (
            WocHistoryItem {
                tx_hash: txid.into(),
                height: 1,
            },
            tx,
        )
    }
    fn out(n: u32, value: f64, to: &str) -> serde_json::Value {
        serde_json::json!({"value": value, "n": n, "scriptPubKey": {"addresses": [to]}})
    }

    /// WoC `/tx/hash` shapes: inputs name only the output they spend.
    #[test]
    fn a_send_spends_the_addresses_own_outputs() {
        let details = vec![
            detail(
                "fund",
                serde_json::json!([{"txid": "x", "vout": 0}]),
                serde_json::json!([out(0, 1.0, ME)]),
            ),
            detail(
                "send",
                serde_json::json!([{"txid": "fund", "vout": 0}]),
                serde_json::json!([out(0, 0.6, THEM), out(1, 0.3999, ME)]),
            ),
            detail(
                "sweep",
                serde_json::json!([{"txid": "send", "vout": 1}]),
                serde_json::json!([out(0, 0.3998, THEM)]),
            ),
        ];
        let entries = bsv_history_from_details(details, ME).unwrap();
        let got: Vec<(&str, i64, bool)> = entries
            .iter()
            .map(|e| (e.txid.as_str(), e.net_sats, e.net_sats > 0))
            .collect();
        assert_eq!(
            got,
            [
                ("fund", 100_000_000, true),
                ("send", -60_010_000, false),
                ("sweep", -39_990_000, false)
            ]
        );
    }

    /// An output that is not a whole number of satoshis fails the answer
    /// rather than reading as 0.
    #[test]
    fn an_amount_that_is_not_whole_satoshis_is_refused() {
        for value in ["0.123456789", "-1"] {
            let read = serde_json::from_str::<WocTxDetail>(&format!(
                r#"{{"txid": "a", "vout": [{{"value": {value}, "n": 0}}]}}"#
            ));
            assert!(read.is_err(), "{value}");
        }
    }

    /// Outputs whose total overflows a satoshi count are refused rather than
    /// panicking.
    #[test]
    fn amounts_that_overflow_are_refused() {
        let details = vec![detail(
            "fund",
            serde_json::json!([{"txid": "x", "vout": 0}]),
            serde_json::json!([out(0, 90_000_000_000.0, ME), out(1, 90_000_000_000.0, ME)]),
        )];
        assert!(bsv_history_from_details(details, ME).is_err());
    }
}

#[cfg(test)]
mod unspent_tests {
    use super::*;
    use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::path};

    const ADDRESS: &str = "holder";

    /// WhatsOnChain holding `count` unspent outputs, answering
    /// `/unspent/all` as it pages: at most `per_page` a page, each naming
    /// the next by `nextPageToken` until the last. Output 3 is spent by a
    /// mempool transaction; output 4 is in the mempool itself. `endless`
    /// names the same next page past the last.
    async fn woc(count: usize, per_page: usize, endless: bool) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(path(format!("/address/{ADDRESS}/unspent/all")))
            .respond_with(move |request: &Request| {
                let start: usize = request
                    .url
                    .query_pairs()
                    .find(|(key, _)| key == "token")
                    .map_or(0, |(_, token)| {
                        token.strip_prefix("next/").unwrap().parse().unwrap()
                    });
                let end = (start + per_page).min(count);
                let result: Vec<_> = (start..end)
                    .map(|n| {
                        serde_json::json!({"height": if n == 4 { 0 } else { 800_000 },
                            "tx_pos": n % 2, "tx_hash": format!("{:064x}", n / 2),
                            "value": n + 1, "isSpentInMempoolTx": n == 3,
                            "status": if n == 4 { "unconfirmed" } else { "confirmed" }})
                    })
                    .collect();
                let mut page =
                    serde_json::json!({"address": ADDRESS, "script": "", "result": result, "error": ""});
                if end < count || endless {
                    page["nextPageToken"] = format!("next/{end}").into();
                }
                ResponseTemplate::new(200).set_body_json(page)
            })
            .mount(&server)
            .await;
        server
    }

    fn client(server: &MockServer) -> WhatsonchainClient {
        WhatsonchainClient::new(std::sync::Arc::new(vec![server.uri()]))
    }

    /// An address's outputs past the 1,000 a page holds, or past a page
    /// shorter than that, are read to the page naming no next one; an
    /// output a mempool transaction spends is not spendable.
    #[tokio::test]
    async fn every_page_of_unspent_outputs_is_read() {
        for per_page in [1000, 300] {
            let server = woc(2_500, per_page, false).await;
            let utxos = client(&server).fetch_utxos(ADDRESS).await.unwrap();
            assert_eq!(utxos.len(), 2_499, "{per_page}");
            assert!(utxos.iter().all(|utxo| utxo.value != 4));
            let pending = utxos.iter().find(|utxo| utxo.value == 5).unwrap();
            assert!(!pending.status.confirmed);
            assert_eq!(utxos.last().unwrap().value, 2_500);
        }
    }

    /// More outputs than one read takes are refused rather than listed
    /// short, and so is a page naming the page just read as the next.
    #[tokio::test]
    async fn unspent_outputs_past_the_bound_are_refused() {
        let server = woc(UNSPENT_PAGES * 1000 + 1, 1000, false).await;
        assert!(matches!(
            client(&server).fetch_utxos(ADDRESS).await,
            Err(ApiError::Rejected(_))
        ));
        let server = woc(UNSPENT_PAGES * 1000, 1000, false).await;
        assert_eq!(
            client(&server).fetch_utxos(ADDRESS).await.unwrap().len(),
            UNSPENT_PAGES * 1000 - 1
        );
        let server = woc(10, 1000, true).await;
        assert!(matches!(
            client(&server).fetch_utxos(ADDRESS).await,
            Err(ApiError::Decode(_))
        ));
    }
}
