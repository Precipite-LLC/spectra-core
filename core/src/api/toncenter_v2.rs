//! The TON Center v2 adapter: balances, get-methods (a wallet's seqno, a
//! jetton master's wallets and what a jetton wallet holds), transaction
//! history and BOC submission. The jetton indexer is `toncenter_v3`.

use crate::api::error::{ApiError, OrDecode};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::http::{HttpClient, RetryProfile, race};

// ── Public result types

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TonBalance {
    /// Nanotons (1 TON = 1_000_000_000 nanotons).
    pub nanotons: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TonHistoryEntry {
    pub txid: String,
    pub timestamp: u64,
    pub from: String,
    pub to: String,
    pub amount_nanotons: u64,
    pub fee_nanotons: u64,
    pub is_incoming: bool,
    pub comment: Option<String>,
}

impl TonHistoryEntry {
    pub(crate) fn history_entry(self) -> Option<crate::api::history_page::HistoryEntry> {
        Some(crate::api::history_page::HistoryEntry {
            txid: self.txid,
            contract: None,
            amount: crate::api::history_page::HistoryAmount::Units(self.amount_nanotons.into()),
            incoming: self.is_incoming,
            outcome: crate::api::history_page::HistoryOutcome::Confirmed,
            block_height: None,
            timestamp: Some(self.timestamp as f64),
            counterparty: if self.is_incoming { self.from } else { self.to },
        })
    }
}

// ── Client

/// An account as `getAddressInformation` shows it.
#[derive(Debug, Clone)]
pub struct TonAccountState {
    pub state: String,
    pub nanotons: u64,
    pub code: Vec<u8>,
    pub data: Vec<u8>,
}

/// What TEP-74's `get_wallet_data` says of a jetton wallet. Addresses are
/// raw, `wc:hex`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JettonWalletData {
    /// In the jetton's base units.
    pub balance: u128,
    pub owner: String,
    /// The jetton master the wallet belongs to.
    pub jetton: String,
}

pub struct ToncenterV2Client {
    pub(crate) endpoints: std::sync::Arc<Vec<String>>,
    pub(crate) client: std::sync::Arc<HttpClient>,
}

impl ToncenterV2Client {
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
        let path = path.to_string();
        race(&self.endpoints, |base| {
            let client = self.client.clone();
            let url = format!("{}{}", base.trim_end_matches('/'), path);
            async move { client.get_json(&url, RetryProfile::ChainRead).await }
        })
        .await
    }
}

impl ToncenterV2Client {
    pub async fn verify_network(&self, chain: crate::registry::Chain) -> Result<(), ApiError> {
        let (root, file) = chain
            .ton_zero_state()
            .or_decode("Unsupported TON network")?;
        let response: Value = self.get("/getMasterchainInfo").await?;
        let init = &response["result"]["init"];
        if response["ok"].as_bool() != Some(true)
            || init["workchain"].as_i64() != Some(-1)
            || init["seqno"].as_u64() != Some(0)
            || init["root_hash"].as_str() != Some(root)
            || init["file_hash"].as_str() != Some(file)
        {
            return Err(ApiError::wrong_network(
                "TON endpoint has the wrong masterchain zero state",
            ));
        }
        Ok(())
    }

    pub async fn fetch_balance(&self, address: &str) -> Result<TonBalance, ApiError> {
        #[derive(Deserialize)]
        struct Resp {
            result: String,
        }
        let resp: Resp = self
            .get(&format!("/getAddressBalance?address={address}"))
            .await?;
        let nanotons: u64 = resp.result.parse().ok().or_decode("TON balance")?;
        Ok(TonBalance { nanotons })
    }

    /// A wallet account's state (`active`, `uninitialized`, `frozen`) and,
    /// once deployed, the wallet contract the node recognizes, from one
    /// verified node.
    pub async fn fetch_wallet_state(
        &self,
        address: &str,
    ) -> Result<(String, Option<String>), ApiError> {
        #[derive(Deserialize)]
        struct Info {
            account_state: String,
            #[serde(default)]
            wallet_type: Option<String>,
        }
        #[derive(Deserialize)]
        struct Resp {
            ok: bool,
            result: Info,
        }
        race(&self.endpoints, |endpoint| async move {
            let node = Self::new(std::sync::Arc::new(vec![endpoint]));
            let response: Resp = node
                .get(&format!("/getWalletInformation?address={address}"))
                .await?;
            if !response.ok {
                return Err(ApiError::rejected("TON wallet information refused"));
            }
            Ok((response.result.account_state, response.result.wallet_type))
        })
        .await
    }

