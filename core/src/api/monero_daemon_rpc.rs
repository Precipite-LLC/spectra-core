//! The Monero daemon RPC adapter: the HTTP transport `monero-daemon-rpc`
//! speaks over, a daemon checked to be on the expected network, synced and on
//! a supported hard fork, and what two daemons have to state alike. Scanning
//! and signing stay on the device, in `send::monero_local`.

use crate::api::error::{ApiError, OrDecode};
use crate::api::http::{
    AGREED_WITHIN, HttpClient, RetryProfile, agreed, answers, servers_disagree,
};
use crate::registry::Chain;
use monero_daemon_rpc::{HttpTransport, MoneroDaemon};
use monero_wallet::ed25519::Point;
use monero_wallet::interface::{
    EvaluateUnlocked, InterfaceError, ProvidesBlockchainMeta, ProvidesDecoys, ProvidesOutputs,
    ProvidesUnvalidatedDecoys, RingCtOutputInformation, TransactionsError,
};
use serde_json::json;
use std::collections::BTreeMap;

#[derive(Clone)]
pub(crate) struct DaemonTransport {
    endpoint: String,
}
impl HttpTransport for DaemonTransport {
    async fn post(
        &self,
        route: &str,
        body: Vec<u8>,
        limit: Option<usize>,
    ) -> Result<Vec<u8>, InterfaceError> {
        let error = |e: String| InterfaceError::InterfaceError(e);
        let url = format!("{}/{}", self.endpoint.trim_end_matches('/'), route);
        let response = HttpClient::shared()
            .reqwest_client()
            .post(url)
            .body(body)
            .send()
            .await
            .map_err(|e| error(e.to_string()))?
            .error_for_status()
            .map_err(|e| error(e.to_string()))?;
        let limit = limit.unwrap_or(100 * 1024 * 1024).min(100 * 1024 * 1024);
        crate::api::http::read_limited(response, limit)
            .await
            .map_err(|e| error(e.to_string()))?
            .ok_or_else(|| error("Monero response exceeds size limit".into()))
    }
}
pub(crate) type Daemon = MoneroDaemon<DaemonTransport>;

/// What the daemon at `endpoint` answers at `route`.
async fn ask(
    endpoint: &str,
    route: &str,
    body: &serde_json::Value,
) -> Result<serde_json::Value, ApiError> {
    let url = format!("{}/{route}", endpoint.trim_end_matches('/'));
    HttpClient::shared()
        .post_json(&url, body, RetryProfile::ChainRead)
        .await
}

/// The JSON-RPC result of `method`: `None` where the daemon answers with an
/// error.
async fn json_rpc(
    endpoint: &str,
    method: &str,
    params: serde_json::Value,
) -> Result<Option<serde_json::Value>, ApiError> {
    let call = json!({"jsonrpc": "2.0", "id": "0", "method": method, "params": params});
    let answer = ask(endpoint, "json_rpc", &call).await?;
    if !answer["error"].is_null() {
        return Ok(None);
    }
    match &answer["result"] {
        serde_json::Value::Null => Err(ApiError::decode("Monero daemon: missing result")),
        result => Ok(Some(result.clone())),
    }
}

/// The `get_info` of the daemon at `endpoint`.
async fn info(endpoint: &str) -> Result<serde_json::Value, ApiError> {
    ask(endpoint, "get_info", &json!({})).await
}

/// [`info`], of a daemon that is synchronized.
async fn synchronized(endpoint: &str) -> Result<serde_json::Value, ApiError> {
    let info = info(endpoint).await?;
    if info["synchronized"].as_bool() != Some(true) {
        return Err(ApiError::Decode("Monero daemon is not synchronized".into()));
    }
    Ok(info)
}

