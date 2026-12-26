//! The Insight REST adapter: dcrdata's for Decred, and BitPay's, which Dash
//! Core Group serves for Dash and `api::utxo` reads beside the other
//! indexers. Both report amounts in whole coins, read as the smallest unit
//! (1e-8) by [`crate::api::coin_amount`], beside a count of those units where
//! they give one. They differ in two places: an output's amount is a number
//! from dcrdata and text from BitPay's, and `GET /status` is at the top of
//! dcrdata's answer and under `info` in BitPay's.
//!
//! No fee rate is read: Decred and Dash pay the registry's, and Dash Core no
//! longer has the call behind BitPay's `GET /utils/estimatefee`.

use crate::api::error::ApiError;
use serde::Deserialize;

use crate::api::http::{HttpClient, RetryProfile, race, race_agreed};
use crate::api::utxo::{
    Txid, Utxo, UtxoBalance, UtxoHistoryEntry, UtxoInput, UtxoStatus, UtxoTxStatus, VerifiedOutput,
};
use crate::registry::Chain;

#[derive(Debug, Deserialize)]
struct InsightAddress {
    #[serde(rename = "balanceSat")]
    balance_sat: Option<u64>,
    #[serde(
        default,
        deserialize_with = "crate::api::coin_amount::optional_satoshis"
    )]
    balance: Option<u64>,
    /// The mempool's net change to the balance.
    #[serde(default, rename = "unconfirmedBalanceSat")]
    unconfirmed_balance_sat: i64,
}

/// What an address's summary says about its use: Insight's own spelling of
/// "appearances", confirmed and in the mempool.
#[derive(Debug, Deserialize)]
struct InsightAddressActivity {
    #[serde(rename = "txApperances")]
    transactions: u64,
    #[serde(rename = "unconfirmedTxApperances")]
    unconfirmed_transactions: u64,
}

#[derive(Debug, Deserialize)]
struct InsightUtxo {
    txid: String,
    vout: u32,
    #[serde(default)]
    satoshis: u64,
    #[serde(default, deserialize_with = "crate::api::coin_amount::satoshis")]
    amount: u64,
    #[serde(default)]
    height: Option<i64>,
    #[serde(default)]
    confirmations: u32,
}

#[derive(Debug, Deserialize)]
struct InsightTxList {
    #[serde(default, rename = "pagesTotal")]
    pages_total: Option<u32>,
    #[serde(default)]
    txs: Vec<InsightTx>,
}

#[derive(Debug, Deserialize)]
struct InsightTx {
    txid: String,
    #[serde(default)]
    blockheight: i64,
    #[serde(default)]
    time: u64,
    #[serde(default, deserialize_with = "stated_fee")]
    fees: Option<u64>,
    #[serde(default)]
    vin: Vec<InsightVin>,
    #[serde(default)]
    vout: Vec<InsightVout>,
}

impl InsightTx {
    /// Insight names a height of 0 or below until the transaction is mined,
    /// and until then its `time` is no block's.
    fn status(&self) -> UtxoTxStatus {
        let block_height = u64::try_from(self.blockheight).ok().filter(|h| *h > 0);
        UtxoTxStatus {
            txid: self.txid.clone(),
            confirmed: block_height.is_some(),
            block_height,
            block_time: block_height.and((self.time > 0).then_some(self.time)),
            confirmations: None,
        }
    }
}

#[derive(Debug, Deserialize)]
struct InsightVin {
    addr: Option<String>,
    #[serde(default, rename = "valueSat")]
    value_sat: u64,
    #[serde(default, deserialize_with = "crate::api::coin_amount::satoshis")]
    value: u64,
}

#[derive(Debug, Deserialize)]
struct InsightVout {
    /// Whole coins: a JSON number as dcrdata writes it (2026-11-26), like an
    /// input's `value` and the transaction's `fees`, and text as BitPay's
    /// Insight does (2026-12-26).
    #[serde(deserialize_with = "crate::api::coin_amount::written_satoshis")]
    value: u64,
    #[serde(rename = "scriptPubKey")]
    script_pub_key: Option<InsightScriptPubKey>,
}

#[derive(Debug, Deserialize)]
struct InsightScriptPubKey {
    #[serde(default)]
    addresses: Vec<String>,
}

