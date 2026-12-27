//! The UTXO family's client: one set of answers over every indexer API a
//! chain speaks — Esplora, Blockbook, BlockCypher, WhatsOnChain, BCH REST,
//! Chronik, UniSat's Open API and BitPay's Insight.
//!
//! Every request goes to every endpoint at once, whatever its API, and the
//! first success answers. For that to be the same answer whichever endpoint
//! wins, every adapter reports in the types below and with one meaning: a
//! balance is the confirmed balance, a UTXO list includes the mempool's
//! outputs, and history is newest first.

use crate::api::error::{ApiError, OrDecode};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::api::endpoint::{Endpoint, EndpointApi};
use crate::api::http::{HttpClient, first_success};
use crate::api::{
    bch_rest_v2::BchRestClient, blockbook::BlockbookClient, blockcypher::BlockcypherClient,
    chronik::ChronikClient, esplora::EsploraClient, insight::InsightClient,
    unisat_open_api::UnisatOpenApiClient, whatsonchain::WhatsonchainClient,
};
use crate::registry::Chain;
use crate::registry::cash_token::{CashToken, PREFIX_TOKEN};

/// A transaction id: 32 bytes in the order explorers display them, always
/// spelled in lowercase hex. Parsing accepts either case, so two spellings of
/// one transaction are one value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct Txid([u8; 32]);

impl Txid {
    /// The bytes as the Bitcoin family carries them in an outpoint: reversed
    /// from display order.
    pub(crate) fn wire_bytes(&self) -> [u8; 32] {
        let mut bytes = self.0;
        bytes.reverse();
        bytes
    }

    /// The bytes in display order, as Kaspa carries them.
    pub(crate) fn display_bytes(&self) -> [u8; 32] {
        self.0
    }
}

impl std::str::FromStr for Txid {
    type Err = hex::FromHexError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        <[u8; 32] as hex::FromHex>::from_hex(text).map(Self)
    }
}

impl From<bitcoin::Txid> for Txid {
    fn from(txid: bitcoin::Txid) -> Self {
        use bitcoin::hashes::Hash;
        let mut bytes = txid.to_byte_array();
        bytes.reverse();
        Self(bytes)
    }
}

impl From<Txid> for bitcoin::Txid {
    fn from(txid: Txid) -> Self {
        use bitcoin::hashes::Hash;
        Self::from_byte_array(txid.wire_bytes())
    }
}

impl std::fmt::Display for Txid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

impl Serialize for Txid {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Txid {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// An output to spend: its outpoint, amount and script field, which on
/// Bitcoin Cash holds the CashToken it carries before its script.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct UtxoInput {
    pub txid: Txid,
    pub vout: u32,
    pub value: u64,
    pub script_pubkey: Vec<u8>,
}

#[cfg(test)]
impl UtxoInput {
    /// A fixture input, its txid in hex.
    pub(crate) fn fixture(txid: &str, vout: u32, value: u64, script_pubkey: Vec<u8>) -> Self {
        Self {
            txid: txid.parse().expect("fixture txid"),
            vout,
            value,
            script_pubkey,
        }
    }
}

// ── Answers

/// An unspent output. The field names are Esplora's, which answers in this
/// shape directly.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Utxo {
    pub txid: String,
    pub vout: u32,
    pub status: UtxoStatus,
    pub value: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UtxoStatus {
    pub confirmed: bool,
    pub block_height: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UtxoBalance {
    /// Confirmed balance in the coin's smallest unit.
    pub confirmed_sats: u64,
    /// The mempool's net change to it; negative while a spend is pending.
    pub unconfirmed_sats: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UtxoHistoryEntry {
    pub txid: String,
    pub confirmed: bool,
    pub block_height: Option<u64>,
    pub block_time: Option<u64>,
    /// Net change for the watched address (positive = received, negative =
    /// sent).
    pub net_sats: i64,
    pub fee_sats: Option<u64>,
}

impl UtxoHistoryEntry {
    /// The address's net change says which way the transaction went.
    pub(crate) fn history_entry(self) -> Option<crate::api::history_page::HistoryEntry> {
        Some(crate::api::history_page::HistoryEntry {
            txid: self.txid,
            contract: None,
            amount: crate::api::history_page::HistoryAmount::signed_units(self.net_sats),
            incoming: self.net_sats >= 0,
            outcome: if self.confirmed {
                crate::api::history_page::HistoryOutcome::Confirmed
            } else {
                crate::api::history_page::HistoryOutcome::Pending
            },
            block_height: self.block_height.and_then(|h| i64::try_from(h).ok()),
            timestamp: self.block_time.map(|t| t as f64),
            counterparty: String::new(),
        })
    }
}

/// A fee rate in satoshis (or the coin's smallest unit) per 1,000 virtual
/// bytes, the whole number a node keeps one in (Bitcoin Core's `CFeeRate`):
/// a rate under one a virtual byte is kept as it is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FeeRate {
    sats_per_kvb: u64,
}

impl FeeRate {
    /// `None` for a rate of zero, which is no estimate.
    pub(crate) fn per_kvb(sats: u64) -> Option<Self> {
        (sats > 0).then_some(Self { sats_per_kvb: sats })
    }

    /// A rate an indexer states per virtual byte as a JSON number. electrs
    /// multiplies its node's coins per 1,000 bytes by 100,000 in floating
    /// point, so 51 is served as 51.00000000000001: the nearest whole number
    /// per 1,000 bytes is the node's own.
    pub(crate) fn from_vbyte_number(rate: f64) -> Option<Self> {
        let per_kvb = (rate * 1000.0).round();
        (per_kvb.is_finite() && per_kvb >= 1.0 && per_kvb < u64::MAX as f64)
            .then_some(per_kvb as u64)
            .and_then(Self::per_kvb)
    }

    /// Whole satoshis per virtual byte, rounded up: the unit a send is
    /// priced and reviewed in. Down would pay less than the estimate, and
    /// nothing at all below one.
    pub(crate) fn whole_sats_per_vbyte(self) -> u64 {
        self.sats_per_kvb.div_ceil(1000)
    }
}

/// An unspent output read from its transaction, whose bytes hash to the
/// outpoint's txid: its amount and script are the transaction's, whatever
/// the indexer listed.
#[derive(Debug, Clone)]
pub(crate) struct VerifiedOutput {
    pub input: UtxoInput,
    /// Whether the output is in a block; the indexer's word.
    pub confirmed: bool,
    /// The block it is in, where the indexer says.
    pub block_height: Option<u64>,
    /// Whether a minting or coinstake reward is old enough to spend; any
    /// other output always is.
    pub mature: bool,
}

/// A transaction spending an output of another, or of one of its spenders,
/// as indexers list it: what a replacement of the first evicts with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Descendant {
    pub txid: Txid,
    /// The transactions of the walk, the first one included, whose outputs
    /// it spends.
    pub spends: std::collections::BTreeSet<Txid>,
    /// Whether it is in a block, which puts the first one there too.
    pub confirmed: bool,
}

/// A transaction's confirmation status.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UtxoTxStatus {
    pub txid: String,
    pub confirmed: bool,
    pub block_height: Option<u64>,
    pub block_time: Option<u64>,
    /// Number of confirmations, where the indexer reports it.
    pub confirmations: Option<u64>,
}