/// How many blocks the chain holds by the word of two of `endpoints`'
/// servers, or of the only one there is: the most that two hold, so that
/// none alone can state blocks there are not, or beside two others hide the
/// newest. Two that hold `enough` settle it.
pub(crate) async fn agreed_height(endpoints: &[String], enough: u64) -> Result<u64, ApiError> {
    let settled = |given: &[u64], _: usize| given.iter().filter(|h| **h >= enough).count() >= 2;
    let mut asked = answers(endpoints, AGREED_WITHIN, settled, |endpoint| async move {
        synchronized(&endpoint).await?["height"]
            .as_u64()
            .or_decode("Monero daemon info: missing height")
    })
    .await;
    asked
        .given
        .sort_unstable_by_key(|height| std::cmp::Reverse(*height));
    match asked.given.get(1) {
        Some(height) => Ok(*height),
        None => asked.only(),
    }
}

/// What a scan up to a block has to have found the chain to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BlockState {
    /// The block's hash, which commits to every block before it and to
    /// their transactions.
    pub hash: [u8; 32],
    /// How many RingCT outputs the chain holds through the block. A scan
    /// numbers the outputs it finds by the count its daemon states, which no
    /// hash commits to. `None` where the daemon has none: before RingCT.
    pub outputs: Option<u64>,
}

/// The state of the chain through block `number` as two of `endpoints`'
/// servers, or the only one there is, state it ([`agreed`]).
pub(crate) async fn agreed_block(
    endpoints: &[String],
    number: u64,
) -> Result<BlockState, ApiError> {
    agreed(
        endpoints,
        |one, other| one == other,
        |endpoint| async move {
            let (hash, outputs) = tokio::try_join!(
                block_hash(&endpoint, number),
                outputs_through(&endpoint, number)
            )?;
            Ok(BlockState { hash, outputs })
        },
    )
    .await
}

/// The hash of block `number` on the chain of the daemon at `endpoint`.
async fn block_hash(endpoint: &str, number: u64) -> Result<[u8; 32], ApiError> {
    let missing = || ApiError::rejected("The Monero daemon does not hold this block");
    let hash = json_rpc(endpoint, "on_get_block_hash", json!([number]))
        .await?
        .ok_or_else(missing)?;
    let hash = hash.as_str().or_decode("Monero block hash: not text")?;
    let hash = <[u8; 32]>::try_from(hex::decode(hash)?.as_slice())
        .map_err(|_| ApiError::decode("Monero block hash: malformed"))?;
    // monerod also says so of a block it does not hold.
    if hash == [0; 32] {
        return Err(missing());
    }
    Ok(hash)
}

/// How many RingCT outputs the chain of the daemon at `endpoint` holds
/// through block `number`; `None` where it has no such count, as before
/// RingCT. monerod reads a range that ends at 0 as the whole chain, so block
/// 0 is not asked about.
async fn outputs_through(endpoint: &str, number: u64) -> Result<Option<u64>, ApiError> {
    if number == 0 {
        return Ok(None);
    }
    let range = json!({
        "amounts": [0],
        "from_height": number,
        "to_height": number,
        "cumulative": true,
        "binary": false,
    });
    let Some(answer) = json_rpc(endpoint, "get_output_distribution", range).await? else {
        return Ok(None);
    };
    answer["distributions"][0]["distribution"][0]
        .as_u64()
        .map(Some)
        .or_decode("Monero output distribution: one count expected")
}

/// Refuse a daemon whose network type is not `chain`'s.
pub(crate) async fn verify_network(endpoint: &str, chain: Chain) -> Result<(), ApiError> {
    let info = info(endpoint).await?;
    let expected = chain.monero_network_name()?;
    match info["nettype"].as_str() {
        Some(network) if network == expected => Ok(()),
        Some(network) => Err(ApiError::wrong_network(format!(
            "Monero daemon is on the wrong network: {network}, not {expected}"
        ))),
        None => Err(ApiError::decode("Monero daemon info: missing nettype")),
    }
}

/// A daemon to send through: synchronized, and on the hard fork core signs
/// for.
pub(crate) async fn daemon(endpoint: &str) -> Result<Daemon, ApiError> {
    synchronized(endpoint).await?;
    let fork = json_rpc(endpoint, "hard_fork_info", json!({})).await?;
    if fork.is_none_or(|fork| fork["version"].as_u64() != Some(16)) {
        return Err(ApiError::Decode(
            "Unsupported Monero hard fork; update before sending".into(),
        ));
    }
    connect(endpoint).await
}