/// A transaction's fee, `None` where the answer states none or a negative
/// one: BitPay's Insight takes the outputs from the inputs, so a Dash asset
/// unlock, which the credit pool pays and which spends no input, reads as its
/// outputs below zero.
fn stated_fee<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<u64>, D::Error> {
    let raw = Option::<Box<serde_json::value::RawValue>>::deserialize(deserializer)?;
    match raw {
        Some(raw) if !raw.get().trim_start().starts_with('-') => {
            crate::api::coin_amount::read(&raw).map(Some)
        }
        _ => Ok(None),
    }
}

#[derive(Debug, Deserialize)]
struct InsightBroadcastResponse {
    txid: String,
}

pub struct InsightClient {
    pub(crate) endpoints: std::sync::Arc<Vec<String>>,
    pub(crate) client: std::sync::Arc<HttpClient>,
}

impl InsightClient {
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

    /// Whether every server named `chain`'s network
    /// ([`named_as`](crate::api::network::named_as)): `GET /status` says
    /// whether the node is on the testnet, dcrdata's at the top of its answer
    /// and BitPay's Insight under `info`.
    pub(crate) async fn verify_network(&self, chain: Chain) -> Result<bool, ApiError> {
        #[derive(Deserialize)]
        struct Status {
            testnet: Option<bool>,
            #[serde(rename = "blocks")]
            _blocks: serde::de::IgnoredAny,
        }
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Answer {
            Top(Status),
            Under { info: Status },
        }
        let name = |testnet: bool| if testnet { "testnet" } else { "mainnet" };
        let expected = name(chain.is_testnet());
        if self.endpoints.is_empty() {
            return Err(ApiError::NoEndpoint);
        }
        let mut all = true;
        for url in self.endpoints.iter() {
            let named = self
                .client
                .get_path(std::slice::from_ref(url), "/status")
                .await
                .map(|answer: Answer| {
                    let (Answer::Top(status) | Answer::Under { info: status }) = answer;
                    status.testnet.map(|testnet| name(testnet).to_string())
                });
            all &= crate::api::network::named_as(chain, url, named, expected)?;
        }
        Ok(all)
    }

    /// The height of the chain's tip: `GET /status`'s block count.
    pub(crate) async fn fetch_tip_height(&self) -> Result<u64, ApiError> {
        #[derive(Deserialize)]
        struct Status {
            blocks: u64,
        }
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Answer {
            Top(Status),
            Under { info: Status },
        }
        let answer: Answer = self.get("/status").await?;
        let (Answer::Top(status) | Answer::Under { info: status }) = answer;
        Ok(status.blocks)
    }

    /// The hash of the block at `height`: `GET /block-index/{height}`.
    pub(crate) async fn fetch_block_hash(&self, height: u64) -> Result<String, ApiError> {
        #[derive(Deserialize)]
        struct Index {
            #[serde(rename = "blockHash")]
            block_hash: String,
        }
        Ok(self
            .get::<Index>(&format!("/block-index/{height}"))
            .await?
            .block_hash)
    }

    /// The confirmed balance and the mempool's net change to it.
    pub async fn fetch_balance(&self, address: &str) -> Result<UtxoBalance, ApiError> {
        let info: InsightAddress = self.get(&format!("/addr/{address}?noTxList=1")).await?;
        Ok(UtxoBalance {
            confirmed_sats: info
                .balance_sat
                .or(info.balance)
                .ok_or_else(|| ApiError::decode("Insight: an address summary with no balance"))?,
            unconfirmed_sats: info.unconfirmed_balance_sat,
        })
    }

    /// Has this address ever been in a transaction, confirmed or not?
    pub async fn has_activity(&self, address: &str) -> Result<bool, ApiError> {
        let info: InsightAddressActivity = self.get(&format!("/addr/{address}?noTxList=1")).await?;
        Ok(info.transactions > 0 || info.unconfirmed_transactions > 0)
    }

    /// Every unspent output, the mempool's included and those a mempool
    /// transaction spends left out: Insight lists them all at once.
    pub async fn fetch_utxos(&self, address: &str) -> Result<Vec<Utxo>, ApiError> {
        let utxos: Vec<InsightUtxo> = self.get(&format!("/addr/{address}/utxo")).await?;
        Ok(utxos
            .into_iter()
            .map(|u| {
                let confirmed = u.confirmations > 0;
                Utxo {
                    txid: u.txid,
                    vout: u.vout,
                    value: if u.satoshis > 0 { u.satoshis } else { u.amount },
                    status: UtxoStatus {
                        confirmed,
                        block_height: u
                            .height
                            .and_then(|height| u64::try_from(height).ok())
                            .filter(|height| confirmed && *height > 0),
                    },
                }
            })
            .collect())
    }