    /// An account's state (`active`, `uninitialized`, `frozen`), balance in
    /// nanotons, and its code and data as BOCs (empty unless active), from
    /// one verified node.
    pub async fn fetch_account_state(&self, address: &str) -> Result<TonAccountState, ApiError> {
        Ok(self.read_account(address).await?.0)
    }

    /// [`Self::fetch_account_state`] with the time of the block that state
    /// is of, in unix seconds: `sync_utime`, the `gen_utime` of the
    /// account's own shard block, which a masterchain block commits.
    pub(crate) async fn fetch_dated_account_state(
        &self,
        address: &str,
    ) -> Result<(TonAccountState, u64), ApiError> {
        let (state, time) = self.read_account(address).await?;
        Ok((state, time.or_decode("TON: missing account state time")?))
    }

    async fn read_account(
        &self,
        address: &str,
    ) -> Result<(TonAccountState, Option<u64>), ApiError> {
        race(&self.endpoints, |endpoint| async move {
            let node = Self::new(std::sync::Arc::new(vec![endpoint]));
            let response: Value = node
                .get(&format!("/getAddressInformation?address={address}"))
                .await?;
            let result = &response["result"];
            if response["ok"].as_bool() != Some(true) {
                return Err(ApiError::rejected("TON account information refused"));
            }
            let boc = |field: &str| {
                base64::engine::general_purpose::STANDARD
                    .decode(result[field].as_str().unwrap_or_default())
                    .map_err(|_| ApiError::Decode("TON: invalid account BOC".into()))
            };
            let state = TonAccountState {
                state: result["state"]
                    .as_str()
                    .or_decode("TON: missing account state")?
                    .to_string(),
                nanotons: result["balance"]
                    .as_str()
                    .map(str::to_string)
                    .or_else(|| result["balance"].as_u64().map(|n| n.to_string()))
                    .or_decode("TON: missing account balance")?
                    .parse()
                    .map_err(ApiError::decode)?,
                code: boc("code")?,
                data: boc("data")?,
            };
            Ok((state, result["sync_utime"].as_u64()))
        })
        .await
    }

    pub async fn fetch_seqno(&self, address: &str) -> Result<u32, ApiError> {
        use serde_json::{Value, json};
        // A failed read is not an undeployed wallet. Only a positive state
        // response may select seqno zero and the deployment path.
        let info: Value = self
            .get(&format!("/getAddressInformation?address={address}"))
            .await?;
        if info["ok"].as_bool() != Some(true) {
            return Err(ApiError::Decode("TON: cannot read account state".into()));
        }
        match info["result"]["state"].as_str() {
            Some("uninitialized") => return Ok(0),
            Some("active") => {}
            _ => {
                return Err(ApiError::Decode(
                    "TON: account is frozen or state is unreadable".into(),
                ));
            }
        }
        self.run_get_method(address, "seqno", json!([]), |stack| match stack {
            [seqno] => u32::try_from(stack_number(seqno)?)
                .map_err(|_| ApiError::decode("TON: invalid seqno range")),
            _ => Err(ApiError::decode("TON: invalid seqno stack")),
        })
        .await
    }

    /// The jetton wallet the master at `master` keeps for `owner`, as the
    /// master's own TEP-74 `get_wallet_address` computes it: a raw address.
    /// Both addresses are raw; the caller has checked their network.
    pub async fn fetch_jetton_wallet_address(
        &self,
        master: &str,
        owner: &str,
    ) -> Result<String, ApiError> {
        let argument = address_argument(owner)?;
        self.run_get_method(
            master,
            "get_wallet_address",
            json!([argument]),
            wallet_address_answer,
        )
        .await
    }

    /// TEP-74 `get_wallet_data` of the jetton wallet at the raw address
    /// `wallet`.
    pub async fn fetch_jetton_wallet_data(
        &self,
        wallet: &str,
    ) -> Result<JettonWalletData, ApiError> {
        self.run_get_method(wallet, "get_wallet_data", json!([]), wallet_data_answer)
            .await
    }