/// The client of the daemon at `endpoint`, asked nothing of its chain yet.
async fn connect(endpoint: &str) -> Result<Daemon, ApiError> {
    let transport = DaemonTransport {
        endpoint: endpoint.into(),
    };
    MoneroDaemon::new(transport).await.map_err(ApiError::decode)
}

/// How far back the decoy selection reads how many outputs a block makes: a
/// year of blocks.
const DECOY_RATE_BLOCKS: usize = 365 * 24 * 60 * 60 / monero_wallet::BLOCK_TIME;

/// A daemon as the source of one transaction's decoys. Which outputs are
/// drawn follows from the counts it states, and which are kept from what it
/// states of each: false ones would leave the output spent the only
/// plausible member of its ring, or make a transaction no other daemon
/// takes. Everything stated is kept, and [`Self::confirm`] holds it against
/// other daemons. The counts are read once for all of the inputs.
pub(crate) struct DecoySource<'a> {
    daemon: &'a Daemon,
    /// The newest block decoys are drawn from.
    block: usize,
    /// How many RingCT outputs the chain holds through each block, from the
    /// first that makes any up to `block`.
    distribution: Vec<u64>,
    /// What the daemon stated of each output it was asked for, by index.
    stated: parking_lot::Mutex<BTreeMap<u64, RingCtOutputInformation>>,
}

impl<'a> DecoySource<'a> {
    pub(crate) async fn read(daemon: &'a Daemon, block: u64) -> Result<Self, ApiError> {
        let block = usize::try_from(block).map_err(ApiError::invalid)?;
        let distribution = ProvidesDecoys::ringct_output_distribution(daemon, ..=block)
            .await
            .map_err(ApiError::decode)?;
        Ok(Self {
            daemon,
            block,
            distribution,
            stated: Default::default(),
        })
    }

    /// The block at `position` of the distribution.
    fn block_at(&self, position: usize) -> Option<usize> {
        (self.block + 1 + position).checked_sub(self.distribution.len())
    }

    /// Refuse what the daemon stated unless two of `endpoints`' servers, or
    /// the only one there is, state the same: the three counts the
    /// selection scales by, and each output it was asked for, which has to
    /// be in the block the distribution puts it in.
    pub(crate) async fn confirm(&self, endpoints: &[String]) -> Result<(), ApiError> {
        let newest = self.distribution.len().saturating_sub(1);
        let counts: Vec<(u64, u64)> = [
            0,
            monero_wallet::DEFAULT_LOCK_WINDOW - 1,
            DECOY_RATE_BLOCKS.min(newest),
        ]
        .into_iter()
        .filter_map(|back| {
            let position = newest.checked_sub(back)?;
            let block = self.block_at(position).filter(|block| *block > 0)?;
            Some((block as u64, *self.distribution.get(position)?))
        })
        .collect();
        let stated = self.stated.lock().clone();
        let indexes: Vec<u64> = stated.keys().copied().collect();
        let (through, outputs) = agreed(
            endpoints,
            |one, other| one == other,
            |endpoint| {
                let (counts, indexes) = (&counts, &indexes);
                async move {
                    let through = futures::future::try_join_all(
                        counts
                            .iter()
                            .map(|(block, _)| outputs_through(&endpoint, *block)),
                    )
                    .await?;
                    let outputs = connect(&endpoint)
                        .await?
                        .ringct_outputs(indexes)
                        .await
                        .map_err(ApiError::decode)?;
                    Ok((through, outputs))
                }
            },
        )
        .await?;
        let placed = |index: u64, output: &RingCtOutputInformation| {
            let position = self
                .distribution
                .partition_point(|through| *through <= index);
            self.block_at(position) == Some(output.block_number)
        };
        let same = through
            .iter()
            .zip(&counts)
            .all(|(theirs, (_, ours))| *theirs == Some(*ours))
            && outputs.iter().eq(stated.values())
            && stated.iter().all(|(index, output)| placed(*index, output));
        if same {
            Ok(())
        } else {
            Err(servers_disagree())
        }
    }
}