    /// A transaction's bytes: `GET /rawtx/{txid}`.
    pub(crate) async fn fetch_raw_transaction(&self, txid: Txid) -> Result<Vec<u8>, ApiError> {
        #[derive(Deserialize)]
        struct RawTx {
            rawtx: String,
        }
        Ok(hex::decode(
            self.get::<RawTx>(&format!("/rawtx/{txid}")).await?.rawtx,
        )?)
    }

    /// A Decred address's unspent outputs, each read from its transaction,
    /// whose prefix must hash to the outpoint's txid: Decred's signature hash
    /// commits no input's amount, and its mempool takes a spent output's own
    /// amount whatever a spend states, so an amount the indexer misstated
    /// would go to the fee. An output listed with another amount than its
    /// transaction pays is refused, and one whose script is not of version 0
    /// is passed over. Dash's transactions are Bitcoin's format, which
    /// [`crate::api::utxo::UtxoClient::fetch_verified_outputs`] reads.
    pub(crate) async fn fetch_verified_outputs(
        &self,
        address: &str,
    ) -> Result<Vec<VerifiedOutput>, ApiError> {
        let mut transactions = std::collections::BTreeMap::new();
        let mut outpoints = std::collections::BTreeSet::new();
        let mut outputs = Vec::new();
        for utxo in self.fetch_utxos(address).await? {
            let txid: Txid = utxo
                .txid
                .parse()
                .map_err(|_| ApiError::decode("an invalid outpoint"))?;
            if !outpoints.insert((txid, utxo.vout)) {
                return Err(ApiError::decode("a duplicate unspent output"));
            }
            if let std::collections::btree_map::Entry::Vacant(entry) = transactions.entry(txid) {
                let raw = self.fetch_raw_transaction(txid).await?;
                entry.insert(decred_transaction_outputs(&raw, txid)?);
            }
            let (value, version, script) = usize::try_from(utxo.vout)
                .ok()
                .and_then(|index| transactions[&txid].get(index))
                .ok_or_else(|| ApiError::decode("an output index past its transaction"))?;
            if *value != utxo.value {
                return Err(ApiError::decode(
                    "an output amount its transaction does not pay",
                ));
            }
            if *version != 0 || *value == 0 {
                continue;
            }
            outputs.push(VerifiedOutput {
                input: UtxoInput {
                    txid,
                    vout: utxo.vout,
                    value: *value,
                    script_pubkey: script.clone(),
                },
                confirmed: utxo.status.confirmed,
                block_height: utxo.status.block_height,
                mature: true,
            });
        }
        Ok(outputs)
    }

    /// A page of ten transactions touching `address`, newest first. A row's
    /// amount is the change to the address; the fee is the whole
    /// transaction's.
    pub async fn fetch_history_page(
        &self,
        address: &str,
        cursor: Option<&str>,
    ) -> Result<crate::api::HistoryPage<UtxoHistoryEntry>, ApiError> {
        let number = crate::api::history_page::page_number(cursor)?;
        let list: InsightTxList = self
            .get(&format!("/txs?address={address}&pageNum={}", number - 1))
            .await?;
        let next_cursor = match list.pages_total {
            Some(total) if number < total => Some((number + 1).to_string()),
            Some(_) => None,
            None if list.txs.len() >= 10 => {
                return Err(ApiError::Decode(
                    "Insight: history page omitted pagesTotal".into(),
                ));
            }
            None => None,
        };
        let entries: Result<Vec<Option<UtxoHistoryEntry>>, ApiError> = list
            .txs
            .into_iter()
            .map(|tx| {
                let owned_in = tx
                    .vin
                    .iter()
                    .filter(|v| v.addr.as_deref().map(|a| a == address).unwrap_or(false))
                    .map(|v| {
                        if v.value_sat > 0 {
                            v.value_sat
                        } else {
                            v.value
                        }
                    });
                let owned_out = tx
                    .vout
                    .iter()
                    .filter(|o| {
                        o.script_pub_key
                            .as_ref()
                            .map(|s| s.addresses.iter().any(|a| a == address))
                            .unwrap_or(false)
                    })
                    .map(|o| o.value);
                let net_sats =
                    crate::api::history_page::net_change(owned_out, owned_in, "Insight history")?;
                let status = tx.status();
                let block_time =
                    crate::api::time::history_time(status.confirmed, status.block_time, &tx.txid)?;
                Ok((net_sats != 0).then_some(UtxoHistoryEntry {
                    txid: status.txid,
                    confirmed: status.confirmed,
                    block_height: status.block_height,
                    block_time,
                    net_sats,
                    fee_sats: tx.fees,
                }))
            })
            .collect();
        Ok(crate::api::HistoryPage {
            items: entries?.into_iter().flatten().collect(),
            next_cursor,
            truncated_before: None,
        })
    }