    /// What `read` makes of the stack `method` leaves on the contract at
    /// `address`, from the first endpoint whose run exits with code 0, as
    /// @ton/ton's `runMethod` requires, and whose stack `read` accepts.
    async fn run_get_method<T>(
        &self,
        address: &str,
        method: &str,
        stack: Value,
        read: impl Fn(&[Value]) -> Result<T, ApiError>,
    ) -> Result<T, ApiError> {
        let body = json!({"address": address, "method": method, "stack": stack});
        let (body, read) = (&body, &read);
        race(&self.endpoints, |base| {
            let client = self.client.clone();
            let url = format!("{}/runGetMethod", base.trim_end_matches('/'));
            async move {
                let response: Value = client
                    .post_json(&url, body, RetryProfile::ChainRead)
                    .await?;
                let result = &response["result"];
                let exit_code = result["exit_code"]
                    .as_i64()
                    .filter(|_| response["ok"].as_bool() == Some(true))
                    .ok_or_else(|| ApiError::decode(format!("TON: {method} did not run")))?;
                if exit_code != 0 {
                    return Err(ApiError::decode(format!(
                        "TON: {method} failed with exit code {exit_code}"
                    )));
                }
                read(
                    result["stack"].as_array().ok_or_else(|| {
                        ApiError::decode(format!("TON: {method} returned no stack"))
                    })?,
                )
            }
        })
        .await
    }

    pub async fn fetch_history_page(
        &self,
        address: &str,
        cursor: Option<&str>,
    ) -> Result<crate::api::HistoryPage<TonHistoryEntry>, ApiError> {
        #[derive(Deserialize)]
        struct Resp {
            result: Vec<TonTx>,
        }
        let continuation = cursor
            .map(|value| {
                value
                    .parse::<u64>()
                    .map(|lt| format!("&lt={lt}"))
                    .map_err(ApiError::invalid)
            })
            .transpose()?
            .unwrap_or_default();
        let resp: Resp = self
            .get(&format!(
                "/getTransactions?address={address}&limit=50&archival=true{continuation}"
            ))
            .await?;
        let next_cursor = if resp.result.len() == 50 {
            Some(
                resp.result
                    .last()
                    .and_then(|row| row.transaction_id.lt.parse::<u64>().ok())
                    .and_then(|lt| lt.checked_sub(1))
                    .or_decode("TON: full history page has no valid logical time")?
                    .to_string(),
            )
        } else {
            None
        };
        Ok(crate::api::HistoryPage {
            items: ton_history_from_transactions(resp.result)?,
            next_cursor,
            truncated_before: None,
        })
    }
}

/// An address as a get-method argument: a slice holding its `addr_std`,
/// written as @ton/ton's HttpApi writes one, `["tvm.Slice", <BoC>]`.
fn address_argument(address: &str) -> Result<Value, ApiError> {
    let address = crate::derivation::ton::parse_ton_address(address).map_err(ApiError::invalid)?;
    let mut cell = crate::derivation::ton_cell::Cell::default();
    cell.address(address.workchain, &address.account_id)
        .map_err(ApiError::invalid)?;
    let boc = cell.to_boc().map_err(ApiError::invalid)?;
    Ok(json!(["tvm.Slice", STANDARD.encode(boc)]))
}

/// `get_wallet_address`'s answer: one slice, the wallet's address.
fn wallet_address_answer(stack: &[Value]) -> Result<String, ApiError> {
    match stack {
        [wallet] => stack_address(wallet),
        _ => Err(ApiError::decode(
            "TON: get_wallet_address must return one address",
        )),
    }
}

/// `get_wallet_data`'s answer, in TEP-74's order: the balance, the owner,
/// the master and the wallet's code, which is not read.
fn wallet_data_answer(stack: &[Value]) -> Result<JettonWalletData, ApiError> {
    let [balance, owner, jetton, code] = stack else {
        return Err(ApiError::decode(
            "TON: get_wallet_data must return four values",
        ));
    };
    if code[0].as_str() != Some("cell") || !code[1]["bytes"].is_string() {
        return Err(ApiError::decode(
            "TON: get_wallet_data returned no wallet code",
        ));
    }
    Ok(JettonWalletData {
        balance: stack_number(balance)?,
        owner: stack_address(owner)?,
        jetton: stack_address(jetton)?,
    })
}