impl ProvidesBlockchainMeta for DecoySource<'_> {
    async fn latest_block_number(&self) -> Result<usize, InterfaceError> {
        Ok(self.block)
    }
}

impl ProvidesUnvalidatedDecoys for DecoySource<'_> {
    /// The one distribution read, which is of the one range asked for: every
    /// block up to the newest decoys are drawn from.
    async fn ringct_output_distribution(
        &self,
        _range: impl Send + std::ops::RangeBounds<usize>,
    ) -> Result<Vec<u64>, InterfaceError> {
        Ok(self.distribution.clone())
    }

    async fn unlocked_ringct_outputs(
        &self,
        indexes: &[u64],
        _evaluate_unlocked: EvaluateUnlocked,
    ) -> Result<Vec<Option<[Point; 2]>>, TransactionsError> {
        let outputs = self.daemon.ringct_outputs(indexes).await?;
        self.stated
            .lock()
            .extend(indexes.iter().copied().zip(outputs.iter().copied()));
        Ok(outputs
            .iter()
            .map(|output| {
                let key = output.key.decompress().filter(|_| output.unlocked)?;
                Some([key, output.commitment])
            })
            .collect())
    }
}

/// The transactions waiting in the daemon's pool, each with its hash. A
/// transaction that leaves the pool between reading the hashes and reading
/// the transactions has the pool read again, once.
pub(crate) async fn pool_transactions(
    daemon: &Daemon,
) -> Result<
    Vec<(
        [u8; 32],
        monero_wallet::transaction::Transaction<monero_wallet::transaction::Pruned>,
    )>,
    ApiError,
> {
    use monero_wallet::interface::{ProvidesTransactions, TransactionsError};
    #[derive(serde::Deserialize)]
    struct Hashes {
        status: String,
        // monerod leaves an empty list out.
        #[serde(default)]
        tx_hashes: Vec<String>,
    }
    let mut attempts = 0;
    loop {
        attempts += 1;
        let hashes: Hashes = serde_json::from_str(
            &daemon
                .rpc_call("get_transaction_pool_hashes", None, 4 * 1024 * 1024)
                .await
                .map_err(ApiError::decode)?,
        )?;
        if hashes.status != "OK" {
            return Err(ApiError::decode(format!(
                "Monero pool: daemon answered {}",
                hashes.status
            )));
        }
        let hashes = hashes
            .tx_hashes
            .iter()
            .map(|hash| {
                <[u8; 32]>::try_from(hex::decode(hash)?.as_slice())
                    .map_err(|_| ApiError::decode("Monero pool: malformed transaction hash"))
            })
            .collect::<Result<Vec<_>, ApiError>>()?;
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        // Each transaction is checked against its hash as it is read.
        match daemon.pruned_transactions(&hashes).await {
            Ok(transactions) => return Ok(hashes.into_iter().zip(transactions).collect()),
            Err(TransactionsError::TransactionNotFound) if attempts < 2 => continue,
            Err(e) => return Err(ApiError::decode(e.to_string())),
        }
    }
}

/// Transactions by hash, each checked against its hash, with the height of
/// the block that holds it: `None` while it waits in the pool.
pub(crate) async fn placed_transactions(
    daemon: &Daemon,
    hashes: &[[u8; 32]],
) -> Result<
    Vec<(
        monero_wallet::transaction::Transaction<monero_wallet::transaction::Pruned>,
        Option<u64>,
    )>,
    ApiError,