    pub async fn fetch_tx_status(&self, txid: &str) -> Result<UtxoTxStatus, ApiError> {
        race(&self.endpoints, |base| self.tx_status_at(base, txid)).await
    }

    /// [`Self::fetch_tx_status`], confirmed only once two servers say so, or
    /// the only one there is.
    pub(crate) async fn fetch_agreed_tx_status(
        &self,
        txid: &str,
    ) -> Result<UtxoTxStatus, ApiError> {
        race_agreed(
            &self.endpoints,
            |status: &UtxoTxStatus| status.confirmed,
            |base| self.tx_status_at(base, txid),
        )
        .await
    }

    /// Whether a server lists `txid`, and then whether in a block
    /// ([`crate::api::utxo::UtxoClient::fetch_listing`]). Insight reads a
    /// transaction from its node, so it lists what the mempool holds.
    pub(crate) async fn fetch_listing(&self, txid: &str) -> Result<Option<bool>, ApiError> {
        crate::api::utxo::listing_by(&self.endpoints, |base| self.tx_status_at(base, txid)).await
    }

    async fn tx_status_at(&self, base: String, txid: &str) -> Result<UtxoTxStatus, ApiError> {
        let url = format!("{}/tx/{txid}", base.trim_end_matches('/'));
        let tx: InsightTx = self.client.get_json(&url, RetryProfile::ChainRead).await?;
        if !tx.txid.eq_ignore_ascii_case(txid) {
            return Err(ApiError::decode(
                "Insight: the status of another transaction",
            ));
        }
        Ok(tx.status())
    }

    pub async fn broadcast_raw_tx(&self, raw_tx_hex: &str) -> Result<String, ApiError> {
        let raw_hex = raw_tx_hex.to_string();
        race(&self.endpoints, |base| {
            let client = self.client.clone();
            let raw_hex = raw_hex.clone();
            let url = format!("{}/tx/send", base.trim_end_matches('/'));
            async move {
                let body = serde_json::json!({ "rawtx": raw_hex.clone() });
                let resp: InsightBroadcastResponse = client
                    .post_json(&url, &body, RetryProfile::ChainWrite)
                    .await?;
                Ok(resp.txid.to_ascii_lowercase())
            }
        })
        .await
    }
}