/// A `num` stack entry that is not negative. TON Center writes one in hex,
/// `["num", "0x2a"]`, and a negative one as `-0x…`.
fn stack_number(entry: &Value) -> Result<u128, ApiError> {
    let digits = match entry.as_array().map(Vec::as_slice) {
        Some([kind, Value::String(value)]) if kind == "num" => value.strip_prefix("0x"),
        _ => None,
    }
    .filter(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_hexdigit()))
    .or_decode("TON: get-method value is not a non-negative number")?;
    u128::from_str_radix(digits, 16)
        .map_err(|_| ApiError::decode("TON: get-method number exceeds 128 bits"))
}

/// A slice stack entry holding one `addr_std` and nothing else, on the basic
/// or master workchain: the raw address `wc:hex`. TON Center writes a slice
/// it returns as a cell, `["cell", {"bytes": <BoC>}]`.
fn stack_address(entry: &Value) -> Result<String, ApiError> {
    let boc = match entry.as_array().map(Vec::as_slice) {
        Some([kind, cell]) if kind == "cell" || kind == "slice" => cell["bytes"].as_str(),
        _ => None,
    }
    .or_decode("TON: get-method value is not a slice")?;
    let bytes = STANDARD
        .decode(boc)
        .map_err(|_| ApiError::decode("TON: get-method slice is not base64"))?;
    let cell = crate::derivation::ton::cell_from_boc(&bytes).map_err(ApiError::decode)?;
    let mut reader = cell.reader();
    let (workchain, account) = reader.address().map_err(ApiError::decode)?;
    reader.end().map_err(ApiError::decode)?;
    if !matches!(workchain, 0 | -1) {
        return Err(ApiError::decode(
            "TON: get-method address on another workchain",
        ));
    }
    Ok(format!("{workchain}:{}", hex::encode(account)))
}

#[derive(Deserialize)]
struct TonTx {
    transaction_id: TonTxId,
    utime: u64,
    in_msg: Option<TonMsg>,
    out_msgs: Vec<TonMsg>,
    fee: String,
}
#[derive(Deserialize)]
struct TonTxId {
    hash: String,
    #[serde(default)]
    lt: String,
}
#[derive(Deserialize)]
struct TonMsg {
    source: String,
    destination: String,
    value: String,
    #[serde(default)]
    message: String,
}

/// The value-carrying messages of each transaction, one entry per message.
///
/// A message with no source is external: the signed request that starts a
/// wallet's own send, carrying no value. One with no destination is an
/// external log. Neither moves TON between accounts, so neither is an entry —
/// the external request was read as a receipt of 0 TON beside every send.
fn ton_history_from_transactions(txs: Vec<TonTx>) -> Result<Vec<TonHistoryEntry>, ApiError> {
    let mut entries = Vec::new();
    for tx in txs {
        let txid = tx.transaction_id.hash;
        let timestamp = tx.utime;
        let fee: u64 = tx.fee.parse().ok().or_decode("TON transaction fee")?;
        let internal = |msg: &TonMsg| !msg.source.is_empty() && !msg.destination.is_empty();

        if let Some(msg) = tx.in_msg.as_ref().filter(|msg| internal(msg)) {
            entries.push(TonHistoryEntry {
                txid: txid.clone(),
                timestamp,
                from: msg.source.clone(),
                to: msg.destination.clone(),
                amount_nanotons: msg.value.parse().ok().or_decode("TON message value")?,
                fee_nanotons: fee,
                is_incoming: true,
                comment: Some(msg.message.clone()).filter(|m| !m.is_empty()),
            });
        }
        for msg in tx.out_msgs.iter().filter(|msg| internal(msg)) {
            entries.push(TonHistoryEntry {
                txid: txid.clone(),
                timestamp,
                from: msg.source.clone(),
                to: msg.destination.clone(),
                amount_nanotons: msg.value.parse().ok().or_decode("TON message value")?,
                fee_nanotons: fee,
                is_incoming: false,
                comment: None,
            });
        }
    }
    Ok(entries)
}