// ── Client

pub struct UtxoClient {
    chain: Chain,
    endpoints: Vec<Endpoint>,
}

/// One endpoint, behind the adapter for its API.
enum Adapter {
    Esplora(EsploraClient),
    Blockbook(BlockbookClient),
    Blockcypher(BlockcypherClient),
    Whatsonchain(WhatsonchainClient),
    BchRest(BchRestClient),
    Chronik(ChronikClient),
    Unisat(UnisatOpenApiClient),
    Insight(InsightClient),
}

impl UtxoClient {
    pub fn new(chain: Chain, endpoints: Vec<Endpoint>) -> Self {
        Self { chain, endpoints }
    }

    fn adapter(&self, endpoint: &Endpoint) -> Result<Adapter, ApiError> {
        let url = Arc::new(vec![endpoint.url.clone()]);
        Ok(match endpoint.api {
            EndpointApi::Esplora => Adapter::Esplora(EsploraClient::new(HttpClient::shared(), url)),
            EndpointApi::Blockbook => Adapter::Blockbook(BlockbookClient::new(url, self.chain)),
            EndpointApi::Blockcypher => Adapter::Blockcypher(BlockcypherClient::new(url)),
            EndpointApi::Whatsonchain => Adapter::Whatsonchain(WhatsonchainClient::new(url)),
            EndpointApi::BchRestV2 => Adapter::BchRest(BchRestClient::new(url)),
            EndpointApi::Chronik => Adapter::Chronik(ChronikClient::new(url, self.chain)),
            EndpointApi::UnisatOpenApi => {
                Adapter::Unisat(UnisatOpenApiClient::new(url, self.chain))
            }
            EndpointApi::Insight => Adapter::Insight(InsightClient::new(url)),
            api => {
                return Err(ApiError::InvalidInput(format!(
                    "{} is not a UTXO indexer",
                    api.as_str()
                )));
            }
        })
    }

    /// Ask every endpoint at once; the first success answers.
    async fn race<T, F, Fut>(&self, request: F) -> Result<T, ApiError>
    where
        F: Fn(Adapter) -> Fut,
        Fut: std::future::Future<Output = Result<T, ApiError>>,
    {
        let request = &request;
        first_success(self.endpoints.iter().map(|endpoint| {
            let adapter = self.adapter(endpoint);
            async move { request(adapter?).await }
        }))
        .await
    }

    /// Has this address ever been used on chain?
    pub async fn has_activity(&self, address: &str) -> Result<bool, ApiError> {
        self.race(|adapter| async move {
            match adapter {
                Adapter::Esplora(c) => c.has_activity(address).await,
                Adapter::Blockbook(c) => c.has_activity(address).await,
                Adapter::Blockcypher(c) => c.has_activity(address).await,
                Adapter::Whatsonchain(c) => c.has_activity(address).await,
                Adapter::BchRest(c) => c.has_activity(address).await,
                Adapter::Chronik(c) => c.has_activity(address).await,
                Adapter::Unisat(c) => c.has_activity(address).await,
                Adapter::Insight(c) => c.has_activity(address).await,
            }
        })
        .await
    }

    /// The confirmed balance and the mempool's net change to it. Where
    /// outputs carry CashTokens, what those outputs hold is left out: no
    /// payment of the coin spends them. The same endpoint lists them.
    pub async fn fetch_balance(&self, address: &str) -> Result<UtxoBalance, ApiError> {
        let chain = self.chain;
        self.race(|adapter| async move {
            let balance = match &adapter {
                Adapter::Esplora(c) => c.fetch_balance(address).await,
                Adapter::Blockbook(c) => c.fetch_balance(address).await,
                Adapter::Blockcypher(c) => c.fetch_balance(address).await,
                Adapter::Whatsonchain(c) => c.fetch_balance(address).await,
                Adapter::BchRest(c) => c.fetch_balance(address).await,
                Adapter::Chronik(c) => c.fetch_balance(address).await,
                Adapter::Unisat(c) => c.fetch_balance(address).await,
                Adapter::Insight(c) => c.fetch_balance(address).await,
            }?;
            if chain.carries_cash_tokens() {
                adapter.without_cash_tokens(chain, address, balance).await
            } else {
                Ok(balance)
            }
        })
        .await
    }

    /// The height of the chain's tip, which an output's confirmations count to.
    pub async fn fetch_tip_height(&self) -> Result<u64, ApiError> {
        self.race(|adapter| async move { adapter.fetch_tip_height().await })
            .await
    }