> {
    use monero_wallet::interface::ProvidesTransactions;
    if hashes.is_empty() {
        return Ok(Vec::new());
    }
    let hex_hashes: Vec<String> = hashes.iter().map(hex::encode).collect();
    let response: serde_json::Value = serde_json::from_str(
        &daemon
            .rpc_call(
                "get_transactions",
                Some(serde_json::to_string(&serde_json::json!({
                    "txs_hashes": hex_hashes,
                    "decode_as_json": false,
                    "prune": true,
                }))?),
                4 * 1024 * 1024,
            )
            .await
            .map_err(ApiError::decode)?,
    )?;
    if response["status"].as_str() != Some("OK") {
        return Err(ApiError::decode("Monero transactions: daemon refused"));
    }
    if response["missed_tx"]
        .as_array()
        .is_some_and(|missed| !missed.is_empty())
    {
        return Err(ApiError::decode(
            "The daemon does not know this transaction",
        ));
    }
    let rows = response["txs"]
        .as_array()
        .filter(|rows| rows.len() == hashes.len())
        .or_decode("Monero transactions: one row per transaction expected")?;
    let mut heights = Vec::with_capacity(rows.len());
    for (row, hash) in rows.iter().zip(&hex_hashes) {
        if !row["tx_hash"]
            .as_str()
            .is_some_and(|actual| actual.eq_ignore_ascii_case(hash))
        {
            return Err(ApiError::decode("Monero transactions: hash mismatch"));
        }
        heights.push(
            if row["in_pool"]
                .as_bool()
                .or_decode("Monero transactions: missing pool membership")?
            {
                None
            } else {
                Some(
                    row["block_height"]
                        .as_u64()
                        .or_decode("Monero transactions: missing block height")?,
                )
            },
        );
    }
    let transactions = daemon
        .pruned_transactions(hashes)
        .await
        .map_err(|e| ApiError::decode(e.to_string()))?;
    Ok(transactions.into_iter().zip(heights).collect())
}

/// [`placed_transactions`], where two of `endpoints`' servers, or the only
/// one there is, place each alike.
pub(crate) async fn agreed_transactions(
    endpoints: &[String],
    hashes: &[[u8; 32]],
) -> Result<
    Vec<(
        monero_wallet::transaction::Transaction<monero_wallet::transaction::Pruned>,
        Option<u64>,
    )>,
    ApiError,
> {
    agreed(
        endpoints,
        // The hashes commit to the transactions themselves.
        |one: &Vec<(_, Option<u64>)>, other: &Vec<(_, Option<u64>)>| {
            one.iter()
                .map(|(_, at)| at)
                .eq(other.iter().map(|(_, at)| at))
        },
        |endpoint| async move { placed_transactions(&daemon(&endpoint).await?, hashes).await },
    )
    .await
}

/// The keys of the RingCT outputs at these global indexes, as two of
/// `endpoints`' servers, or the only one there is, state them.
pub(crate) async fn agreed_ring_keys(
    endpoints: &[String],
    indexes: &[u64],
) -> Result<Vec<[u8; 32]>, ApiError> {
    agreed(
        endpoints,
        |one, other| one == other,
        |endpoint| async move {
            Ok(daemon(&endpoint)
                .await?
                .ringct_outputs(indexes)
                .await
                .map_err(ApiError::decode)?
                .into_iter()
                .map(|output| output.key.to_bytes())
                .collect::<Vec<_>>())
        },
    )
    .await
}

/// Whether the chain or the pool has spent each key image, as two of
/// `endpoints`' servers, or the only one there is, answer it.
pub(crate) async fn agreed_images_spent(
    endpoints: &[String],
    images: &[[u8; 32]],
) -> Result<Vec<bool>, ApiError> {
    agreed(
        endpoints,
        |one, other| one == other,
        |endpoint| async move { key_images_spent(&daemon(&endpoint).await?, images).await },
    )
    .await
}