impl ToncenterV2Client {
    /// Send a signed BOC; the hash of the message it carries.
    pub async fn send_boc(&self, boc_b64: &str) -> Result<String, ApiError> {
        let body = json!({"boc": boc_b64});
        race(&self.endpoints, |base| {
            let client = self.client.clone();
            let body = body.clone();
            let url = format!("{}/sendBocReturnHash", base.trim_end_matches('/'));
            async move {
                let resp: Value = client
                    .post_json(&url, &body, RetryProfile::ChainWrite)
                    .await?;
                if resp.get("ok").and_then(Value::as_bool) != Some(true) {
                    return Err(ApiError::Rejected(format!(
                        "TON broadcast rejected: {}",
                        resp.get("error").unwrap_or(&Value::Null)
                    )));
                }
                let hash = resp
                    .get("result")
                    .and_then(|r| r.get("hash"))
                    .and_then(Value::as_str)
                    .or_decode("TON broadcast: missing message hash")?
                    .to_string();
                if base64::engine::general_purpose::STANDARD
                    .decode(&hash)
                    .map_err(|_| ApiError::Decode("TON broadcast: invalid hash".into()))?
                    .len()
                    != 32
                {
                    return Err(ApiError::Decode(
                        "TON broadcast: invalid hash length".into(),
                    ));
                }
                Ok(hash)
            }
        })
        .await
    }
}

#[cfg(test)]
mod history_tests {
    use super::*;

    const ME: &str = "EQCD39VS5jcptHL8vMjEXrzGaRcCVYto7HUn4bpAOg8xqB2N";
    const THEM: &str = "EQBvW8Z5huBkMJYdnfAEM5JqTNkuWX3diqYENkWsIL0XggGG";

    /// A toncenter v2 wallet send: the external request comes in with no
    /// source and no value, and the transfer goes out.
    #[test]
    fn a_send_is_one_outgoing_entry_without_a_zero_receipt() {
        let txs: Vec<TonTx> = serde_json::from_value(serde_json::json!([{
            "transaction_id": {"hash": "send"},
            "utime": 1_790_000_000u64,
            "fee": "2780000",
            "in_msg": {"source": "", "destination": ME, "value": "0", "message": ""},
            "out_msgs": [{"source": ME, "destination": THEM, "value": "1500000000", "message": ""}]
        }, {
            "transaction_id": {"hash": "receive"},
            "utime": 1_790_000_100u64,
            "fee": "0",
            "in_msg": {"source": THEM, "destination": ME, "value": "250000000", "message": "hi"},
            "out_msgs": []
        }]))
        .unwrap();
        let entries = ton_history_from_transactions(txs).unwrap();
        assert_eq!(entries.len(), 2);
        assert!(!entries[0].is_incoming);
        assert_eq!(entries[0].amount_nanotons, 1_500_000_000);
        assert!(entries[1].is_incoming);
        assert_eq!(entries[1].amount_nanotons, 250_000_000);
        assert_eq!(entries[1].comment.as_deref(), Some("hi"));
    }

    /// A fee or value the provider sent malformed is refused, not read as a
    /// transfer of 0 TON.
    #[test]
    fn a_malformed_number_is_refused_rather_than_read_as_zero() {
        for (fee, value) in [("x", "1"), ("1", ""), ("1", "-5")] {
            let txs: Vec<TonTx> = serde_json::from_value(serde_json::json!([{
                "transaction_id": {"hash": "bad"},
                "utime": 1_790_000_000u64,
                "fee": fee,
                "in_msg": {"source": THEM, "destination": ME, "value": value, "message": ""},
                "out_msgs": []
            }]))
            .unwrap();
            assert!(
                matches!(ton_history_from_transactions(txs), Err(ApiError::Decode(_))),
                "{fee} {value}"
            );
        }
    }
}

#[cfg(test)]
mod submission_tests {
    use super::*;

    #[tokio::test]
    async fn ton_reads_real_seqno_and_refuses_failed_reads_and_submissions() {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path},
        };
        let server = MockServer::start().await;
        let client = ToncenterV2Client::new(std::sync::Arc::new(vec![server.uri()]));
        Mock::given(method("GET"))
            .and(path("/getAddressInformation"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"ok":true,"result":{"state":"active"}})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/runGetMethod"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"ok":true,"result":{"exit_code":0,"stack":[["num","0x2a"]]}}),
            ))
            .mount(&server)
            .await;
        assert_eq!(client.fetch_seqno("address").await.unwrap(), 42);
        server.reset().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok":false})))
            .mount(&server)
            .await;
        assert!(client.fetch_seqno("address").await.is_err());
        Mock::given(method("POST"))
            .and(path("/sendBocReturnHash"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"ok":false,"error":"invalid boc"})),
            )
            .mount(&server)
            .await;
        assert!(client.send_boc("payload").await.is_err());
        server.reset().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"ok":true,"result":{"state":"uninitialized"}})),
            )
            .mount(&server)
            .await;
        assert_eq!(client.fetch_seqno("address").await.unwrap(), 0);
    }
}