    /// The hash of the block at `height`, in lowercase hex as explorers
    /// write it: what a network's identity is checked by, and what MWEB
    /// anchors its light client to.
    pub(crate) async fn fetch_block_hash(&self, height: u64) -> Result<String, ApiError> {
        let hash = self
            .race(|adapter| async move {
                match adapter {
                    Adapter::Esplora(c) => c.fetch_block_hash(height).await,
                    Adapter::Blockbook(c) => c.fetch_block_hash(height).await,
                    Adapter::Blockcypher(c) => c.fetch_block_hash(height).await,
                    Adapter::Chronik(c) => c.fetch_block_hash(height).await,
                    Adapter::Unisat(c) => c.fetch_block_hash(height).await,
                    Adapter::Insight(c) => c.fetch_block_hash(height).await,
                    Adapter::Whatsonchain(_) | Adapter::BchRest(_) => Err(ApiError::invalid(
                        "This indexer does not name blocks by height",
                    )),
                }
            })
            .await?;
        let hash = hash.trim().to_ascii_lowercase();
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ApiError::decode("block hash"));
        }
        Ok(hash)
    }

    /// Refuse unless every endpoint names the network's
    /// [`Chain::identity_block`].
    pub(crate) async fn verify_network(&self) -> Result<(), ApiError> {
        let (height, expected) = self.chain.identity_block()?;
        if self.endpoints.is_empty() {
            return Err(ApiError::NoEndpoint);
        }
        for endpoint in &self.endpoints {
            let single = UtxoClient::new(self.chain, vec![endpoint.clone()]);
            if single.fetch_block_hash(height).await? != expected {
                return Err(ApiError::wrong_network(format!(
                    "{} is not on the {} network",
                    endpoint.url,
                    self.chain.chain_display_name()
                )));
            }
        }
        Ok(())
    }

    /// Whether [`Self::fetch_utxos`] lists an output that carries an
    /// inscription: not where UniSat may answer it.
    pub(crate) fn lists_inscribed_outputs(&self) -> bool {
        self.endpoints
            .iter()
            .all(|endpoint| endpoint.api != EndpointApi::UnisatOpenApi)
    }

    pub async fn fetch_utxos(&self, address: &str) -> Result<Vec<Utxo>, ApiError> {
        self.race(|adapter| async move { adapter.fetch_utxos(address).await })
            .await
    }

    /// An address's unspent outputs, each read from its transaction, whose
    /// bytes must hash to the outpoint's txid: an output the indexer lists
    /// with another amount than its transaction pays is refused, and its
    /// script is the transaction's. A minting or coinstake reward is mature
    /// once it has the network's [`Chain::generated_output_maturity`]
    /// confirmations. One endpoint answers the list and its transactions.
    pub(crate) async fn fetch_verified_outputs(
        &self,
        address: &str,
    ) -> Result<Vec<VerifiedOutput>, ApiError> {
        let chain = self.chain;
        self.race(|adapter| async move { adapter.verified_outputs(chain, address).await })
            .await
    }

    /// The fungible CashTokens of `address`'s unspent outputs that hold no
    /// NFT: each output's category and amount, in the mempool or a block.
    pub(crate) async fn fetch_cash_tokens(
        &self,
        address: &str,
    ) -> Result<Vec<CashToken>, ApiError> {
        let chain = self.chain;
        let script = crate::derivation::utxo_address::parse_utxo_address(chain, address)
            .map_err(ApiError::invalid)?
            .script_pubkey();
        let outputs = self
            .race(|adapter| async move { adapter.cash_token_outputs(chain, address).await })
            .await?;
        Ok(outputs
            .iter()
            .filter_map(|(_, field)| match CashToken::read(field) {
                Ok((Some(token), locking)) if locking == script && token.nft.is_none() => {
                    Some(token)
                }
                _ => None,
            })
            .collect())
    }

    pub async fn fetch_history_page(
        &self,
        address: &str,
        cursor: Option<&str>,
    ) -> Result<crate::api::HistoryPage<UtxoHistoryEntry>, ApiError> {
        #[derive(Serialize, Deserialize)]
        struct Cursor {
            api: EndpointApi,
            endpoint: String,
            after: String,
        }
        let position: Option<Cursor> = cursor.map(serde_json::from_str).transpose()?;
        first_success(
            self.endpoints
                .iter()
                .filter(|endpoint| {
                    position.as_ref().is_none_or(|value| {
                        value.api == endpoint.api && value.endpoint == endpoint.url
                    })
                })
                .map(|endpoint| {
                    let adapter = self.adapter(endpoint);
                    let after = position.as_ref().map(|value| value.after.as_str());
                    async move {
                        let mut page = match adapter? {
                            Adapter::Esplora(client) => {
                                let items = client.fetch_history(address, after).await?;
                                // Instances page by 25 (Blockstream) or 50
                                // (mempool.space): any confirmed row may have
                                // more after it, and an empty page ends.
                                let next_cursor = items
                                    .iter()
                                    .rev()
                                    .find(|row| row.confirmed)
                                    .map(|row| row.txid.clone());
                                crate::api::HistoryPage {
                                    items,
                                    next_cursor,
                                    truncated_before: None,
                                }
                            }
                            Adapter::Blockbook(client) => {
                                client.fetch_history_page(address, after).await?
                            }
                            Adapter::Blockcypher(client) => {
                                client.fetch_history_page(address, after).await?
                            }
                            Adapter::Whatsonchain(client) => {
                                client.fetch_history_page(address, after).await?
                            }
                            Adapter::BchRest(client) => {
                                client.fetch_history_page(address, after).await?
                            }
                            Adapter::Chronik(client) => {
                                client.fetch_history_page(address, after).await?
                            }
                            Adapter::Unisat(client) => {
                                client.fetch_history_page(address, after).await?
                            }
                            Adapter::Insight(client) => {
                                client.fetch_history_page(address, after).await?
                            }
                        };
                        page.items.sort_by_key(|row| {
                            std::cmp::Reverse(if row.confirmed {
                                row.block_height.unwrap_or(0)
                            } else {
                                u64::MAX
                            })
                        });
                        page.next_cursor = page
                            .next_cursor
                            .map(|after| {
                                serde_json::to_string(&Cursor {
                                    api: endpoint.api,
                                    endpoint: endpoint.url.clone(),
                                    after,
                                })
                            })
                            .transpose()?;
                        Ok(page)
                    }
                }),
        )
        .await
    }

    /// The fee rate for a `confirmation_target` in blocks. WhatsOnChain, BCH
    /// REST, Chronik, UniSat's indexer and Insight report none.
    pub async fn fetch_fee_rate(&self, confirmation_target: u32) -> Result<FeeRate, ApiError> {
        self.race(|adapter| async move {
            match adapter {
                Adapter::Esplora(c) => c.fetch_fee_rate(confirmation_target).await,
                Adapter::Blockbook(c) => c.fetch_fee_rate(confirmation_target).await,
                Adapter::Blockcypher(c) => c.fetch_fee_rate(confirmation_target).await,
                Adapter::Whatsonchain(_) => Err(ApiError::InvalidInput(
                    "WhatsOnChain reports no fee rate".into(),
                )),
                Adapter::BchRest(_)
                | Adapter::Chronik(_)
                | Adapter::Unisat(_)
                | Adapter::Insight(_) => Err(ApiError::InvalidInput(
                    "This indexer reports no fee rate".into(),
                )),
            }
        })
        .await
    }

    pub async fn fetch_tx_status(&self, txid: &str) -> Result<UtxoTxStatus, ApiError> {
        self.race(|adapter| async move { adapter.fetch_tx_status(txid).await })
            .await
    }

    /// [`Self::fetch_tx_status`] where being wrong costs more than waiting:
    /// confirmed only once two servers say so, in the same block where both
    /// name one, unless the endpoints are on one server alone, whose answer
    /// stands. Every endpoint is asked at once, as for the first answer.
    /// Confirmed by one while another reads it unconfirmed is unconfirmed;
    /// while no other answers, the read fails with what the last one said.
    pub(crate) async fn fetch_agreed_tx_status(
        &self,
        txid: &str,
    ) -> Result<UtxoTxStatus, ApiError> {
        use crate::api::http::{server, servers};
        use futures::StreamExt;
        let urls: Vec<String> = self.endpoints.iter().map(|e| e.url.clone()).collect();
        let alone = servers(&urls) == 1;
        let mut asked: futures::stream::FuturesUnordered<_> = self
            .endpoints
            .iter()
            .map(|endpoint| {
                let adapter = self.adapter(endpoint);
                async move {
                    let status = async { adapter?.fetch_tx_status(txid).await }.await;
                    (server(&endpoint.url), status)
                }
            })
            .collect();
        let mut confirmed = std::collections::BTreeMap::<String, UtxoTxStatus>::new();
        let mut unconfirmed = None;
        let mut failed = ApiError::NoEndpoint;
        while let Some((server, answer)) = asked.next().await {
            match answer {
                Ok(status) if status.confirmed => {
                    let agreed = alone
                        || confirmed.iter().any(|(at, other)| {
                            *at != server
                                && (other.block_height.is_none()
                                    || status.block_height.is_none()
                                    || other.block_height == status.block_height)
                        });
                    if agreed {
                        return Ok(status);
                    }
                    confirmed.insert(server, status);
                }
                Ok(status) => unconfirmed = Some(status),
                Err(error) => failed = error,
            }
        }
        match (unconfirmed, confirmed.pop_last()) {
            (Some(status), _) => Ok(status),
            // Two or more name different blocks, none unconfirmed.
            (None, Some((_, status))) if !confirmed.is_empty() => Ok(UtxoTxStatus {
                confirmed: false,
                block_height: None,
                block_time: None,
                confirmations: None,
                ..status
            }),
            (None, _) => Err(failed),
        }
    }

    /// The transaction `txid`, read from bytes that must hash to it.
    pub(crate) async fn fetch_verified_transaction(
        &self,
        txid: Txid,
    ) -> Result<bitcoin::Transaction, ApiError> {
        let chain = self.chain;
        self.race(|adapter| async move {
            decode_transaction(chain, &adapter.fetch_raw_transaction(txid).await?, txid)
        })
        .await
    }

    /// [`Self::fetch_verified_transaction`] with its witnesses, which the
    /// txid the bytes hash to does not commit to: as two servers serve them
    /// alike, or as the only one there is does
    /// ([`crate::api::http::agreed`]).
    pub(crate) async fn fetch_agreed_transaction(
        &self,
        txid: Txid,
    ) -> Result<bitcoin::Transaction, ApiError> {
        let chain = self.chain;
        let urls: Vec<String> = self.endpoints.iter().map(|e| e.url.clone()).collect();
        crate::api::http::agreed(
            &urls,
            |one, other| one == other,
            |url| {
                let adapter = self
                    .endpoints
                    .iter()
                    .find(|endpoint| endpoint.url == url)
                    .ok_or(ApiError::NoEndpoint)
                    .and_then(|endpoint| self.adapter(endpoint));
                async move {
                    decode_transaction(chain, &adapter?.fetch_raw_transaction(txid).await?, txid)
                }
            },
        )
        .await
    }

    /// The outputs of `address` that a Chronik server lists carrying an
    /// eToken: every one two servers list between them, or the only one
    /// there is lists. A server that does not index tokens lists each as
    /// plain, and lets the transaction that burns it through.
    pub(crate) async fn fetch_token_outpoints(
        &self,
        address: &str,
    ) -> Result<std::collections::HashSet<(Txid, u32)>, ApiError> {
        use crate::api::http::{AGREED_WITHIN, answers};
        let urls: Vec<String> = self
            .endpoints
            .iter()
            .filter(|endpoint| endpoint.api == EndpointApi::Chronik)
            .map(|endpoint| endpoint.url.clone())
            .collect();
        let mut asked = answers(
            &urls,
            AGREED_WITHIN,
            |given: &[Vec<Utxo>], _| given.len() > 1,
            |url| {
                let client = ChronikClient::new(Arc::new(vec![url]), self.chain);
                async move { client.fetch_token_outputs(address).await }
            },
        )
        .await;
        let listed: Vec<Utxo> = if asked.given.len() > 1 {
            asked.given.drain(..).flatten().collect()
        } else {
            asked.only()?
        };
        listed
            .into_iter()
            .map(|utxo| {
                let txid = utxo.txid.parse::<Txid>().map_err(ApiError::decode)?;
                Ok((txid, utxo.vout))
            })
            .collect()
    }

    /// Transaction `index` of the block at `height`, read from bytes that
    /// must hash to the id the same server names there. Only Esplora names a
    /// transaction by its place.
    pub(crate) async fn fetch_transaction_at(
        &self,
        height: u64,
        index: u32,
    ) -> Result<bitcoin::Transaction, ApiError> {
        let chain = self.chain;
        self.race(|adapter| async move {
            let Adapter::Esplora(client) = adapter else {
                return Err(ApiError::invalid(
                    "This indexer does not name transactions by their place in a block",
                ));
            };
            let txid = client.fetch_txid_at(height, index).await?;
            decode_transaction(chain, &client.fetch_raw_transaction(txid).await?, txid)
        })
        .await
    }

    /// Whether an indexer lists `txid`, and then whether in a block: every
    /// endpoint is asked, as each reads the mempool of its own nodes. `None`
    /// where none lists it and one says it holds no such transaction; where
    /// none answers at all, the read fails.
    pub(crate) async fn fetch_listing(&self, txid: Txid) -> Result<Option<bool>, ApiError> {
        let asked = self.endpoints.iter().map(|endpoint| {
            let adapter = self.adapter(endpoint);
            async move { adapter?.listing(txid).await }
        });
        any_listing(futures::future::join_all(asked).await)
    }

    /// Every transaction spending an output of `txid`, which has `outputs`
    /// outputs, and every one spending theirs in turn, each with which of
    /// them it spends: what two servers list alike, or the only one there is
    /// lists, so that no one server adds to it ([`agreed_descendants`]).
    /// Only Esplora lists what spends an output: a chain without one lists
    /// nothing. A server that no longer knows `txid`, which left its
    /// mempool, lists nothing spending it. Each server's walk stops at a
    /// spender it lists as confirmed, and once it has found more than
    /// `limit`. Where only one of several servers answers, an empty walk
    /// adds nothing and stands, and any other fails.
    pub(crate) async fn fetch_descendants(
        &self,
        txid: Txid,
        outputs: usize,
        limit: usize,
    ) -> Result<Vec<Descendant>, ApiError> {
        let listing: Vec<String> = self
            .endpoints
            .iter()
            .filter(|endpoint| endpoint.api == EndpointApi::Esplora)
            .map(|endpoint| endpoint.url.clone())
            .collect();
        if listing.is_empty() {
            return Ok(Vec::new());
        }
        let needed = crate::api::http::servers(&listing).min(2);
        let mut asked = crate::api::http::answers(
            &listing,
            OTHERS_WALK_WITHIN,
            |walks: &[Vec<Descendant>], _| {
                walks
                    .iter()
                    .any(|walk| walks.iter().filter(|other| *other == walk).count() >= needed)
            },
            |url| {
                let client = EsploraClient::new(HttpClient::shared(), Arc::new(vec![url]));
                async move { listed_descendants(&client, txid, outputs, limit).await }
            },
        )
        .await;
        if asked.given.len() >= needed {
            return Ok(agreed_descendants(txid, &asked.given, needed));
        }
        match asked.given.pop() {
            Some(walk) if walk.is_empty() => Ok(walk),
            Some(_) => Err(asked.failed.pop().unwrap_or_else(|| {
                ApiError::Transport("Only one server answered what spends the transaction".into())
            })),
            None => Err(asked.failure()),
        }
    }

    /// Submit a signed transaction to every endpoint and answer with the
    /// txid the first one accepted. Every submission runs to its end: one
    /// endpoint's acceptance does not cut another's short.
    pub async fn broadcast(&self, raw_tx_hex: &str) -> Result<String, ApiError> {
        let submissions = self.endpoints.iter().map(|endpoint| {
            let adapter = self.adapter(endpoint);
            async move {
                match adapter? {
                    Adapter::Esplora(c) => c.broadcast_raw_tx(raw_tx_hex).await,
                    Adapter::Blockbook(c) => c.broadcast_raw_tx(raw_tx_hex).await,
                    Adapter::Blockcypher(c) => c.broadcast_raw_tx(raw_tx_hex).await,
                    Adapter::Whatsonchain(c) => c.broadcast_raw_tx(raw_tx_hex).await,
                    Adapter::BchRest(c) => c.broadcast_raw_tx(raw_tx_hex).await,
                    Adapter::Chronik(c) => c.broadcast_raw_tx(raw_tx_hex).await,
                    Adapter::Unisat(c) => c.broadcast_raw_tx(raw_tx_hex).await,
                    Adapter::Insight(c) => c.broadcast_raw_tx(raw_tx_hex).await,
                }
            }
        });
        let results = futures::future::join_all(submissions).await;
        let mut last_err = ApiError::NoEndpoint;
        for result in results {
            match result {
                Ok(txid) => return Ok(txid),
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }
}

impl Adapter {
    async fn fetch_utxos(&self, address: &str) -> Result<Vec<Utxo>, ApiError> {
        match self {
            Adapter::Esplora(c) => c.fetch_utxos(address).await,
            Adapter::Blockbook(c) => c.fetch_utxos(address).await,
            Adapter::Blockcypher(c) => c.fetch_utxos(address).await,
            Adapter::Whatsonchain(c) => c.fetch_utxos(address).await,
            Adapter::BchRest(c) => c.fetch_utxos(address).await,
            Adapter::Chronik(c) => c.fetch_utxos(address).await,
            Adapter::Unisat(c) => c.fetch_utxos(address).await,
            Adapter::Insight(c) => c.fetch_utxos(address).await,
        }
    }

    async fn fetch_tx_status(&self, txid: &str) -> Result<UtxoTxStatus, ApiError> {
        match self {
            Adapter::Esplora(c) => c.fetch_tx_status(txid).await,
            Adapter::Blockbook(c) => c.fetch_tx_status(txid).await,
            Adapter::Blockcypher(c) => c.fetch_tx_status(txid).await,
            Adapter::Whatsonchain(c) => c.fetch_tx_status(txid).await,
            Adapter::BchRest(c) => c.fetch_tx_status(txid).await,
            Adapter::Chronik(c) => c.fetch_tx_status(txid).await,
            Adapter::Unisat(c) => c.fetch_tx_status(txid).await,
            Adapter::Insight(c) => c.fetch_tx_status(txid).await,
        }
    }

    async fn fetch_tip_height(&self) -> Result<u64, ApiError> {
        match self {
            Adapter::Esplora(c) => c.fetch_tip_height().await,
            Adapter::Blockbook(c) => c.fetch_tip_height().await,
            Adapter::Blockcypher(c) => c.fetch_tip_height().await,
            Adapter::Whatsonchain(c) => c.fetch_tip_height().await,
            Adapter::BchRest(c) => c.fetch_tip_height().await,
            Adapter::Chronik(c) => c.fetch_tip_height().await,
            Adapter::Unisat(c) => c.fetch_tip_height().await,
            Adapter::Insight(c) => c.fetch_tip_height().await,
        }
    }

    /// A transaction's bytes, as the indexer serves them.
    async fn fetch_raw_transaction(&self, txid: Txid) -> Result<Vec<u8>, ApiError> {
        match self {
            Adapter::Esplora(c) => c.fetch_raw_transaction(txid).await,
            Adapter::Blockbook(c) => c.fetch_raw_transaction(txid).await,
            Adapter::Blockcypher(c) => c.fetch_raw_transaction(txid).await,
            Adapter::Unisat(c) => c.fetch_raw_transaction(txid).await,
            Adapter::Insight(c) => c.fetch_raw_transaction(txid).await,
            Adapter::BchRest(c) => c.fetch_raw_transaction(txid).await,
            Adapter::Whatsonchain(c) => c.fetch_raw_transaction(txid).await,
            Adapter::Chronik(c) => c.fetch_raw_transaction(txid).await,
        }
    }

    /// [`UtxoClient::fetch_listing`] from this endpoint alone. Esplora's
    /// status answers an unknown transaction as an unconfirmed one, so its
    /// bytes are asked for first there; UniSat's and BCH REST's answers for
    /// an unknown one read as failures.
    async fn listing(&self, txid: Txid) -> Result<Option<bool>, ApiError> {
        let hash = txid.to_string();
        let status = match self {
            Adapter::Blockbook(c) => {
                return Ok(c.find_transaction(&hash).await?.map(|s| s.confirmed));
            }
            Adapter::Esplora(c) => match c.fetch_raw_transaction(txid).await {
                Ok(_) => c.fetch_tx_status(&hash).await,
                Err(error) => Err(error),
            },
            _ => self.fetch_tx_status(&hash).await,
        };
        listing_of(status)
    }

    /// `balance` less what the listed outputs of `address` carrying a
    /// CashToken hold.
    async fn without_cash_tokens(
        &self,
        chain: Chain,
        address: &str,
        mut balance: UtxoBalance,
    ) -> Result<UtxoBalance, ApiError> {
        if balance.confirmed_sats == 0 && balance.unconfirmed_sats == 0 {
            return Ok(balance);
        }
        for (token, _) in self.cash_token_outputs(chain, address).await? {
            if token.status.confirmed {
                balance.confirmed_sats = balance
                    .confirmed_sats
                    .checked_sub(token.value)
                    .or_decode("a balance less than an output it holds")?;
            } else {
                balance.unconfirmed_sats = i64::try_from(token.value)
                    .ok()
                    .and_then(|value| balance.unconfirmed_sats.checked_sub(value))
                    .or_decode("an unconfirmed balance overflow")?;
            }
        }
        Ok(balance)
    }

    /// The listed outputs of `address` carrying a CashToken, each with its
    /// script field, token prefix first. Which do is read from their
    /// transactions, each once: it never changes.
    async fn cash_token_outputs(
        &self,
        chain: Chain,
        address: &str,
    ) -> Result<Vec<(Utxo, Vec<u8>)>, ApiError> {
        use futures::{StreamExt, TryStreamExt};
        let mut listed: std::collections::BTreeMap<Txid, Vec<Utxo>> = Default::default();
        for utxo in self.fetch_utxos(address).await? {
            let txid = utxo
                .txid
                .parse()
                .map_err(|_| ApiError::decode("an invalid outpoint"))?;
            listed.entry(txid).or_default().push(utxo);
        }
        let outputs: Vec<Vec<(Utxo, Vec<u8>)>> = futures::stream::iter(listed)
            .map(|(txid, utxos)| async move {
                let known = CASH_TOKEN_OUTPUTS.lock().get(&txid).cloned();
                let carrying = match known {
                    Some(carrying) => carrying,
                    None => {
                        let raw = self.fetch_raw_transaction(txid).await?;
                        let carrying: Vec<(u32, Vec<u8>)> = decode_transaction(chain, &raw, txid)?
                            .output
                            .into_iter()
                            .zip(0u32..)
                            .filter(|(output, _)| {
                                output.script_pubkey.as_bytes().first() == Some(&PREFIX_TOKEN)
                            })
                            .map(|(output, vout)| (vout, output.script_pubkey.into_bytes()))
                            .collect();
                        let mut known = CASH_TOKEN_OUTPUTS.lock();
                        if known.len() >= MAX_KNOWN_TRANSACTIONS {
                            known.clear();
                        }
                        known.insert(txid, carrying.clone());
                        carrying
                    }
                };
                Ok::<_, ApiError>(
                    utxos
                        .into_iter()
                        .filter_map(|utxo| {
                            let (_, field) =
                                carrying.iter().find(|(vout, _)| *vout == utxo.vout)?;
                            Some((utxo, field.clone()))
                        })
                        .collect(),
                )
            })
            .buffer_unordered(4)
            .try_collect()
            .await?;
        Ok(outputs.into_iter().flatten().collect())
    }

    /// [`UtxoClient::fetch_verified_outputs`] from this endpoint alone.
    async fn verified_outputs(
        &self,
        chain: Chain,
        address: &str,
    ) -> Result<Vec<VerifiedOutput>, ApiError> {
        use futures::{StreamExt, TryStreamExt};
        let mut listed = Vec::new();
        let mut outpoints = std::collections::BTreeSet::new();
        for utxo in self.fetch_utxos(address).await? {
            let txid: Txid = utxo
                .txid
                .parse()
                .map_err(|_| ApiError::decode("an invalid outpoint"))?;
            if !outpoints.insert((txid, utxo.vout)) {
                return Err(ApiError::decode("a duplicate unspent output"));
            }
            listed.push((txid, utxo));
        }
        let ids: std::collections::BTreeSet<Txid> = listed.iter().map(|(txid, _)| *txid).collect();
        let transactions: std::collections::BTreeMap<Txid, bitcoin::Transaction> =
            futures::stream::iter(ids)
                .map(|txid| async move {
                    let raw = self.fetch_raw_transaction(txid).await?;
                    Ok::<_, ApiError>((txid, decode_transaction(chain, &raw, txid)?))
                })
                .buffer_unordered(8)
                .try_collect()
                .await?;
        let maturity = chain.generated_output_maturity().ok().map(u64::from);
        let tip = match maturity {
            Some(_) if transactions.values().any(is_generated) => {
                Some(self.fetch_tip_height().await?)
            }
            _ => None,
        };
        let mut outputs = Vec::new();
        for (txid, utxo) in listed {
            let tx = &transactions[&txid];
            let txout = usize::try_from(utxo.vout)
                .ok()
                .and_then(|index| tx.output.get(index))
                .ok_or_else(|| ApiError::decode("an output index past its transaction"))?;
            if txout.value.to_sat() != utxo.value {
                return Err(ApiError::decode(
                    "an output amount its transaction does not pay",
                ));
            }
            // Historical Peercoin blocks hold zero-valued outputs that
            // indexers still list as unspent. They fund nothing.
            if utxo.value == 0 {
                continue;
            }
            let block_height = utxo.status.block_height.filter(|_| utxo.status.confirmed);
            let mature = match (maturity, is_generated(tx)) {
                (Some(maturity), true) => matches!(
                    (tip, block_height),
                    (Some(tip), Some(height)) if height <= tip && tip - height + 1 >= maturity
                ),
                _ => true,
            };
            outputs.push(VerifiedOutput {
                input: UtxoInput {
                    txid,
                    vout: utxo.vout,
                    value: utxo.value,
                    script_pubkey: txout.script_pubkey.to_bytes(),
                },
                confirmed: utxo.status.confirmed,
                block_height,
                mature,
            });
        }
        Ok(outputs)
    }
}

/// Whether an indexer that answered `status` lists the transaction, and then
/// whether in a block: HTTP 404 is how one says it holds no such transaction.
fn listing_of(status: Result<UtxoTxStatus, ApiError>) -> Result<Option<bool>, ApiError> {
    match status {
        Ok(status) => Ok(Some(status.confirmed)),
        Err(ApiError::Status { status: 404, .. }) => Ok(None),
        Err(error) => Err(error),
    }
}

/// [`UtxoClient::fetch_listing`]'s answer from each endpoint's.
fn any_listing(answers: Vec<Result<Option<bool>, ApiError>>) -> Result<Option<bool>, ApiError> {
    let mut listed: Option<bool> = None;
    let mut unlisted = false;
    let mut failed = ApiError::NoEndpoint;
    for answer in answers {
        match answer {
            Ok(Some(confirmed)) => listed = Some(confirmed || listed == Some(true)),
            Ok(None) => unlisted = true,
            Err(error) => failed = error,
        }
    }
    if listed.is_none() && !unlisted {
        return Err(failed);
    }
    Ok(listed)
}

/// [`UtxoClient::fetch_listing`] for a network whose indexer is not one of
/// this client's: every one of `endpoints` is asked, by `status`.
pub(crate) async fn listing_by<F, Fut>(
    endpoints: &[String],
    status: F,
) -> Result<Option<bool>, ApiError>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<UtxoTxStatus, ApiError>>,
{
    let asked = endpoints.iter().map(|endpoint| status(endpoint.clone()));
    let answers = futures::future::join_all(asked).await;
    any_listing(answers.into_iter().map(listing_of).collect())
}

/// How long the other servers have to list what spends a transaction once
/// one has: a walk is two requests for each it finds.
const OTHERS_WALK_WITHIN: std::time::Duration =
    std::time::Duration::from_secs(if cfg!(test) { 1 } else { 10 });

/// [`UtxoClient::fetch_descendants`] from one server alone, breadth first.
/// Each transaction's spenders are one per output, so a list of another
/// length is refused rather than read as unspent. Every found transaction's
/// spenders are listed, so each one's `spends` holds all of the walk it
/// spends.
async fn listed_descendants(
    client: &EsploraClient,
    txid: Txid,
    outputs: usize,
    limit: usize,
) -> Result<Vec<Descendant>, ApiError> {
    let mut found: Vec<Descendant> = Vec::new();
    let mut at: std::collections::BTreeMap<Txid, usize> = std::collections::BTreeMap::new();
    let mut queue = std::collections::VecDeque::from([(txid, outputs)]);
    while let Some((parent, outputs)) = queue.pop_front() {
        let spenders = match client.fetch_spenders(parent).await {
            Err(ApiError::Status { status: 404, .. })
                if parent == txid
                    && matches!(
                        client.fetch_raw_transaction(txid).await,
                        Err(ApiError::Status { status: 404, .. })
                    ) =>
            {
                return Ok(Vec::new());
            }
            spenders => spenders?,
        };
        if spenders.len() != outputs {
            return Err(ApiError::decode(
                "a list of spenders of another length than the transaction's outputs",
            ));
        }
        for spender in spenders.into_iter().flatten() {
            if spender == txid {
                return Err(ApiError::decode(
                    "a transaction spending its own descendant",
                ));
            }
            if let Some(&index) = at.get(&spender) {
                found[index].spends.insert(parent);
                continue;
            }
            let tx = client.fetch_summary(spender).await?;
            at.insert(spender, found.len());
            found.push(Descendant {
                txid: spender,
                spends: std::collections::BTreeSet::from([parent]),
                confirmed: tx.status.confirmed,
            });
            if tx.status.confirmed || found.len() > limit {
                return Ok(found);
            }
            queue.push_back((spender, tx.vout.len()));
        }
    }
    Ok(found)
}

/// What at least `needed` of `walks`, each one server's, list alike of the
/// transactions spending `txid`: that one spends another, each reached from
/// `txid` through others so listed, and that one is confirmed. Nearest
/// `txid` first.
fn agreed_descendants(txid: Txid, walks: &[Vec<Descendant>], needed: usize) -> Vec<Descendant> {
    use std::collections::{BTreeMap, BTreeSet};
    let mut spends = BTreeMap::<(Txid, Txid), usize>::new();
    let mut confirmed = BTreeMap::<Txid, usize>::new();
    for descendant in walks.iter().flatten() {
        for parent in &descendant.spends {
            *spends.entry((descendant.txid, *parent)).or_default() += 1;
        }
        if descendant.confirmed {
            *confirmed.entry(descendant.txid).or_default() += 1;
        }
    }
    spends.retain(|_, servers| *servers >= needed);
    let mut reached = BTreeSet::from([txid]);
    let mut order: Vec<Txid> = Vec::new();
    loop {
        let next: BTreeSet<Txid> = spends
            .keys()
            .filter(|(child, parent)| reached.contains(parent) && !reached.contains(child))
            .map(|(child, _)| *child)
            .collect();
        if next.is_empty() {
            break;
        }
        order.extend(&next);
        reached.extend(next);
    }
    order
        .into_iter()
        .map(|child| Descendant {
            txid: child,
            spends: spends
                .keys()
                .filter(|(spender, parent)| *spender == child && reached.contains(parent))
                .map(|(_, parent)| *parent)
                .collect(),
            confirmed: confirmed
                .get(&child)
                .is_some_and(|servers| *servers >= needed),
        })
        .collect()
}

/// The outputs of each transaction read so far that carry a CashToken, by
/// index and with their script field, so a refresh reads a coin's
/// transaction only the first time it sees it.
static CASH_TOKEN_OUTPUTS: std::sync::LazyLock<
    parking_lot::Mutex<std::collections::HashMap<Txid, Vec<(u32, Vec<u8>)>>>,
> = std::sync::LazyLock::new(Default::default);

/// The most transactions [`CASH_TOKEN_OUTPUTS`] keeps before it starts over.
const MAX_KNOWN_TRANSACTIONS: usize = 20_000;

/// A coinbase, or a proof-of-stake coinstake: one whose first output is
/// empty.
fn is_generated(tx: &bitcoin::Transaction) -> bool {
    tx.is_coinbase()
        || (tx.output.len() >= 2
            && tx.output[0].value.to_sat() == 0
            && tx.output[0].script_pubkey.is_empty())
}

/// A transaction on `chain`, read from its bytes and refused unless they
/// hash to `txid`. Peercoin's versions 1 and 2 carry a timestamp after the
/// version, Litecoin's MWEB flag an extension, and Dash's special
/// transactions a payload after the lock time; each is in the hash, but for
/// what [`decode_dash_transaction`] leaves out.
pub(crate) fn decode_transaction(
    chain: Chain,
    raw: &[u8],
    txid: Txid,
) -> Result<bitcoin::Transaction, ApiError> {
    let (tx, id) = match chain.mainnet_counterpart() {
        Chain::Peercoin => decode_peercoin_transaction(raw)?,
        Chain::Litecoin if raw.get(4) == Some(&0) && raw.get(5).is_some_and(|f| f & 0x08 != 0) => {
            let mut reader = crate::api::litecoin_p2p::wire::wire_reader(raw);
            let tx = crate::api::litecoin_p2p::wire::ExtendedTransaction::decode(&mut reader)?;
            reader.finished()?;
            let id = tx.canonical.compute_txid();
            (tx.canonical, id)
        }
        Chain::Dash => decode_dash_transaction(raw)?,
        _ => {
            let tx: bitcoin::Transaction = bitcoin::consensus::deserialize(raw)
                .map_err(|e| ApiError::decode(format!("an invalid transaction: {e}")))?;
            let id = tx.compute_txid();
            (tx, id)
        }
    };
    if id != bitcoin::Txid::from(txid) {
        return Err(ApiError::decode(
            "a transaction whose bytes hash to another txid",
        ));
    }
    Ok(tx)
}

/// A Dash transaction and its id. One of a type (DIP-2: a version of 3 or
/// more with the type in its high half) has a payload after its lock time.
/// A quorum commitment, a hard fork signal and an asset unlock spend no
/// input, and their type says so: a count of no inputs is otherwise the
/// marker of a witness, which no Dash transaction carries.
///
/// The id is the hash of all of it, but an asset unlock's of payload version
/// 2 or later takes the quorum's height, hash and signature, the payload's
/// last 132 bytes, as zeros, so that one withdrawal signed again keeps its id
/// (Dash Core 24's `ComputeStableUnlockHash`).
fn decode_dash_transaction(raw: &[u8]) -> Result<(bitcoin::Transaction, bitcoin::Txid), ApiError> {
    use bitcoin::consensus::{Decodable, encode};
    use bitcoin::hashes::{Hash, sha256d};
    const QUORUM_COMMITMENT: u32 = 6;
    const HARD_FORK_SIGNAL: u32 = 7;
    const ASSET_UNLOCK: u32 = 9;
    const UNLOCK_PAYLOAD: usize = 145;
    const UNLOCK_QUORUM_INFO: usize = 132;
    let invalid = |e: encode::Error| ApiError::decode(format!("an invalid transaction: {e}"));
    let mut rest = raw;
    let version: bitcoin::transaction::Version =
        Decodable::consensus_decode(&mut rest).map_err(invalid)?;
    let bits = version.0 as u32;
    let kind = if bits & 0xffff >= 3 { bits >> 16 } else { 0 };
    let tx = match rest.split_first() {
        Some((0, after)) if matches!(kind, QUORUM_COMMITMENT | HARD_FORK_SIGNAL | ASSET_UNLOCK) => {
            rest = after;
            bitcoin::Transaction {
                version,
                input: Vec::new(),
                output: Decodable::consensus_decode(&mut rest).map_err(invalid)?,
                lock_time: Decodable::consensus_decode(&mut rest).map_err(invalid)?,
            }
        }
        _ => {
            rest = raw;
            bitcoin::Transaction::consensus_decode(&mut rest).map_err(invalid)?
        }
    };
    if tx.input.iter().any(|input| !input.witness.is_empty()) {
        return Err(ApiError::decode("a Dash transaction with a witness"));
    }
    let mut hashed = raw.to_vec();
    if kind != 0 {
        let mut reader = crate::derivation::primitives::ByteReader::new(rest, |what| {
            ApiError::decode(format!("a Dash payload: {what}"))
        });
        let length = usize::try_from(reader.compact_size()?)
            .map_err(|_| ApiError::decode("a Dash payload: too long"))?;
        let payload = reader.take(length)?;
        reader.finished()?;
        if kind == ASSET_UNLOCK && payload.len() == UNLOCK_PAYLOAD && payload[0] >= 2 {
            hashed[raw.len() - UNLOCK_QUORUM_INFO..].fill(0);
        }
    } else if !rest.is_empty() {
        return Err(ApiError::decode("bytes after a transaction"));
    }
    let id = bitcoin::Txid::from_raw_hash(sha256d::Hash::hash(&hashed));
    Ok((tx, id))
}

/// A Peercoin transaction and its id. Versions 1 and 2 serialize a
/// timestamp after the version, which the id covers; version 3 is
/// Bitcoin's layout. The timestamp is set aside to decode and restored for
/// the id, which, as Bitcoin's, leaves the witnesses out.
fn decode_peercoin_transaction(
    raw: &[u8],
) -> Result<(bitcoin::Transaction, bitcoin::Txid), ApiError> {
    use bitcoin::hashes::Hash;
    let version = raw
        .get(..4)
        .ok_or_else(|| ApiError::decode("a truncated Peercoin transaction"))?;
    let version = i32::from_le_bytes(version.try_into().expect("four bytes"));
    let timestamp = if version < 3 {
        Some(
            raw.get(4..8)
                .ok_or_else(|| ApiError::decode("a truncated Peercoin timestamp"))?,
        )
    } else {
        None
    };
    if let Some(timestamp) = timestamp {
        let timestamp = u32::from_le_bytes(timestamp.try_into().expect("four bytes"));
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| ApiError::InvalidInput(e.to_string()))?
            .as_secs();
        if u64::from(timestamp) > now {
            return Err(ApiError::InvalidInput(
                "Peercoin input transaction is dated in the future".into(),
            ));
        }
    }
    let mut normalized = raw.to_vec();
    if timestamp.is_some() {
        normalized.drain(4..8);
    }
    let tx: bitcoin::Transaction = bitcoin::consensus::deserialize(&normalized)
        .map_err(|e| ApiError::decode(format!("an invalid Peercoin transaction: {e}")))?;
    let mut stripped = tx.clone();
    for input in &mut stripped.input {
        input.witness = bitcoin::Witness::new();
    }
    let mut hash_bytes = bitcoin::consensus::serialize(&stripped);
    if let Some(timestamp) = timestamp {
        hash_bytes.splice(4..4, timestamp.iter().copied());
    }
    let id = bitcoin::Txid::from_raw_hash(bitcoin::hashes::sha256d::Hash::hash(&hash_bytes));
    Ok((tx, id))
}

#[cfg(test)]
#[path = "tests/utxo.rs"]
mod tests;