/// A Decred transaction's outputs as (amount, script version, script),
/// read from its full serialization and refused unless its prefix hashes
/// to `txid`: dcrd's `TxHash`, BLAKE-256 of the prefix under serialization
/// type 1.
fn decred_transaction_outputs(
    raw: &[u8],
    txid: Txid,
) -> Result<Vec<(u64, u16, Vec<u8>)>, ApiError> {
    let mut reader = crate::derivation::primitives::ByteReader::new(raw, |what| {
        ApiError::decode(format!("a Decred transaction: {what}"))
    });
    let header = reader.u32_le()?;
    if header >> 16 != 0 {
        return Err(ApiError::decode(
            "a Decred transaction not in its full serialization",
        ));
    }
    let length = |reader: &mut crate::derivation::primitives::ByteReader<'_, ApiError>| {
        usize::try_from(reader.compact_size()?)
            .ok()
            .filter(|n| *n <= reader.rest().len())
            .ok_or_else(|| ApiError::decode("a Decred transaction: a length past the data"))
    };
    let inputs = length(&mut reader)?;
    for _ in 0..inputs {
        // Outpoint hash, index and tree; sequence.
        reader.take(32 + 4 + 1 + 4)?;
    }
    let count = length(&mut reader)?;
    let mut outputs = Vec::with_capacity(count);
    for _ in 0..count {
        let value = reader.u64_le()?;
        let version = u16::from_le_bytes(reader.array()?);
        let script_length = length(&mut reader)?;
        outputs.push((value, version, reader.take(script_length)?.to_vec()));
    }
    // Lock time and expiry.
    reader.take(8)?;
    let prefix_end = raw.len() - reader.rest().len();
    if length(&mut reader)? != inputs {
        return Err(ApiError::decode(
            "a Decred transaction whose witnesses do not match its inputs",
        ));
    }
    for _ in 0..inputs {
        // Amount, block height and block index; signature script.
        reader.take(8 + 4 + 4)?;
        let script_length = length(&mut reader)?;
        reader.take(script_length)?;
    }
    reader.finished()?;
    let mut prefix = ((1u32 << 16) | (header & 0xffff)).to_le_bytes().to_vec();
    prefix.extend_from_slice(&raw[4..prefix_end]);
    if crate::derivation::decred::blake256(&prefix) != txid.wire_bytes() {
        return Err(ApiError::decode(
            "a transaction whose bytes hash to another txid",
        ));
    }
    Ok(outputs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// An amount that is not a whole number of atoms fails the page rather
    /// than saturating or rounding into one.
    #[test]
    fn an_amount_that_is_not_whole_atoms_is_refused() {
        let tx = |value: &str| {
            serde_json::from_str::<InsightTx>(&format!(
                r#"{{"txid": "ab", "fees": 0.0000253, "vout": [{{"value": {value}}}]}}"#
            ))
            .map(|tx| tx.vout[0].value)
        };
        assert_eq!(tx("0.00356398").unwrap(), 356_398);
        for value in ["-0.5", "0.123456789", "1e20"] {
            assert!(tx(value).is_err(), "{value}");
        }
    }

    /// A page as dcrdata answers it (2026-11-26): amounts are JSON numbers of
    /// DCR, outputs' too. The address received one output and spent nothing.
    #[tokio::test]
    async fn a_dcrdata_page_reads_numeric_output_values() {
        let address = "DsYrXZYrqHsYF1SnzQYnpeJff23fTukHTV5";
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/txs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "pagesTotal": 1,
                "txs": [{
                    "txid": "37".repeat(32), "blockheight": 1_135_937, "time": 1_764_000_000,
                    "fees": 0.0000253,
                    "vin": [{"addr": "DsOther", "value": 0.0076072, "valueSat": 760_720}],
                    "vout": [
                        {"value": 0.00356398, "scriptPubKey": {"addresses": [address]}},
                        {"value": 0.00401767, "scriptPubKey": {"addresses": ["DsOther"]}},
                    ],
                }],
            })))
            .mount(&server)
            .await;
        let page = InsightClient::new(std::sync::Arc::new(vec![server.uri()]))
            .fetch_history_page(address, None)
            .await
            .unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].net_sats, 356_398);
        assert_eq!(page.items[0].fee_sats, Some(2_530));
        assert_eq!(page.items[0].block_height, Some(1_135_937));
        assert_eq!(page.next_cursor, None);
    }

    /// An address in the newest block of Dash's test network on 2026-12-26.
    /// Its summary, output and two of the transactions below are its server's
    /// answers of that day, cut to what is read; the mempool's, the
    /// coinbase's and the malformed ones are written after them.
    const DASH_ADDRESS: &str = "ySmHyyJk6M77KYcgLBeGyjqEw6QHwxVwRy";

    /// A server that gives `answer` at `at`, and a client for it.
    async fn serving(at: &str, answer: serde_json::Value) -> (MockServer, InsightClient) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer))
            .mount(&server)
            .await;
        let client = InsightClient::new(std::sync::Arc::new(vec![server.uri()]));
        (server, client)
    }

    /// The confirmed balance stands apart from the mempool's change to it,
    /// and a summary that gives neither count nor amount is refused.
    #[tokio::test]
    async fn a_balance_keeps_the_mempools_change_apart() {
        let at = format!("/addr/{DASH_ADDRESS}");
        let summary = |change: i64| {
            json!({
                "addrStr": DASH_ADDRESS, "balance": 0.00997423, "balanceSat": 997_423,
                "unconfirmedBalance": 0, "unconfirmedBalanceSat": change,
                "unconfirmedTxApperances": 0, "txApperances": 17_198,
            })
        };
        for change in [0, -997_423, 5_000] {
            let (_server, client) = serving(&at, summary(change)).await;
            let balance = client.fetch_balance(DASH_ADDRESS).await.unwrap();
            assert_eq!(
                (balance.confirmed_sats, balance.unconfirmed_sats),
                (997_423, change)
            );
            assert!(client.has_activity(DASH_ADDRESS).await.unwrap());
        }
        let (_server, client) = serving(&at, json!({"addrStr": DASH_ADDRESS})).await;
        assert!(client.fetch_balance(DASH_ADDRESS).await.is_err());
        assert!(client.has_activity(DASH_ADDRESS).await.is_err());
    }

    /// An output in the mempool is listed as unconfirmed and in no block.
    #[tokio::test]
    async fn an_output_is_confirmed_once_a_block_has_it() {
        let output = |height: serde_json::Value, confirmations: u32| {
            json!([{
                "address": DASH_ADDRESS, "txid": "c1".repeat(32), "vout": 0,
                "amount": 0.00997423, "satoshis": 997_423, "height": height,
                "confirmations": confirmations,
            }])
        };
        let at = format!("/addr/{DASH_ADDRESS}/utxo");
        for (answer, height) in [
            (output(json!(1_617_611), 1), Some(1_617_611)),
            (output(json!(null), 0), None),
            (output(json!(-1), 0), None),
        ] {
            let (_server, client) = serving(&at, answer).await;
            let outputs = client.fetch_utxos(DASH_ADDRESS).await.unwrap();
            assert_eq!(outputs.len(), 1);
            assert_eq!(outputs[0].value, 997_423);
            assert_eq!(outputs[0].status.confirmed, height.is_some());
            assert_eq!(outputs[0].status.block_height, height);
        }
    }

    /// Mainnet block 100,000's second transaction, as dcrdata's Insight API
    /// served it on 2026-11-29: its id is the network's, not one core
    /// derived.
    const DECRED_TXID: &str = "12d2f0a8c4e4335884762f2df572dee613ec41fa1b64d3be813c25dd9ddd85a5";
    const DECRED_RAW: &str = "0100000001813b7429b5967482ca59e5d1558f22b7175d4c5cdb53ca8c2f5c51fbd81883a50200000000ffffffff02dc2ff7580000000000001976a914c8b000ccb87590076a4f4f45502f0f2c8ab92e8d88ac687a71060000000000001976a914da4f9741bdb6a0a284183070eac5a8752e1cc6f388ac0000000000000000018c866c5f000000009e850100000000006a47304402203fbae42e4eaec43dc9b7a16cdad8798282f0b192d2884fa7f7dc6bdb177a2d6c022067ad9560815f8f1157063981967528b9e0642f25079eaf521bb1380cb58650c3012103da2b1c13507c9b96b399520c3233f6c81eb4beed2d30be8077ad3a04854e4fec";

    /// A Decred transaction's outputs are read from its full serialization,
    /// and only when its prefix hashes to the txid it is named by.
    #[test]
    fn a_decred_transaction_is_read_only_under_its_own_id() {
        let raw = hex::decode(DECRED_RAW).unwrap();
        let outputs = decred_transaction_outputs(&raw, DECRED_TXID.parse().unwrap()).unwrap();
        let p2pkh = |hash: &str| hex::decode(format!("76a914{hash}88ac")).unwrap();
        assert_eq!(
            outputs,
            [
                (
                    1_492_594_652,
                    0,
                    p2pkh("c8b000ccb87590076a4f4f45502f0f2c8ab92e8d")
                ),
                (
                    108_100_200,
                    0,
                    p2pkh("da4f9741bdb6a0a284183070eac5a8752e1cc6f3")
                ),
            ]
        );
        let other: Txid = "ff".repeat(32).parse().unwrap();
        assert!(decred_transaction_outputs(&raw, other).is_err());
        let mut trailing = raw.clone();
        trailing.push(0);
        assert!(decred_transaction_outputs(&trailing, DECRED_TXID.parse().unwrap()).is_err());
        // The prefix alone (serialization type 1) is not a full transaction.
        let mut prefix_only = raw.clone();
        prefix_only[2] = 1;
        assert!(decred_transaction_outputs(&prefix_only, DECRED_TXID.parse().unwrap()).is_err());
    }

    /// An output's amount and script are its transaction's: an amount the
    /// indexer understates is refused, as Decred's signatures would not
    /// commit to it.
    #[tokio::test]
    async fn an_understated_decred_amount_is_refused() {
        for (listed, accepted) in [(1_492_594_652u64, true), (1_000_000, false)] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/addr/DsHolder/utxo"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
                    "txid": DECRED_TXID, "vout": 0, "satoshis": listed, "confirmations": 6,
                }])))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path(format!("/rawtx/{DECRED_TXID}")))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(json!({"rawtx": DECRED_RAW})),
                )
                .mount(&server)
                .await;
            let read = InsightClient::new(std::sync::Arc::new(vec![server.uri()]))
                .fetch_verified_outputs("DsHolder")
                .await;
            assert_eq!(read.is_ok(), accepted, "{listed}");
            if let Ok(outputs) = read {
                assert_eq!(outputs.len(), 1);
                assert_eq!(outputs[0].input.value, listed);
                assert!(outputs[0].confirmed);
            }
        }
    }

    /// Amounts that overflow what they net to, or a negative one, are
    /// refused rather than panicking: Decred's `value` is a float that
    /// converts to atoms saturating.
    #[tokio::test]
    async fn amounts_that_overflow_or_go_negative_are_refused() {
        let address = "DsYrXZYrqHsYF1SnzQYnpeJff23fTukHTV5";
        for values in [[1e300, 1e300], [0.5, -0.1]] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/txs"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "pagesTotal": 1,
                    "txs": [{
                        "txid": "37".repeat(32), "blockheight": 1, "time": 1_764_000_000,
                        "vin": [],
                        "vout": [
                            {"value": values[0], "scriptPubKey": {"addresses": [address]}},
                            {"value": values[1], "scriptPubKey": {"addresses": [address]}},
                        ],
                    }],
                })))
                .mount(&server)
                .await;
            let page = InsightClient::new(std::sync::Arc::new(vec![server.uri()]))
                .fetch_history_page(address, None)
                .await;
            assert!(page.is_err(), "{values:?}");
        }
    }

    /// BitPay's Insight writes an output's amount as text and pages from 0.
    /// The rows are the changes to the address; a coinbase states no fee and
    /// an asset unlock, which spends no input, a negative one.
    #[tokio::test]
    async fn a_dash_history_reads_to_its_last_page() {
        let unlocked = "yStvD597am8AEy6wgqb112mExYD1ipKk7C";
        let pays = |address: &str, value: &str| json!({"value": value, "scriptPubKey": {"addresses": [address]}});
        let sent = json!({
            "txid": "c1b881506fca01e698fe77c33050aaec8d1b910a22b408c09d24db44c3119309",
            "blockheight": 1_617_611, "confirmations": 1, "time": 1_798_266_073,
            "fees": 0.0000044,
            "vin": [
                {"addr": DASH_ADDRESS, "valueSat": 3_000_029_515u64, "value": 30.00029515},
                {"addr": DASH_ADDRESS, "valueSat": 998_348, "value": 0.00998348},
            ],
            "vout": [
                pays(DASH_ADDRESS, "0.00997423"),
                pays("yOther1", "10.00010000"),
                pays("yOther2", "10.00010000"),
                pays("yOther3", "10.00010000"),
            ],
        });
        let coinbase = json!({
            "txid": "cb".repeat(32), "blockheight": 1_617_600, "time": 1_798_265_000,
            "vin": [{"coinbase": "03", "sequence": 0, "n": 0}],
            "vout": [pays(DASH_ADDRESS, "0.50000000")],
        });
        let server = MockServer::start().await;
        for (page, txs) in [("0", json!([sent])), ("1", json!([coinbase]))] {
            Mock::given(method("GET"))
                .and(path("/txs"))
                .and(wiremock::matchers::query_param("address", DASH_ADDRESS))
                .and(wiremock::matchers::query_param("pageNum", page))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(json!({"pagesTotal": 2, "txs": txs})),
                )
                .mount(&server)
                .await;
        }
        let client = InsightClient::new(std::sync::Arc::new(vec![server.uri()]));
        let first = client.fetch_history_page(DASH_ADDRESS, None).await.unwrap();
        assert_eq!(first.items.len(), 1);
        assert_eq!(first.items[0].net_sats, -3_000_030_440);
        assert_eq!(first.items[0].fee_sats, Some(440));
        assert!(first.items[0].confirmed);
        let last = client
            .fetch_history_page(DASH_ADDRESS, first.next_cursor.as_deref())
            .await
            .unwrap();
        assert_eq!(last.items[0].net_sats, 50_000_000);
        assert_eq!(last.items[0].fee_sats, None);
        assert_eq!(last.next_cursor, None);

        let unlock = json!({"pagesTotal": 1, "txs": [{
            "txid": "2997f9420f0dbdf4685dc51aee41813ae0247e1787e2137c5be8a9e3f0f87677",
            "blockheight": 1_617_590, "time": 1_798_263_843, "fees": -1.20360703,
            "vin": [], "vout": [pays(unlocked, "1.20360703")],
        }]});
        let (_server, client) = serving("/txs", unlock).await;
        let page = client.fetch_history_page(unlocked, None).await.unwrap();
        assert_eq!(page.items[0].net_sats, 120_360_703);
        assert_eq!(page.items[0].fee_sats, None);
    }

    /// A page with an amount that does not read, or a full one that does not
    /// say how many follow, is refused rather than shown short.
    #[tokio::test]
    async fn a_malformed_or_unbounded_page_is_refused() {
        let row = |value: &str| {
            json!({
                "txid": "c1".repeat(32), "blockheight": 7, "time": 1_798_266_073, "vin": [],
                "vout": [{"value": value, "scriptPubKey": {"addresses": [DASH_ADDRESS]}}],
            })
        };
        for value in ["", "ten", "-1.00000000", "0.123456789"] {
            let answer = json!({"pagesTotal": 1, "txs": [row(value)]});
            let (_server, client) = serving("/txs", answer).await;
            let page = client.fetch_history_page(DASH_ADDRESS, None).await;
            assert!(page.is_err(), "{value:?}");
        }
        let (_server, client) = serving("/txs", json!({"txs": vec![row("1.0"); 10]})).await;
        assert!(client.fetch_history_page(DASH_ADDRESS, None).await.is_err());
    }

    /// A transaction is confirmed by the block it names; in the mempool its
    /// `time` is when it was asked for, which dates nothing. Another
    /// transaction's answer is refused, and one the node does not know is no
    /// transaction.
    #[tokio::test]
    async fn a_status_is_the_transactions_own() {
        let txid = "c1b881506fca01e698fe77c33050aaec8d1b910a22b408c09d24db44c3119309";
        let at = format!("/tx/{txid}");
        let answer = |txid: &str, height: i64| json!({"txid": txid, "blockheight": height, "time": 1_798_266_073});
        let (_server, client) = serving(&at, answer(txid, 1_617_611)).await;
        let mined = client.fetch_tx_status(txid).await.unwrap();
        assert!(mined.confirmed);
        assert_eq!(mined.block_height, Some(1_617_611));
        assert_eq!(mined.block_time, Some(1_798_266_073));
        assert_eq!(client.fetch_listing(txid).await.unwrap(), Some(true));

        let (_server, client) = serving(&at, answer(txid, -1)).await;
        let pending = client.fetch_tx_status(txid).await.unwrap();
        assert!(!pending.confirmed);
        assert_eq!((pending.block_height, pending.block_time), (None, None));
        assert_eq!(client.fetch_listing(txid).await.unwrap(), Some(false));

        let (_server, client) = serving(&at, answer(&"ab".repeat(32), 1_617_611)).await;
        assert!(client.fetch_tx_status(txid).await.is_err());

        let server = MockServer::start().await;
        Mock::given(path(at))
            .respond_with(ResponseTemplate::new(404).set_body_string("Not found"))
            .mount(&server)
            .await;
        let client = InsightClient::new(std::sync::Arc::new(vec![server.uri()]));
        assert!(client.fetch_tx_status(txid).await.is_err());
        assert_eq!(client.fetch_listing(txid).await.unwrap(), None);
    }

    /// The tip is `GET /status`'s block count, wherever the server puts it.
    #[tokio::test]
    async fn the_tip_is_read_from_either_insight() {
        for answer in [
            json!({"info": {"version": 1, "blocks": 1_617_611, "network": "testnet"}}),
            json!({"blocks": 1_617_611, "testnet": true}),
        ] {
            let (_server, client) = serving("/status", answer).await;
            assert_eq!(client.fetch_tip_height().await.unwrap(), 1_617_611);
        }
        let (_server, client) = serving("/status", json!({"info": {}})).await;
        assert!(client.fetch_tip_height().await.is_err());
    }
}