#[cfg(test)]
mod network_identity_tests {
    use super::*;
    use crate::registry::Chain;
    use std::sync::Arc;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

    #[tokio::test]
    async fn custom_nodes_require_both_official_zero_state_hashes() {
        for chain in [Chain::Ton, Chain::TonTestnet] {
            let (root, file) = chain.ton_zero_state().unwrap();
            let valid = json!({"ok":true,"result":{"init":{"workchain":-1,"seqno":0,"root_hash":root,"file_hash":file}}});
            let other = if chain == Chain::Ton {
                Chain::TonTestnet
            } else {
                Chain::Ton
            };
            let other_root = other.ton_zero_state().unwrap().0;
            let mut wrong_root = valid.clone();
            wrong_root["result"]["init"]["root_hash"] = json!(other_root);
            let mut wrong_file = valid.clone();
            wrong_file["result"]["init"]["file_hash"] = json!("missing");
            let mut failed = valid.clone();
            failed["ok"] = json!(false);
            let mut nonzero = valid.clone();
            nonzero["result"]["init"]["seqno"] = json!(1);
            for (response, accepted) in [
                (valid, true),
                (wrong_root, false),
                (wrong_file, false),
                (failed, false),
                (nonzero, false),
                (json!({}), false),
            ] {
                let server = MockServer::start().await;
                Mock::given(path("/getMasterchainInfo"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(response))
                    .expect(1)
                    .mount(&server)
                    .await;
                let client = ToncenterV2Client::new(Arc::new(vec![server.uri()]));
                assert_eq!(client.verify_network(chain).await.is_ok(), accepted);
            }
        }
    }
}

#[cfg(test)]
mod jetton_get_method_tests {
    use super::*;
    use std::sync::Arc;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

    /// @ton/ton's requests and answers: core/tests/fixtures/ton-get-method.json.
    fn vectors() -> Value {
        serde_json::from_str(include_str!("../../tests/fixtures/ton-get-method.json")).unwrap()
    }

    fn cell(boc: &str) -> crate::derivation::ton_cell::Cell {
        crate::derivation::ton::cell_from_boc(&STANDARD.decode(boc).unwrap()).unwrap()
    }

    /// A node answering every get-method with `result`.
    async fn node(result: Value) -> (MockServer, ToncenterV2Client) {
        let server = MockServer::start().await;
        Mock::given(path("/runGetMethod"))
            .respond_with(ResponseTemplate::new(200).set_body_json(result))
            .mount(&server)
            .await;
        let client = ToncenterV2Client::new(Arc::new(vec![server.uri()]));
        (server, client)
    }

    fn ran(stack: Value) -> Value {
        json!({"ok": true, "result": {"exit_code": 0, "stack": stack}})
    }

    /// The owner goes to `get_wallet_address` as the slice @ton/ton sends,
    /// the master answers in TON Center's form, and the address read is the
    /// one the SDK reads.
    #[tokio::test]
    async fn the_masters_answer_is_read_as_the_sdk_reads_it() {
        let vectors = vectors();
        let master = vectors["master"].as_str().unwrap();
        let answer = &vectors["wallet_address"][0];
        for argument in vectors["arguments"].as_array().unwrap() {
            let (server, client) = node(ran(answer["stack"].clone())).await;
            let owner =
                crate::derivation::ton::parse_ton_address(argument["owner"].as_str().unwrap())
                    .unwrap();
            assert_eq!(
                format!("{}:{}", owner.workchain, hex::encode(owner.account_id)),
                argument["raw"].as_str().unwrap()
            );
            assert_eq!(
                client
                    .fetch_jetton_wallet_address(master, argument["raw"].as_str().unwrap())
                    .await
                    .unwrap(),
                answer["address"].as_str().unwrap()
            );
            let request = &server.received_requests().await.unwrap()[0];
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(body["address"], master);
            assert_eq!(body["method"], "get_wallet_address");
            let [sent] = body["stack"].as_array().unwrap().as_slice() else {
                panic!("one argument: {body}");
            };
            let [expected] = argument["stack"].as_array().unwrap().as_slice() else {
                panic!("one argument in the vector");
            };
            assert_eq!(sent[0], expected[0], "the stack entry's type");
            // The BoC's framing may differ (@ton/ton adds a CRC); the cell
            // it carries may not.
            assert_eq!(
                cell(sent[1].as_str().unwrap()),
                cell(expected[1].as_str().unwrap())
            );
            assert_eq!(
                hex::encode(cell(sent[1].as_str().unwrap()).hash_depth().0),
                argument["cell_hash"].as_str().unwrap()
            );
        }
        for answer in vectors["wallet_address"].as_array().unwrap() {
            assert_eq!(
                wallet_address_answer(answer["stack"].as_array().unwrap()).unwrap(),
                answer["address"].as_str().unwrap()
            );
        }
    }