/// Whether a block or the pool of any daemon at `endpoints` that answers
/// spends one of `images`. That none does takes the answers of two servers,
/// or of the only one there is.
pub(crate) async fn any_image_spent(
    endpoints: &[String],
    images: &[[u8; 32]],
) -> Result<bool, ApiError> {
    let spent = |given: &[bool]| given.contains(&true);
    let asked = answers(
        endpoints,
        AGREED_WITHIN,
        |given, _| spent(given),
        |endpoint| async move {
            let images = key_images_spent(&daemon(&endpoint).await?, images).await?;
            Ok::<_, ApiError>(images.contains(&true))
        },
    )
    .await;
    if spent(&asked.given) {
        Ok(true)
    } else if asked.given.len() > 1 {
        Ok(false)
    } else {
        asked.only()
    }
}

/// Whether the chain or the pool of `daemon` has spent each key image.
async fn key_images_spent(daemon: &Daemon, images: &[[u8; 32]]) -> Result<Vec<bool>, ApiError> {
    if images.is_empty() {
        return Ok(Vec::new());
    }
    let response: serde_json::Value = serde_json::from_str(
        &daemon
            .rpc_call(
                "is_key_image_spent",
                Some(serde_json::to_string(&serde_json::json!({
                    "key_images": images.iter().map(hex::encode).collect::<Vec<_>>(),
                }))?),
                1024 * 1024,
            )
            .await
            .map_err(ApiError::decode)?,
    )?;
    if response["status"].as_str() != Some("OK") {
        return Err(ApiError::decode("Monero key images: daemon refused"));
    }
    response["spent_status"]
        .as_array()
        .filter(|status| status.len() == images.len())
        .or_decode("Monero key images: one status per key image expected")?
        .iter()
        .map(|status| {
            status
                .as_u64()
                .map(|status| status != 0)
                .or_decode("Monero key images: malformed status")
        })
        .collect()
}

pub(crate) async fn fetch_transaction_status(
    endpoint: &str,
    hash: &str,
) -> Result<crate::api::transaction_status::TransactionStatus, ApiError> {
    crate::api::transaction_status::validate_hex_hash(hash)?;
    let transport = DaemonTransport {
        endpoint: endpoint.into(),
    };
    let response: serde_json::Value = serde_json::from_slice(
        &transport
            .post(
                "get_transactions",
                serde_json::to_vec(
                    &serde_json::json!({"txs_hashes":[hash],"decode_as_json":false,"prune":true}),
                )?,
                Some(4 * 1024 * 1024),
            )
            .await
            .map_err(ApiError::decode)?,
    )?;
    monero_transaction_status(&response, hash)
}

fn monero_transaction_status(
    response: &serde_json::Value,
    hash: &str,
) -> Result<crate::api::transaction_status::TransactionStatus, ApiError> {
    use crate::api::transaction_status::TransactionStatus;
    if response["status"].as_str() != Some("OK") || response["untrusted"].as_bool() == Some(true) {
        return Err(ApiError::decode(
            "Monero status: daemon did not supply a trusted result",
        ));
    }
    if response["missed_tx"].as_array().is_some_and(|rows| {
        rows.iter().any(|value| {
            value
                .as_str()
                .is_some_and(|actual| actual.eq_ignore_ascii_case(hash))
        })
    }) {
        return Ok(TransactionStatus::Pending);
    }
    let rows = response["txs"]
        .as_array()
        .filter(|rows| rows.len() == 1)
        .or_decode("Monero status: expected one transaction")?;
    let row = &rows[0];
    if !row["tx_hash"]
        .as_str()
        .is_some_and(|actual| actual.eq_ignore_ascii_case(hash))
    {
        return Err(ApiError::decode("Monero status: transaction hash mismatch"));
    }
    if row["in_pool"]
        .as_bool()
        .or_decode("Monero status: missing pool membership")?
    {
        return Ok(TransactionStatus::Pending);
    }
    Ok(TransactionStatus::Confirmed {
        succeeded: true,
        block: Some(
            row["block_height"]
                .as_u64()
                .or_decode("Monero status: missing block height")?,
        ),
    })
}

#[cfg(test)]
mod agreement_tests {
    use super::*;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

