//! The Kaspa REST adapter (`api.kaspa.org`): balances, UTXOs, history,
//! transaction status and submission, in sompi (1e-8 KAS).

use crate::api::error::{ApiError, OrDecode};
use serde::{Deserialize, Serialize};

use crate::api::http::{HttpClient, RetryProfile, race, race_agreed};
use crate::api::utxo::Txid;
use crate::registry::Chain;

#[derive(Debug, Deserialize)]
struct ApiBalance {
    #[serde(default)]
    balance: u64,
}

#[derive(Debug, Deserialize)]
struct ApiUtxo {
    address: String,
    outpoint: ApiOutpoint,
    #[serde(rename = "utxoEntry")]
    utxo_entry: ApiUtxoEntry,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiOutpoint {
    transaction_id: String,
    index: u32,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiUtxoEntry {
    amount: String,
    script_public_key: ApiScriptPublicKey,
    is_coinbase: Option<bool>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ApiScriptPublicKey {
    /// api.kaspa.org leaves version 0 out, as protobuf's JSON leaves out a
    /// default (2026-11-26); any other version is written.
    #[serde(default)]
    version: u32,
    script_public_key: String,
}

/// api.kaspa.org answers in snake_case. These were read as camelCase, so
/// every field fell to its default: no transaction id, no block, and no
/// address on any input or output.
#[derive(Debug, Deserialize, Default)]
struct ApiTxEntry {
    #[serde(default)]
    transaction_id: String,
    /// Unix milliseconds.
    #[serde(default)]
    block_time: u64,
    #[serde(default)]
    accepting_block_blue_score: Option<u64>,
    #[serde(default)]
    inputs: Vec<ApiTxInput>,
    #[serde(default)]
    outputs: Vec<ApiTxOutput>,
}

#[derive(Debug, Deserialize, Default)]
struct ApiTxInput {
    #[serde(default)]
    previous_outpoint_address: Option<String>,
    #[serde(default)]
    previous_outpoint_amount: Option<u64>,
}

#[derive(Debug, Deserialize, Default)]
struct ApiTxOutput {
    #[serde(default)]
    amount: u64,
    #[serde(default)]
    script_public_key_address: Option<String>,
}

/// What a transaction's id commits to, but for its input's signatures, at a
/// lock time of 0 and no gas: the fields kaspa-rest serves of one, which are
/// all but each input's sequence.
pub(crate) struct KaspaIdBody {
    pub version: u16,
    pub inputs: Vec<(Txid, u32)>,
    pub outputs: Vec<KaspaIdOutput>,
    pub subnetwork: [u8; 20],
    pub payload: Vec<u8>,
}

pub(crate) struct KaspaIdOutput {
    pub amount: u64,
    pub script_version: u16,
    pub script: Vec<u8>,
    /// The covenant it continues and the input that lets it, from version 1.
    pub covenant: Option<(u16, [u8; 32])>,
}

impl KaspaIdBody {
    /// The id with the `n`th input's sequence `sequence(n)`: rusty-kaspa's
    /// `id_v0`, keyed BLAKE2b-256 of the whole, and from version 1 `id_v1`,
    /// keyed BLAKE3 of the payload's digest and the rest's
    /// (`consensus/core/src/hashing/tx.rs`). Each signature script is written
    /// empty, so signing does not change it.
    pub(crate) fn id(&self, sequence: impl Fn(usize) -> u64) -> [u8; 32] {
        let mut body = Vec::new();
        let count = |body: &mut Vec<u8>, len: usize| body.extend((len as u64).to_le_bytes());
        body.extend(self.version.to_le_bytes());
        count(&mut body, self.inputs.len());
        for (at, (txid, index)) in self.inputs.iter().enumerate() {
            body.extend(txid.display_bytes());
            body.extend(index.to_le_bytes());
            count(&mut body, 0);
            body.extend(sequence(at).to_le_bytes());
        }
        count(&mut body, self.outputs.len());
        for output in &self.outputs {
            body.extend(output.amount.to_le_bytes());
            body.extend(output.script_version.to_le_bytes());
            count(&mut body, output.script.len());
            body.extend(&output.script);
            if self.version > 0 {
                body.push(u8::from(output.covenant.is_some()));
                if let Some((input, covenant)) = &output.covenant {
                    body.extend(input.to_le_bytes());
                    body.extend(covenant);
                }
            }
        }
        body.extend(0u64.to_le_bytes()); // lock time
        body.extend(self.subnetwork);
        body.extend(0u64.to_le_bytes()); // gas
        if self.version == 0 {
            count(&mut body, self.payload.len());
            body.extend(&self.payload);
            let hash = blake2b_simd::Params::new()
                .hash_length(32)
                .key(b"TransactionID")
                .hash(&body);
            return hash.as_bytes().try_into().expect("32 bytes");
        }
        count(&mut body, 0);
        let keyed = |name: &[u8], data: &[u8]| {
            let mut key = [0u8; 32];
            key[..name.len()].copy_from_slice(name);
            *::blake3::keyed_hash(&key, data).as_bytes()
        };
        let digests = [
            keyed(b"PayloadDigest", &self.payload),
            keyed(b"TransactionRest", &body),
        ];
        keyed(b"TransactionV1Id", &digests.concat())
    }

    /// Whether these are transaction `txid`'s: that they hash to it with
    /// the sequences wallets write, which are 0, 1 or the highest on every
    /// input, or each input's place.
    fn is_of(&self, txid: Txid) -> bool {
        let id = txid.display_bytes();
        self.id(|_| 0) == id
            || self.id(|at| at as u64) == id
            || self.id(|_| 1) == id
            || self.id(|_| u64::MAX) == id
    }
}

/// `GET /transactions/{txid}`, as what its id commits to.
#[derive(Debug, Deserialize)]
struct ApiIdTx {
    version: Option<u16>,
    subnetwork_id: String,
    payload: Option<String>,
    #[serde(default)]
    inputs: Option<Vec<ApiIdInput>>,
    #[serde(default)]
    outputs: Option<Vec<ApiIdOutput>>,
}

#[derive(Debug, Deserialize)]
struct ApiIdInput {
    index: usize,
    previous_outpoint_hash: Txid,
    previous_outpoint_index: String,
}

#[derive(Debug, Deserialize)]
struct ApiIdOutput {
    index: usize,
    amount: u64,
    script_public_key: String,
    covenant_authorizing_input: Option<u16>,
    covenant_id: Option<String>,
}

impl ApiIdTx {
    fn body(self) -> Result<KaspaIdBody, ApiError> {
        let mut inputs = self.inputs.unwrap_or_default();
        let mut outputs = self.outputs.unwrap_or_default();
        inputs.sort_by_key(|input| input.index);
        outputs.sort_by_key(|output| output.index);
        let hash = |text: &str| <[u8; 32] as hex::FromHex>::from_hex(text);
        Ok(KaspaIdBody {
            version: self.version.unwrap_or(0),
            inputs: inputs
                .into_iter()
                .map(|input| {
                    let index = input.previous_outpoint_index.parse();
                    Ok((
                        input.previous_outpoint_hash,
                        index.ok().or_decode("Kaspa input index")?,
                    ))
                })
                .collect::<Result<_, ApiError>>()?,
            outputs: outputs
                .into_iter()
                .map(|output| {
                    let covenant = match (output.covenant_authorizing_input, output.covenant_id) {
                        (Some(input), Some(id)) => Some((input, hash(&id)?)),
                        _ => None,
                    };
                    Ok(KaspaIdOutput {
                        amount: output.amount,
                        script_version: 0,
                        script: hex::decode(&output.script_public_key)?,
                        covenant,
                    })
                })
                .collect::<Result<_, ApiError>>()?,
            subnetwork: hex::FromHex::from_hex(&self.subnetwork_id)?,
            payload: hex::decode(self.payload.unwrap_or_default())?,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KasBalance {
    pub balance_sompi: u64,
}

#[derive(Debug, Clone)]
pub struct KasUtxo {
    pub txid: String,
    pub vout: u32,
    pub value_sompi: u64,
    pub script_version: u32,
    pub script_pubkey_hex: String,
    pub is_coinbase: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KasHistoryEntry {
    pub txid: String,
    pub block_daa_score: u64,
    pub timestamp: u64,
    pub amount_sompi: i64,
    pub is_incoming: bool,
}

impl KasHistoryEntry {
    pub(crate) fn history_entry(self) -> Option<crate::api::history_page::HistoryEntry> {
        Some(crate::api::history_page::HistoryEntry {
            txid: self.txid,
            contract: None,
            amount: crate::api::history_page::HistoryAmount::signed_units(self.amount_sompi),
            incoming: self.is_incoming,
            outcome: crate::api::history_page::HistoryOutcome::Confirmed,
            block_height: None,
            // Milliseconds.
            timestamp: Some(self.timestamp as f64 / 1e3),
            counterparty: String::new(),
        })
    }
}

/// A signed native-subnetwork Kaspa transaction (no gas, no payload).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct KaspaTransaction {
    pub version: u16,
    pub inputs: Vec<KaspaTransactionInput>,
    pub outputs: Vec<KaspaTransactionOutput>,
    pub lock_time: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct KaspaTransactionInput {
    pub txid: String,
    pub index: u32,
    pub signature_script: Vec<u8>,
    pub sequence: u64,
    pub sig_op_count: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct KaspaTransactionOutput {
    pub amount: u64,
    pub script_version: u16,
    pub script_public_key: Vec<u8>,
}

impl KaspaTransaction {
    /// The body kaspa-rest's `POST /transactions` takes.
    pub(crate) fn request_body(&self) -> serde_json::Value {
        serde_json::json!({"transaction": {
            "version": self.version,
            "inputs": self.inputs.iter().map(|input| serde_json::json!({
                "previousOutpoint": {"transactionId": input.txid, "index": input.index},
                "signatureScript": hex::encode(&input.signature_script),
                "sequence": input.sequence.to_string(),
                "sigOpCount": input.sig_op_count,
            })).collect::<Vec<_>>(),
            "outputs": self.outputs.iter().map(|output| serde_json::json!({
                "amount": output.amount.to_string(),
                "scriptPublicKey": {
                    "version": output.script_version,
                    "scriptPublicKey": hex::encode(&output.script_public_key),
                },
            })).collect::<Vec<_>>(),
            "lockTime": self.lock_time.to_string(),
            "subnetworkId": "0000000000000000000000000000000000000000",
            "gas": "0",
            "payload": "",
        }})
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiBroadcastResponse {
    #[serde(default)]
    transaction_id: String,
    #[serde(default)]
    error: Option<String>,
}

pub struct KaspaClient {
    pub(crate) endpoints: std::sync::Arc<Vec<String>>,
    pub(crate) client: std::sync::Arc<HttpClient>,
}

impl KaspaClient {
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
    /// ([`named_as`](crate::api::network::named_as)): `GET /info/blockdag`'s
    /// `networkName`, `kaspa-` and the node's network id.
    pub(crate) async fn verify_network(&self, chain: Chain) -> Result<bool, ApiError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct BlockDag {
            network_name: Option<String>,
            #[serde(rename = "blockCount")]
            _block_count: serde::de::IgnoredAny,
        }
        let expected = if chain.is_testnet() {
            "kaspa-testnet-10"
        } else {
            "kaspa-mainnet"
        };
        if self.endpoints.is_empty() {
            return Err(ApiError::NoEndpoint);
        }
        let mut all = true;
        for url in self.endpoints.iter() {
            let named = self
                .client
                .get_path(std::slice::from_ref(url), "/info/blockdag")
                .await
                .map(|dag: BlockDag| dag.network_name);
            all &= crate::api::network::named_as(chain, url, named, expected)?;
        }
        Ok(all)
    }

    pub async fn fetch_balance(&self, address: &str) -> Result<KasBalance, ApiError> {
        let info: ApiBalance = self.get(&format!("/addresses/{address}/balance")).await?;
        Ok(KasBalance {
            balance_sompi: info.balance,
        })
    }

    /// Has this address ever been in a transaction? The indexer counts the
    /// transactions it has for the address.
    pub async fn has_activity(&self, address: &str) -> Result<bool, ApiError> {
        #[derive(Deserialize)]
        struct Count {
            total: u64,
        }
        let count: Count = self
            .get(&format!("/addresses/{address}/transactions-count"))
            .await?;
        Ok(count.total > 0)
    }

    pub async fn fetch_utxos(&self, address: &str) -> Result<Vec<KasUtxo>, ApiError> {
        let utxos: Vec<ApiUtxo> = self.get(&format!("/addresses/{address}/utxos")).await?;
        utxos
            .into_iter()
            .filter(|u| u.address == address)
            .map(|u| {
                let amount = u
                    .utxo_entry
                    .amount
                    .parse::<u64>()
                    .ok()
                    .or_decode("Kaspa UTXO amount")?;
                Ok(KasUtxo {
                    txid: u.outpoint.transaction_id,
                    vout: u.outpoint.index,
                    value_sompi: amount,
                    script_version: u.utxo_entry.script_public_key.version,
                    script_pubkey_hex: u.utxo_entry.script_public_key.script_public_key,
                    is_coinbase: u.utxo_entry.is_coinbase.unwrap_or(false),
                })
            })
            .collect()
    }

    pub async fn fetch_history_page(
        &self,
        address: &str,
        cursor: Option<&str>,
    ) -> Result<crate::api::HistoryPage<KasHistoryEntry>, ApiError> {
        let before = cursor
            .map(|value| value.parse::<u64>().map_err(ApiError::invalid))
            .transpose()?;
        let continuation = before
            .map(|value| format!("&before={value}"))
            .unwrap_or_default();
        let (txs, headers): (Vec<ApiTxEntry>, _) = race(&self.endpoints, |base| {
            let continuation = &continuation;
            async move {
                self.client.get_json_with_response_headers(&format!("{}/addresses/{address}/full-transactions-page?limit=50&resolve_previous_outpoints=light{continuation}", base.trim_end_matches('/')), RetryProfile::ChainRead).await
            }
        }).await?;
        let next_cursor = headers
            .get("x-next-page-before")
            .map(|value| value.to_str().map(str::to_string).map_err(ApiError::decode))
            .transpose()?;
        if next_cursor.as_deref() == cursor {
            return Err(ApiError::Decode("Kaspa repeated a history cursor".into()));
        }
        // The backend expands equal-time cohorts, so page length alone cannot
        // infer continuation. A full page without its contract header is refused.
        if txs.len() >= 50 && next_cursor.is_none() {
            return Err(ApiError::Decode(
                "Kaspa history: full page omitted continuation header".into(),
            ));
        }
        // Every listed transaction is in a block, so each has a time.
        let entries: Result<Vec<Option<KasHistoryEntry>>, ApiError> = txs
            .into_iter()
            .map(|tx| {
                let owned_in = tx
                    .inputs
                    .iter()
                    .filter(|i| {
                        i.previous_outpoint_address
                            .as_deref()
                            .map(|a| a == address)
                            .unwrap_or(false)
                    })
                    .map(|i| i.previous_outpoint_amount.unwrap_or(0));
                let owned_out = tx
                    .outputs
                    .iter()
                    .filter(|o| {
                        o.script_public_key_address
                            .as_deref()
                            .map(|a| a == address)
                            .unwrap_or(false)
                    })
                    .map(|o| o.amount);
                let net =
                    crate::api::history_page::net_change(owned_out, owned_in, "Kaspa history")?;
                let timestamp = crate::api::time::confirmed_history_time(
                    Some(tx.block_time),
                    &tx.transaction_id,
                )?;
                Ok((net != 0).then_some(KasHistoryEntry {
                    txid: tx.transaction_id,
                    block_daa_score: tx.accepting_block_blue_score.unwrap_or(0),
                    timestamp,
                    amount_sompi: net,
                    is_incoming: net > 0,
                }))
            })
            .collect();
        Ok(crate::api::HistoryPage {
            items: entries?.into_iter().flatten().collect(),
            next_cursor,
            truncated_before: None,
        })
    }

    pub async fn fetch_tx_status(
        &self,
        txid: &str,
    ) -> Result<crate::api::utxo::UtxoTxStatus, ApiError> {
        race(&self.endpoints, |base| self.tx_status_at(base, txid)).await
    }

    /// [`Self::fetch_tx_status`], confirmed only once two servers say so, or
    /// the only one there is.
    pub(crate) async fn fetch_agreed_tx_status(
        &self,
        txid: &str,
    ) -> Result<crate::api::utxo::UtxoTxStatus, ApiError> {
        race_agreed(
            &self.endpoints,
            |status: &crate::api::utxo::UtxoTxStatus| status.confirmed,
            |base| self.tx_status_at(base, txid),
        )
        .await
    }

    /// Whether a server lists `txid`, and then whether it is accepted
    /// ([`crate::api::utxo::UtxoClient::fetch_listing`]). kaspa-rest lists
    /// the transactions of blocks alone, never the mempool's: one it does
    /// not list may still wait in a node's.
    pub(crate) async fn fetch_listing(&self, txid: &str) -> Result<Option<bool>, ApiError> {
        crate::api::utxo::listing_by(&self.endpoints, |base| self.tx_status_at(base, txid)).await
    }

    /// Every output of `txid`, its amount and script, read from fields that
    /// hash to that id. `None` where what every server that knows it serves
    /// does not: kaspa-rest leaves out a transaction's lock time and its
    /// inputs' sequences, and few set others than [`KaspaIdBody::is_of`]
    /// tries.
    pub(crate) async fn fetch_proven_outputs(
        &self,
        txid: Txid,
    ) -> Result<Option<Vec<(u64, Vec<u8>)>>, ApiError> {
        let asked = self.endpoints.iter().map(|base| async move {
            let url = format!("{base}/transactions/{txid}");
            let tx: ApiIdTx = self.client.get_json(&url, RetryProfile::ChainRead).await?;
            let body = tx.body()?;
            Ok::<_, ApiError>(body.is_of(txid).then(|| {
                let outputs = body.outputs.into_iter();
                outputs
                    .map(|output| (output.amount, output.script))
                    .collect()
            }))
        });
        let mut unproven = false;
        let mut failed = ApiError::NoEndpoint;
        for answer in futures::future::join_all(asked).await {
            match answer {
                Ok(Some(outputs)) => return Ok(Some(outputs)),
                Ok(None) => unproven = true,
                Err(error) => failed = error,
            }
        }
        if unproven { Ok(None) } else { Err(failed) }
    }

    async fn tx_status_at(
        &self,
        base: String,
        txid: &str,
    ) -> Result<crate::api::utxo::UtxoTxStatus, ApiError> {
        let url = format!("{base}/transactions/{txid}");
        let tx: ApiTxEntry = self.client.get_json(&url, RetryProfile::ChainRead).await?;
        Ok(crate::api::utxo::UtxoTxStatus {
            txid: tx.transaction_id,
            confirmed: tx.accepting_block_blue_score.is_some(),
            block_height: tx.accepting_block_blue_score,
            block_time: (tx.block_time > 0).then_some(tx.block_time / 1000),
            confirmations: None,
        })
    }

    /// Submit a signed transaction to `/transactions`; returns its id.
    pub(crate) async fn broadcast(
        &self,
        transaction: &KaspaTransaction,
    ) -> Result<String, ApiError> {
        let body = transaction.request_body();
        race(&self.endpoints, |base| self.submit(base, PLAIN, &body)).await
    }

    /// Submit a signed transaction in the place of one that spends its
    /// coins; returns its id. A node takes it so (`replaceByFee`, rusty-kaspa's
    /// `RbfPolicy::Mandatory`) only while its mempool holds the other, and
    /// refuses it plainly submitted then; one that holds no other answers
    /// that it found none, and is sent it as any transaction.
    pub(crate) async fn broadcast_replacement(
        &self,
        transaction: &KaspaTransaction,
    ) -> Result<String, ApiError> {
        let body = transaction.request_body();
        let body = &body;
        race(&self.endpoints, |base| async move {
            match self.submit(base.clone(), AS_REPLACEMENT, body).await {
                Err(ApiError::Status { body: reason, .. })
                    if reason.contains(NOTHING_TO_REPLACE) =>
                {
                    self.submit(base, PLAIN, body).await
                }
                submitted => submitted,
            }
        })
        .await
    }

    async fn submit(
        &self,
        base: String,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<String, ApiError> {
        let url = format!("{}{path}", base.trim_end_matches('/'));
        let resp: ApiBroadcastResponse = self
            .client
            .post_json(&url, body, RetryProfile::ChainWrite)
            .await?;
        if let Some(err) = resp.error {
            return Err(ApiError::Rejected(format!(
                "kaspa broadcast rejected: {err}"
            )));
        }
        Ok(resp.transaction_id.to_ascii_lowercase())
    }
}

/// Where kaspa-rest takes a transaction, and where one that replaces another.
const PLAIN: &str = "/transactions";
const AS_REPLACEMENT: &str = "/transactions?replaceByFee=true";

/// How rusty-kaspa says that its mempool holds nothing a replacement would
/// replace (`RuleError::RejectRbfNoDoubleSpend`), which kaspa-rest passes on
/// as the `error` of an HTTP 400.
const NOTHING_TO_REPLACE: &str = "found no double spending transaction";

#[cfg(test)]
mod history_tests {
    use super::*;

    /// The snake_case shape api.kaspa.org's `full-transactions-page` returns
    /// with `resolve_previous_outpoints=light`.
    #[test]
    fn transactions_decode_from_the_apis_own_field_names() {
        let tx: ApiTxEntry = serde_json::from_value(serde_json::json!({
            "transaction_id": "2de3", "block_time": 1_772_543_921_441u64,
            "accepting_block_blue_score": 369_401_244u64,
            "inputs": [{"previous_outpoint_address": "kaspa:me", "previous_outpoint_amount": 50_960_108_648u64}],
            "outputs": [
                {"amount": 39_800_000_000u64, "script_public_key_address": "kaspa:them"},
                {"amount": 11_160_106_612u64, "script_public_key_address": "kaspa:me"}
            ]
        }))
        .unwrap();
        assert_eq!(tx.transaction_id, "2de3");
        assert_eq!(tx.accepting_block_blue_score, Some(369_401_244));
        assert_eq!(
            tx.inputs[0].previous_outpoint_address.as_deref(),
            Some("kaspa:me")
        );
        assert_eq!(
            tx.outputs[1].script_public_key_address.as_deref(),
            Some("kaspa:me")
        );
    }

    /// A page whose amounts overflow what they net to is refused, not a
    /// panic that ended the refresh loop.
    #[tokio::test]
    async fn amounts_that_overflow_are_refused() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                    "transaction_id": "2de3", "block_time": 1_772_543_921_441u64,
                    "inputs": [],
                    "outputs": [
                        {"amount": u64::MAX, "script_public_key_address": "kaspa:me"},
                        {"amount": u64::MAX, "script_public_key_address": "kaspa:me"}
                    ]
                }])),
            )
            .mount(&server)
            .await;
        let client = KaspaClient::new(std::sync::Arc::new(vec![server.uri()]));
        assert!(client.fetch_history_page("kaspa:me", None).await.is_err());
    }
}

#[cfg(test)]
mod submission_tests {
    use super::*;
    use wiremock::matchers::{method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// kaspa-rest reads an output's value as `amount` (`SubmitTxOutput`). A
    /// replacement goes out as one, and as any transaction only where the
    /// node says it holds nothing to replace: any other refusal stands.
    #[tokio::test]
    async fn a_replacement_is_submitted_as_one() {
        let transaction = KaspaTransaction {
            version: 0,
            inputs: Vec::new(),
            outputs: vec![KaspaTransactionOutput {
                amount: 7,
                script_version: 0,
                script_public_key: vec![0x20; 34],
            }],
            lock_time: 0,
        };
        let output = &transaction.request_body()["transaction"]["outputs"][0];
        assert_eq!(output["amount"], "7");
        for (refusal, taken) in [
            (
                "replace by fee found no double spending transaction in the mempool",
                true,
            ),
            ("insufficient fee rate", false),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/transactions"))
                .and(query_param("replaceByFee", "true"))
                .respond_with(
                    ResponseTemplate::new(400).set_body_json(serde_json::json!({"error": refusal})),
                )
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/transactions"))
                .and(query_param_is_missing("replaceByFee"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"transactionId": "ab"})),
                )
                .expect(u64::from(taken))
                .mount(&server)
                .await;
            let client = KaspaClient::new(std::sync::Arc::new(vec![server.uri()]));
            let sent = client.broadcast_replacement(&transaction).await;
            assert_eq!(sent.is_ok(), taken, "{sent:?}");
        }
    }
}

#[cfg(test)]
mod proven_output_tests {
    use super::*;
    use serde_json::Value;
    use std::sync::Arc;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

    async fn read(id: &str, served: &Value) -> Result<Option<Vec<(u64, Vec<u8>)>>, ApiError> {
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200).set_body_json(served))
            .mount(&server)
            .await;
        KaspaClient::new(Arc::new(vec![server.uri()]))
            .fetch_proven_outputs(id.parse().unwrap())
            .await
    }

    /// Transactions of Kaspa's own network, of both versions, hash to their
    /// ids from what kaspa-rest serves of them: with every sequence 1, with
    /// a covenant and with a payload. Any other amount, script or covenant
    /// does not, nor does one whose lock time or sequences are unusual.
    #[tokio::test]
    async fn outputs_are_proven_by_the_id_their_transaction_hashes_to() {
        let transactions: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/kaspa-transactions.json"))
                .unwrap();
        for name in ["sequenceOne", "covenant", "payload"] {
            let served = &transactions[name];
            let id = served["transaction_id"].as_str().unwrap();
            let expected: Vec<(u64, Vec<u8>)> = served["outputs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|output| {
                    (
                        output["amount"].as_u64().unwrap(),
                        hex::decode(output["script_public_key"].as_str().unwrap()).unwrap(),
                    )
                })
                .collect();
            assert_eq!(read(id, served).await.unwrap(), Some(expected), "{name}");
            for (field, value) in [
                ("amount", serde_json::json!(1)),
                ("script_public_key", serde_json::json!("51")),
            ] {
                let mut altered = served.clone();
                altered["outputs"][0][field] = value;
                assert_eq!(read(id, &altered).await.unwrap(), None, "{name} {field}");
            }
        }
        let mut uncovenanted = transactions["covenant"].clone();
        uncovenanted["outputs"][0]["covenant_id"] = Value::Null;
        let id = uncovenanted["transaction_id"].as_str().unwrap().to_string();
        assert_eq!(read(&id, &uncovenanted).await.unwrap(), None);
        let unproven = &transactions["unproven"];
        let id = unproven["transaction_id"].as_str().unwrap();
        assert_eq!(read(id, unproven).await.unwrap(), None);
    }
}