    /// `get_wallet_data` is read in TEP-74's order, as the SDK reads it,
    /// up to a balance of 2^120 − 1.
    #[test]
    fn wallet_data_is_read_as_the_sdk_reads_it() {
        for data in vectors()["wallet_data"].as_array().unwrap() {
            assert_eq!(
                wallet_data_answer(data["stack"].as_array().unwrap()).unwrap(),
                JettonWalletData {
                    balance: data["balance"].as_str().unwrap().parse().unwrap(),
                    owner: data["owner"].as_str().unwrap().into(),
                    jetton: data["jetton"].as_str().unwrap().into(),
                }
            );
        }
    }

    /// A run that exits with another code, did not run, or leaves anything
    /// but the values TEP-74 names is refused: the SDK's refusals, and an
    /// address slice with more in it, an address off both workchains, a
    /// negative or too wide balance and a missing wallet code.
    #[tokio::test]
    async fn a_failed_or_malformed_get_method_names_no_wallet() {
        let vectors = vectors();
        let master = vectors["master"].as_str().unwrap();
        let owner = vectors["arguments"][0]["raw"].as_str().unwrap();
        for refused in vectors["refused"].as_array().unwrap() {
            let (_server, client) = node(refused["response"].clone()).await;
            assert!(
                client
                    .fetch_jetton_wallet_address(master, owner)
                    .await
                    .is_err(),
                "{}",
                refused["name"]
            );
        }
        let address = |bits: &[(u64, usize)]| {
            let mut cell = crate::derivation::ton_cell::Cell::default();
            for (value, width) in bits {
                cell.uint(*value, *width).unwrap();
            }
            json!(["cell", {"bytes": STANDARD.encode(cell.to_boc().unwrap())}])
        };
        let account = (0x33, 8);
        let standard = [(4, 3), (0, 8)]
            .into_iter()
            .chain(std::iter::repeat_n(account, 32))
            .collect::<Vec<_>>();
        assert_eq!(
            wallet_address_answer(&[address(&standard)]).unwrap(),
            format!("0:{}", "33".repeat(32))
        );
        let mut longer = standard.clone();
        longer.push((1, 1));
        let mut workchain = standard.clone();
        workchain[1] = (1, 8);
        for (name, response) in [
            ("did not run", json!({"ok": false, "error": "not found"})),
            ("no exit code", json!({"ok": true, "result": {"stack": []}})),
            (
                "uninitialized",
                json!({"ok": true, "result": {"exit_code": -13, "stack": [["num", "0x0"]]}}),
            ),
            (
                "alternative exit",
                json!({"ok": true, "result": {"exit_code": 1, "stack": [address(&standard)]}}),
            ),
            ("more than an address", ran(json!([address(&longer)]))),
            ("another workchain", ran(json!([address(&workchain)]))),
            (
                "two values",
                ran(json!([address(&standard), address(&standard)])),
            ),
        ] {
            let (_server, client) = node(response).await;
            assert!(
                client
                    .fetch_jetton_wallet_address(master, owner)
                    .await
                    .is_err(),
                "{name}"
            );
        }
        let data = &vectors["wallet_data"][1]["stack"];
        assert!(wallet_data_answer(data.as_array().unwrap()).is_ok());
        for (index, entry, name) in [
            (0, json!(["num", "-0x1"]), "negative balance"),
            (
                0,
                json!(["num", format!("0x1{}", "0".repeat(32))]),
                "balance past 128 bits",
            ),
            (0, json!(["num", "0x+1"]), "signed digits"),
            (1, json!(["num", "0x1"]), "owner as a number"),
            (3, json!(["num", "0x1"]), "code as a number"),
        ] {
            let mut stack = data.clone();
            stack[index] = entry;
            assert!(
                wallet_data_answer(stack.as_array().unwrap()).is_err(),
                "{name}"
            );
        }
        assert!(wallet_data_answer(&data.as_array().unwrap()[..3]).is_err());
    }
}