    /// Mainnet's RingCT outputs 144713418 and 144713419, the first two of
    /// block 3560000, as a daemon's `get_outs.bin` gives them.
    const OUTPUTS: &str = "\
        011101010101020101140763726564697473050000000000000000046f7574738c0814066865696768740540\
        52360000000000036b65790a802c13eae8c3f7d789257da14229be912402230c1e08b70e30495c7f633037a1\
        62046d61736b0a804b9f9a29d04cba8436fd96a8565fddbc50881700baabc8b685c91a73f0d4edfa04747869\
        640a809f4977df2130b243c918b64a4cd22cc2fb3084c154ba6fb441d138304a1cabf908756e6c6f636b6564\
        0b011406686569676874054052360000000000036b65790a80cf732375dca0708a6d91d2e01e13c8eaade8c1\
        c5159b10e93b3516c7f670f95b046d61736b0a809b8b832a50fda3f242e7fffd22451bc7cc8cc67107300cd1\
        5290cf067f1e3ab204747869640a80ea19015f4097e6cbce8f9b65318a9facfad591882e3ab0f5a231d65b9d\
        d0486308756e6c6f636b65640b01067374617475730a084f4b08746f705f686173680a0009756e7472757374\
        65640b00";

    /// A daemon that states `through` RingCT outputs through block 3560000
    /// and gives `outputs` for the first two of the block's.
    async fn output_daemon(through: u64, outputs: &str) -> MockServer {
        let daemon = MockServer::start().await;
        let outputs = hex::decode(outputs).unwrap();
        Mock::given(any())
            .respond_with(move |request: &wiremock::Request| {
                if request.url.path() == "/get_outs.bin" {
                    return ResponseTemplate::new(200).set_body_bytes(outputs.clone());
                }
                let body: serde_json::Value = request.body_json().unwrap();
                let result = |id: &serde_json::Value, result: serde_json::Value| {
                    json!({"jsonrpc": "2.0", "id": id, "result": result})
                };
                // The batch the client asks a daemon's support with.
                let answer = if let Some(batch) = body.as_array() {
                    batch
                        .iter()
                        .map(|call| result(&call["id"], json!("00".repeat(32))))
                        .collect()
                } else {
                    let count = if body["params"]["from_height"] == 3_560_000 {
                        through
                    } else {
                        144_713_418
                    };
                    let counts = json!({"distributions": [{"distribution": [count]}]});
                    result(&body["id"], counts)
                };
                ResponseTemplate::new(200).set_body_json(answer)
            })
            .mount(&daemon)
            .await;
        daemon
    }

    /// Whether the decoys `source` gives stand once `asked` are.
    async fn confirmed(source: &MockServer, asked: [&MockServer; 2]) -> bool {
        let daemon = connect(&source.uri()).await.unwrap();
        let decoys = DecoySource {
            daemon: &daemon,
            block: 3_560_000,
            distribution: vec![144_713_418, 144_713_525],
            stated: Default::default(),
        };
        let indexes = [144_713_418, 144_713_419];
        ProvidesDecoys::unlocked_ringct_outputs(&decoys, &indexes, EvaluateUnlocked::Normal)
            .await
            .unwrap();
        decoys.confirm(&asked.map(MockServer::uri)).await.is_ok()
    }

    /// Decoys are kept only where a second daemon counts as many outputs
    /// and states each one drawn alike.
    #[tokio::test]
    async fn decoys_only_one_daemon_states_are_refused() {
        // The second output's key, with its last bits changed.
        let forged = OUTPUTS.replace("7f670f95", "7f670f96");
        assert_ne!(forged, OUTPUTS);
        let honest = output_daemon(144_713_525, OUTPUTS).await;
        let other = output_daemon(144_713_525, OUTPUTS).await;
        let miscounting = output_daemon(144_713_526, OUTPUTS).await;
        let forging = output_daemon(144_713_525, &forged).await;
        assert!(confirmed(&honest, [&honest, &other]).await);
        assert!(!confirmed(&honest, [&honest, &miscounting]).await);
        assert!(!confirmed(&forging, [&forging, &honest]).await);
        assert!(!confirmed(&forging, [&honest, &other]).await);
    }

    /// The chain is as long as two daemons hold it: one alone neither adds
    /// blocks nor, beside two others, hides the newest.
    #[tokio::test]
    async fn the_chain_is_as_long_as_two_daemons_hold_it() {
        let mut daemons = Vec::new();
        for height in [100, 1000, 101] {
            let daemon = MockServer::start().await;
            Mock::given(any())
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"synchronized": true, "height": height})),
                )
                .mount(&daemon)
                .await;
            daemons.push(daemon);
        }
        let absent = MockServer::start().await;
        let uris: Vec<String> = daemons.iter().map(MockServer::uri).collect();
        assert_eq!(agreed_height(&uris, u64::MAX).await, Ok(101));
        assert_eq!(agreed_height(&uris[..2], u64::MAX).await, Ok(100));
        assert_eq!(agreed_height(&uris[..1], u64::MAX).await, Ok(100));
        let one_silent = [uris[0].clone(), absent.uri()];
        assert!(agreed_height(&one_silent, u64::MAX).await.is_err());
    }

    /// A key image is free only where two daemons say so, and one that
    /// spends it is enough to say it is not.
    #[tokio::test]
    async fn a_key_image_is_unspent_by_two_daemons_word() {
        let mut daemons = Vec::new();
        for status in [0, 0, 2] {
            let daemon = MockServer::start().await;
            Mock::given(any())
                .respond_with(move |request: &wiremock::Request| {
                    let answer = |body: serde_json::Value| {
                        ResponseTemplate::new(200).set_body_json(body)
                    };
                    match request.url.path() {
                        "/get_info" => return answer(json!({"synchronized": true})),
                        "/is_key_image_spent" => {
                            return answer(json!({"status": "OK", "spent_status": [status]}));
                        }
                        _ => {}
                    }
                    let body: serde_json::Value = request.body_json().unwrap();
                    let result = |id: &serde_json::Value, result: serde_json::Value| {
                        json!({"jsonrpc": "2.0", "id": id, "result": result})
                    };
                    // The batch the client asks a daemon's support with.
                    answer(match body.as_array() {
                        Some(batch) => batch
                            .iter()
                            .map(|call| result(&call["id"], json!("00".repeat(32))))
                            .collect(),
                        None => result(&body["id"], json!({"version": 16})),
                    })
                })
                .mount(&daemon)
                .await;
            daemons.push(daemon);
        }
        let absent = MockServer::start().await;
        let uris: Vec<String> = daemons.iter().map(MockServer::uri).collect();
        let images = [[7; 32]];
        assert_eq!(any_image_spent(&uris[..2], &images).await, Ok(false));
        assert_eq!(any_image_spent(&uris[..1], &images).await, Ok(false));
        assert_eq!(any_image_spent(&uris[1..], &images).await, Ok(true));
        let one_silent = [uris[0].clone(), absent.uri()];
        assert!(any_image_spent(&one_silent, &images).await.is_err());
    }
}

#[cfg(test)]
mod transaction_status_tests {
    use super::*;
    use crate::api::transaction_status::TransactionStatus;
    use serde_json::json;

    #[test]
    fn missing_or_pool_transaction_cannot_become_a_failed_execution() {
        assert_eq!(
            monero_transaction_status(&json!({"status":"OK","missed_tx":["h"]}), "h").unwrap(),
            TransactionStatus::Pending
        );
        let mut response = json!({"status":"OK","untrusted":false,"txs":[{"tx_hash":"h","in_pool":true,"block_height":123}]});
        assert_eq!(
            monero_transaction_status(&response, "h").unwrap(),
            TransactionStatus::Pending
        );
        response["txs"][0]["in_pool"] = json!(false);
        assert_eq!(
            monero_transaction_status(&response, "h").unwrap(),
            TransactionStatus::Confirmed {
                succeeded: true,
                block: Some(123)
            }
        );
        assert!(monero_transaction_status(&response, "other").is_err());
        response["untrusted"] = json!(true);
        assert!(monero_transaction_status(&response, "h").is_err());
    }
}
