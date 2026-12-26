//! The Blockscout adapter: the Etherscan-compatible `module=account` API that
//! Blockscout serves, and Routescan, ConfluxScan and ZKsync's own explorer
//! with departures of their own ([`Dialect`]). EVM nodes cannot index by address, so EVM
//! history and the list of tokens an address holds come from here.

use crate::api::error::{ApiError, OrDecode};
use crate::api::evm_approvals::{Approval, ApprovalKind};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;

use crate::api::http::{HttpClient, RetryProfile};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvmHistoryEntry {
    pub status: String,
    pub txid: String,
    pub block_number: u64,
    pub timestamp: u64,
    pub from: String,
    pub to: String,
    /// Value in wei (string to avoid u128 overflow in JSON).
    pub value_wei: String,
    pub fee_wei: String,
    pub is_incoming: bool,
}

impl EvmHistoryEntry {
    /// A row carries the execution result the explorer gave; one that names
    /// none is refused rather than guessed at.
    pub(crate) fn history_entry(self) -> Option<crate::api::history_page::HistoryEntry> {
        Some(crate::api::history_page::HistoryEntry {
            outcome: match self.status.as_str() {
                "pending" => crate::api::history_page::HistoryOutcome::Pending,
                "confirmed" => crate::api::history_page::HistoryOutcome::Confirmed,
                "failed" => crate::api::history_page::HistoryOutcome::Failed,
                _ => return None,
            },
            txid: self.txid,
            contract: None,
            amount: crate::api::history_page::HistoryAmount::unit_digits(&self.value_wei)?,
            incoming: self.is_incoming,
            block_height: i64::try_from(self.block_number).ok(),
            timestamp: Some(self.timestamp as f64),
            counterparty: if self.is_incoming { self.from } else { self.to },
        })
    }
}

/// One ERC-20 token transfer returned by Etherscan `tokentx`. The amount is
/// the raw integer, and the token is only its contract: the tracked token's
/// own decimals scale it and name it, never the explorer's `tokenDecimal`,
/// which an explorer may leave empty.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvmTokenTransferEntry {
    pub contract: String,
    pub from: String,
    pub to: String,
    /// Raw integer amount (base units), as string.
    pub amount_raw: String,
    pub txid: String,
    pub block_number: u64,
    pub timestamp: u64,
}

/// One ERC-721 or ERC-1155 transfer, from `tokennfttx` or `token1155tx`: a
/// token id and a whole quantity, never a decimal amount.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvmNftTransferEntry {
    pub standard: crate::registry::NftStandard,
    pub contract: String,
    pub token_id: String,
    pub quantity: String,
    pub symbol: String,
    pub collection: String,
    pub from: String,
    pub to: String,
    pub txid: String,
    pub block_number: u64,
    pub timestamp: u64,
}

/// One NFT an address holds, as an explorer's inventory lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvmNftHolding {
    pub standard: crate::registry::NftStandard,
    pub contract: String,
    pub token_id: String,
    pub quantity: String,
    pub collection: String,
    pub symbol: String,
    /// The token's own name from its metadata, when it has one.
    pub name: Option<String>,
}

/// Whose version of the Etherscan API an explorer speaks, told by its URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dialect {
    Blockscout,
    /// Routescan, under `/etherscan`.
    Routescan,
    /// ConfluxScan's software, which 0G's explorer runs, under `/open/api`:
    /// rows name their time `timestamp` and count gas in hex.
    ConfluxScan,
    /// ZKsync's own block explorer API, which has no ERC-1155 list.
    ZkSync,
}

impl Dialect {
    fn of(base: &str) -> Self {
        let base = base.trim_end_matches('/');
        if base.ends_with("/etherscan") {
            Self::Routescan
        } else if base.ends_with("/open/api") {
            Self::ConfluxScan
        } else if base.contains("//block-explorer-api.") {
            Self::ZkSync
        } else {
            Self::Blockscout
        }
    }

    /// The most rows one answer holds, by what the explorer refuses to pass.
    fn max_rows(self) -> u32 {
        match self {
            Self::ConfluxScan => 100,
            _ => 500,
        }
    }
}

/// The rows a page of history asks each of `bases` for: `asked`, or the most
/// that every one of them answers, since a page is as long at whichever of
/// them serves it.
pub(crate) fn page_rows(bases: &[String], asked: u32) -> u32 {
    let most = bases
        .iter()
        .map(|base| Dialect::of(base).max_rows())
        .min()
        .unwrap_or(500);
    asked.clamp(1, most)
}

/// Whether the explorer at `base` lists the NFTs an address holds: a
/// Blockscout instance does, through its REST v2 API; the others have
/// transfer lists but no inventory.
pub fn serves_nft_inventory(base: &str) -> bool {
    Dialect::of(base) == Dialect::Blockscout
}

/// Whether the explorer at `base` lists an address's transfers of
/// `standard`.
pub(crate) fn serves_nft_transfers(base: &str, standard: crate::registry::NftStandard) -> bool {
    Dialect::of(base) != Dialect::ZkSync || standard == crate::registry::NftStandard::Erc721
}

/// Whether the explorer at `base` finds logs by their topics alone, which an
/// owner's approvals are found by: ConfluxScan wants a contract named, and
/// ZKsync's explorer answers whatever topic was asked for.
pub(crate) fn serves_approval_logs(base: &str) -> bool {
    matches!(Dialect::of(base), Dialect::Blockscout | Dialect::Routescan)
}

/// A count an explorer writes in decimal, or in hex as ConfluxScan does.
fn parse_count(text: &str) -> Option<u128> {
    match text.strip_prefix("0x") {
        Some(digits) => u128::from_str_radix(digits, 16).ok(),
        None => text.parse().ok(),
    }
}

/// A query to the keyless explorer at `base`, which already names its
/// network: no `chainid` and no key go on it.
pub fn explorer_query_url(base: &str, params: &str) -> String {
    let base = base.trim_end_matches('/');
    let suffix = if Dialect::of(base) == Dialect::Routescan || base.ends_with("/api") {
        ""
    } else {
        "/api"
    };
    format!("{base}{suffix}?{params}")
}

/// Distinguish empty history from explorer refusal by the shape of `result`.
/// Both can have status "0": an empty array is empty history, while a
/// non-array result is an error. Do not rely on explorer message wording.
fn etherscan_result_rows(
    status: &str,
    message: &str,
    result: Value,
) -> Result<Vec<Value>, ApiError> {
    match result {
        Value::Array(rows) => Ok(rows),
        _ if status == "1" => Err(ApiError::Decode(format!(
            "explorer returned a non-list result: {message}"
        ))),
        _ => Err(ApiError::Rejected(format!("explorer refused: {message}"))),
    }
}

/// `Approval(address,address,uint256)`, the event an ERC-20 approval, and an
/// ERC-721 one, which indexes its token id as a fourth topic, is logged under.
/// Each topic here is the `keccak256` of its event.
pub(crate) const APPROVAL_TOPIC: &str =
    "0x8c5be1e5ebec7d5bd14f71427d1e84f3dd0314c0f7b2291e5b200ac8c7c3b925";
/// `ApprovalForAll(address,address,bool)`, an ERC-721 or ERC-1155
/// collection's operator.
pub(crate) const APPROVAL_FOR_ALL_TOPIC: &str =
    "0x17307eab39ab6107e8899845ad3d59bd9653f200f220920489ca2b5937696c31";
/// Permit2's `Approval(address,address,address,uint160,uint48)`, an allowance
/// its owner set.
pub(crate) const PERMIT2_APPROVAL_TOPIC: &str =
    "0xda9fa7c1b00402c17d0161b249b1ab8bbec047c5a52207b9c112deffd817036b";
/// Permit2's `Permit(address,address,address,uint160,uint48,uint48)`, one its
/// owner signed and another submitted.
pub(crate) const PERMIT2_PERMIT_TOPIC: &str =
    "0xc6a377bfc4eb120024a8ac08eef205be16b817020812c73223e81d1bdb9708ec";

/// The most rows one `getLogs` answer holds, asked for as its `offset`
/// (Routescan answers 100 without one, Blockscout at most 1,000); a full page
/// means there may be more from its last block on.
const LOG_PAGE: usize = 1000;
/// How many pages one scan reads before saying it stopped short.
const LOG_PAGES: usize = 20;
/// The most approvals of single NFTs one scan gives, the latest logged ones,
/// before saying it stopped short: each takes two reads to confirm, and a
/// transfer has cleared nearly every one a trading wallet logged.
const NFT_APPROVALS: usize = 100;

/// The approvals an owner has logged, each once, and whether they are all of
/// them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalLogs {
    pub approvals: Vec<Approval>,
    pub complete: bool,
}

/// One log an owner is the first indexed argument of.
struct OwnerLog {
    contract: String,
    /// The other indexed arguments, each an ABI word.
    indexed: Vec<[u8; 32]>,
}

pub struct BlockscoutClient {
    pub(crate) client: std::sync::Arc<HttpClient>,
}

impl Default for BlockscoutClient {
    fn default() -> Self {
        Self::new()
    }
}

impl BlockscoutClient {
    pub fn new() -> Self {
        Self {
            client: HttpClient::shared(),
        }
    }

    /// Whether the explorer at `base` named `chain`'s network, by the
    /// `eth_chainId` of its node API (`POST /api/eth-rpc`): `Ok(false)` where
    /// it takes no such request or was never told its chain id. Routescan has
    /// no such call; a URL of its that names another chain id is refused.
    pub(crate) async fn verify_network(
        &self,
        chain: crate::registry::Chain,
        base: &str,
    ) -> Result<bool, ApiError> {
        let expected = chain.evm_chain_id()?;
        let base = base.trim_end_matches('/');
        let on_chain = |found: u64| {
            if found == expected {
                return Ok(true);
            }
            Err(ApiError::wrong_network(format!(
                "{base} serves chain {found}, not {}",
                chain.chain_display_name()
            )))
        };
        if let Some(network) = base.strip_suffix("/etherscan") {
            let named = network.rsplit_once("/evm/").map(|(_, id)| id);
            return match named.and_then(|id| id.parse::<u64>().ok()) {
                Some(found) => on_chain(found).map(|_| false),
                None => Ok(false),
            };
        }
        let answer: Result<Value, ApiError> = self
            .client
            .post_json(
                &format!("{}/api/eth-rpc", base.trim_end_matches("/api")),
                &serde_json::json!({
                    "jsonrpc": "2.0", "id": 1, "method": "eth_chainId", "params": [],
                }),
                RetryProfile::ChainRead,
            )
            .await;
        let answer = match answer {
            Err(error @ ApiError::Status { .. }) if !error.is_transient() => return Ok(false),
            answer => answer?,
        };
        let Some(named) = answer["result"].as_str() else {
            return Ok(false);
        };
        on_chain(crate::api::evm_json_rpc::parse_hex_u64(named)?)
    }

    /// Every approval `owner` has logged: ERC-20 allowances, allowances kept
    /// in the network's `permit2` contract, NFT collections' operators, and
    /// the last one of each single NFT, which has one at a time, unless that
    /// one approves nobody.
    pub async fn fetch_approval_logs(
        &self,
        owner: &str,
        permit2: &str,
        base: &str,
    ) -> Result<ApprovalLogs, ApiError> {
        let address = |word: &[u8; 32]| format!("0x{}", hex::encode(&word[12..]));
        let mut scan = ApprovalLogs {
            approvals: Vec::new(),
            complete: true,
        };
        let mut nfts = Vec::new();
        let mut seen = HashSet::new();
        for (event, emitter) in [
            (APPROVAL_TOPIC, None),
            (PERMIT2_APPROVAL_TOPIC, Some(permit2)),
            (PERMIT2_PERMIT_TOPIC, Some(permit2)),
            (APPROVAL_FOR_ALL_TOPIC, None),
        ] {
            let (logs, complete) = self.fetch_owner_logs(owner, event, emitter, base).await?;
            scan.complete &= complete;
            for OwnerLog { contract, indexed } in logs {
                let (kind, token, spender) = match (event, indexed.as_slice()) {
                    (APPROVAL_TOPIC, [spender]) => (ApprovalKind::Allowance, contract, spender),
                    (APPROVAL_TOPIC, [spender, id]) => {
                        nfts.push((contract, *id, *spender));
                        continue;
                    }
                    (PERMIT2_APPROVAL_TOPIC | PERMIT2_PERMIT_TOPIC, [token, spender]) => {
                        (ApprovalKind::Permit2, address(token), spender)
                    }
                    (APPROVAL_FOR_ALL_TOPIC, [spender]) => {
                        (ApprovalKind::Operator, contract, spender)
                    }
                    _ => continue,
                };
                let approval = Approval {
                    kind,
                    token,
                    spender: address(spender),
                };
                if seen.insert(approval.clone()) {
                    scan.approvals.push(approval);
                }
            }
        }
        let mut replaced = HashSet::new();
        nfts.reverse();
        nfts.retain(|(contract, id, _)| replaced.insert((contract.clone(), *id)));
        nfts.retain(|(_, _, spender)| *spender != [0; 32]);
        scan.complete &= nfts.len() <= NFT_APPROVALS;
        nfts.truncate(NFT_APPROVALS);
        scan.approvals
            .extend(nfts.into_iter().rev().map(|(token, id, spender)| Approval {
                kind: ApprovalKind::Nft {
                    token_id: num_bigint::BigUint::from_bytes_be(&id).to_string(),
                },
                token,
                spender: address(&spender),
            }));
        Ok(scan)
    }

    /// Every log of `event` whose first indexed argument is `owner`, from any
    /// contract or `emitter` alone, through the explorer's Etherscan-compatible
    /// `getLogs`, and whether the scan reached the end of them. Paged by
    /// block, so only a page oldest first leads to the next: the scan stops
    /// short at a full page in any other order, and at a block holding more
    /// than a page.
    async fn fetch_owner_logs(
        &self,
        owner: &str,
        event: &str,
        emitter: Option<&str>,
        base: &str,
    ) -> Result<(Vec<OwnerLog>, bool), ApiError> {
        #[derive(Deserialize)]
        struct ApiResp {
            status: String,
            #[serde(default)]
            message: String,
            result: Value,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Log {
            address: String,
            topics: Vec<Option<String>>,
            block_number: String,
            transaction_hash: String,
            log_index: String,
        }
        let owner_topic = format!(
            "0x{:0>64}",
            owner.trim_start_matches("0x").to_ascii_lowercase()
        );
        let emitted_by = emitter.map_or_else(String::new, |emitter| format!("&address={emitter}"));
        let mut logs = Vec::new();
        let mut seen = HashSet::new();
        let mut from_block = 0u64;
        for _ in 0..LOG_PAGES {
            let url = explorer_query_url(
                base,
                &format!(
                    "module=logs&action=getLogs&fromBlock={from_block}&toBlock=latest{emitted_by}\
                     &topic0={event}&topic1={owner_topic}&topic0_1_opr=and\
                     &page=1&offset={LOG_PAGE}"
                ),
            );
            let response: ApiResp = self.client.get_json(&url, RetryProfile::ChainRead).await?;
            let rows = etherscan_result_rows(&response.status, &response.message, response.result)?;
            let full = rows.len() >= LOG_PAGE;
            let mut last_block = from_block;
            let mut oldest_first = true;
            for row in rows {
                let log: Log = serde_json::from_value(row)
                    .map_err(|e| ApiError::Decode(format!("approval log: {e}")))?;
                let block = crate::api::evm_json_rpc::parse_hex_u64(&log.block_number)?;
                oldest_first &= last_block <= block;
                last_block = block;
                if !seen.insert((log.transaction_hash.clone(), log.log_index.clone())) {
                    continue;
                }
                let topics: Vec<String> = log.topics.into_iter().flatten().collect();
                let [first, second, indexed @ ..] = topics.as_slice() else {
                    continue;
                };
                if first != event
                    || *second != owner_topic
                    || emitter.is_some_and(|emitter| !log.address.eq_ignore_ascii_case(emitter))
                {
                    continue;
                }
                let Some(indexed) = indexed
                    .iter()
                    .map(|topic| -> Option<[u8; 32]> {
                        let word = crate::api::json_rpc::decode_hex(topic).ok()?;
                        word.try_into().ok()
                    })
                    .collect::<Option<Vec<_>>>()
                else {
                    continue;
                };
                logs.push(OwnerLog {
                    contract: log.address.to_ascii_lowercase(),
                    indexed,
                });
            }
            if !full {
                return Ok((logs, true));
            }
            if !oldest_first || last_block == from_block {
                break;
            }
            // A full page may cut its last block short: read from that block
            // again, and the seen set drops what repeats.
            from_block = last_block;
        }
        Ok((logs, false))
    }

    pub async fn fetch_history(
        &self,
        address: &str,
        base: &str,
        page: u32,
        page_size: u32,
    ) -> Result<Vec<EvmHistoryEntry>, ApiError> {
        let addr_lower = address.to_lowercase();
        let page = page.max(1);
        let page_size = page_size.clamp(1, 500);
        let url = explorer_query_url(
            base,
            &format!(
                "module=account&action=txlist&address={addr_lower}&sort=desc&page={page}&offset={page_size}"
            ),
        );

        #[derive(Deserialize)]
        struct ApiResp {
            status: String,
            #[serde(default)]
            message: String,
            result: Value,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct TxItem {
            #[serde(default)]
            is_error: Option<String>,
            #[serde(default, rename = "txreceipt_status")]
            receipt_status: Option<String>,
            hash: String,
            block_number: String,
            #[serde(alias = "timestamp")]
            time_stamp: String,
            from: String,
            to: String,
            value: String,
            gas_price: String,
            gas_used: String,
        }

        let resp: ApiResp = self.client.get_json(&url, RetryProfile::ChainRead).await?;
        let rows = etherscan_result_rows(&resp.status, &resp.message, resp.result)?;
        let items: Vec<TxItem> = serde_json::from_value(Value::Array(rows))
            .map_err(|e| ApiError::Decode(format!("history parse: {e}")))?;

        let addr_norm = address.to_lowercase();

        items
            .into_iter()
            .map(|tx| {
                let status = match (tx.is_error.as_deref(), tx.receipt_status.as_deref()) {
                    (Some("1"), _) | (_, Some("0")) => "failed",
                    (Some("0"), _) | (_, Some("1")) => "confirmed",
                    _ => return Err(ApiError::Decode("history missing execution status".into())),
                };
                let gas_price = parse_count(&tx.gas_price).or_decode("history gas price")?;
                let gas_used = parse_count(&tx.gas_used).or_decode("history gas used")?;
                let fee_wei = gas_price.saturating_mul(gas_used).to_string();
                // The explorer lists only mined transactions.
                let timestamp =
                    crate::api::time::confirmed_history_time(tx.time_stamp.parse().ok(), &tx.hash)?;
                Ok(EvmHistoryEntry {
                    status: status.into(),
                    txid: tx.hash,
                    block_number: tx
                        .block_number
                        .parse()
                        .ok()
                        .or_decode("history block number")?,
                    timestamp,
                    from: tx.from.clone(),
                    to: tx.to.clone(),
                    value_wei: tx.value,
                    fee_wei,
                    is_incoming: tx.to.to_lowercase() == addr_norm,
                })
            })
            .collect()
    }

    /// Every ERC-20 token `address` holds, with the explorer's balance and the
    /// contract's decimals.
    ///
    /// Explorers spell this differently. Blockscout answers `tokenlist` with
    /// the whole list, and ZKsync's explorer `addresstokenbalance`, which it
    /// does not page; Routescan and ConfluxScan answer the latter with as many
    /// rows as `offset` asks, up to a window of 10,000 and of 100. That is
    /// asked for in one answer: its
    /// order follows what the holdings are worth, so between two pages a
    /// token that moved up or dropped out would hide another. A list cut
    /// short would read every token past the cut as a zero balance, so one
    /// that fills the window, counting every row sent rather than the
    /// balances left once some are dropped, is refused rather than truncated.
    pub async fn fetch_token_holdings(
        &self,
        address: &str,
        base: &str,
    ) -> Result<TokenList, ApiError> {
        let address = address.to_lowercase();
        let (action, window) = match Dialect::of(base) {
            Dialect::Blockscout => ("tokenlist", None),
            Dialect::ZkSync => ("addresstokenbalance", None),
            Dialect::Routescan => ("addresstokenbalance", Some(10_000)),
            Dialect::ConfluxScan => ("addresstokenbalance", Some(100)),
        };
        let mut query = format!("module=account&action={action}&address={address}");
        if let Some(window) = window {
            query.push_str(&format!("&page=1&offset={window}"));
        }
        let response: Value = self
            .client
            .get_json(&explorer_query_url(base, &query), RetryProfile::ChainRead)
            .await?;
        let sent = response["result"].as_array().map_or(0, Vec::len);
        if let Some(window) = window.filter(|window| sent >= *window) {
            return Err(ApiError::Rejected(format!(
                "holds {window} tokens or more; the list cannot be read whole"
            )));
        }
        parse_token_list(response)
    }

    /// One page of `address`'s ERC-20 transfers via Etherscan `tokentx`, and
    /// whether the page was full, so another may follow.
    pub async fn fetch_token_transfers(
        &self,
        address: &str,
        base: &str,
        page: u32,
        page_size: u32,
    ) -> Result<(Vec<EvmTokenTransferEntry>, bool), ApiError> {
        let addr_lower = address.to_lowercase();
        let safe_page = page.max(1);
        let safe_size = page_size.clamp(1, 500);
        let url = explorer_query_url(
            base,
            &format!(
                "module=account&action=tokentx&address={addr_lower}&page={safe_page}&offset={safe_size}&sort=desc"
            ),
        );

        #[derive(Deserialize)]
        struct ApiResp {
            status: String,
            #[serde(default)]
            message: String,
            result: serde_json::Value,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct TxItem {
            block_number: String,
            #[serde(alias = "timestamp")]
            time_stamp: String,
            hash: String,
            from: String,
            to: String,
            contract_address: String,
            value: String,
            /// Present on an NFT's transfer, which is no fungible amount.
            #[serde(default, rename = "tokenID")]
            token_id: Option<String>,
        }

        let resp: ApiResp = self.client.get_json(&url, RetryProfile::ChainRead).await?;
        let rows = etherscan_result_rows(&resp.status, &resp.message, resp.result)?;
        let full = rows.len() >= safe_size as usize;

        let items: Vec<TxItem> = serde_json::from_value(serde_json::Value::Array(rows))
            .map_err(|e| ApiError::Decode(format!("token transfer parse: {e}")))?;

        let entries = items
            .into_iter()
            // A transfer of a token id moves no fungible amount.
            .filter(|tx| tx.token_id.as_deref().is_none_or(str::is_empty))
            .map(|tx| {
                if tx.value.is_empty() || !tx.value.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(ApiError::Decode(format!(
                        "token transfer {}: malformed value",
                        tx.hash
                    )));
                }
                let timestamp =
                    crate::api::time::confirmed_history_time(tx.time_stamp.parse().ok(), &tx.hash)?;
                Ok(EvmTokenTransferEntry {
                    contract: tx.contract_address.to_lowercase(),
                    from: tx.from.to_lowercase(),
                    to: tx.to.to_lowercase(),
                    amount_raw: tx.value,
                    txid: tx.hash,
                    block_number: tx
                        .block_number
                        .parse()
                        .ok()
                        .or_decode("history block number")?,
                    timestamp,
                })
            })
            .collect::<Result<Vec<_>, ApiError>>()?;
        Ok((entries, full))
    }
}

impl BlockscoutClient {
    /// One page of `address`'s ERC-721 (`tokennfttx`) or ERC-1155
    /// (`token1155tx`) transfers, newest first, and whether the page was
    /// full, so another may follow.
    pub async fn fetch_nft_transfers(
        &self,
        address: &str,
        base: &str,
        standard: crate::registry::NftStandard,
        page: u32,
        page_size: u32,
    ) -> Result<(Vec<EvmNftTransferEntry>, bool), ApiError> {
        use crate::api::evm_nft::canonical_uint256;
        use crate::registry::NftStandard;
        #[derive(Deserialize)]
        struct ApiResp {
            status: String,
            #[serde(default)]
            message: String,
            result: Value,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct TxItem {
            block_number: String,
            #[serde(alias = "timestamp")]
            time_stamp: String,
            hash: String,
            from: String,
            to: String,
            contract_address: String,
            // Blockscout writes `null` for a collection with no name.
            #[serde(default)]
            token_name: Option<String>,
            #[serde(default)]
            token_symbol: Option<String>,
            #[serde(rename = "tokenID")]
            token_id: String,
            #[serde(default)]
            token_value: Option<String>,
        }
        let page_size = page_size.clamp(1, 500);
        let action = match standard {
            NftStandard::Erc721 => "tokennfttx",
            NftStandard::Erc1155 => "token1155tx",
            NftStandard::Cip25 | NftStandard::Cip68 | NftStandard::Ordinals => {
                return Err(ApiError::invalid("Not an EVM NFT standard"));
            }
        };
        let url = explorer_query_url(
            base,
            &format!(
                "module=account&action={action}&address={}&page={}&offset={page_size}&sort=desc",
                address.to_lowercase(),
                page.max(1),
            ),
        );
        let resp: ApiResp = self.client.get_json(&url, RetryProfile::ChainRead).await?;
        let rows = etherscan_result_rows(&resp.status, &resp.message, resp.result)?;
        let full = rows.len() >= page_size as usize;
        let items: Vec<TxItem> = serde_json::from_value(Value::Array(rows))
            .map_err(|e| ApiError::Decode(format!("NFT transfer parse: {e}")))?;
        let entries = items
            .into_iter()
            .map(|tx| {
                let token_id = canonical_uint256(&tx.token_id)
                    .ok_or_else(|| ApiError::decode("NFT transfer: invalid token id"))?;
                // An ERC-721 transfer moves the one token; an ERC-1155
                // transfer states its whole-number quantity.
                let quantity = match standard {
                    NftStandard::Erc721 => "1".to_string(),
                    // ERC-1155, the only other standard read here.
                    _ => tx
                        .token_value
                        .as_deref()
                        .and_then(canonical_uint256)
                        .ok_or_else(|| ApiError::decode("NFT transfer: invalid quantity"))?,
                };
                Ok(EvmNftTransferEntry {
                    standard,
                    contract: tx.contract_address.to_lowercase(),
                    token_id,
                    quantity,
                    symbol: tx.token_symbol.unwrap_or_default(),
                    collection: tx.token_name.unwrap_or_default(),
                    from: tx.from.to_lowercase(),
                    to: tx.to.to_lowercase(),
                    block_number: tx
                        .block_number
                        .parse()
                        .ok()
                        .or_decode("history block number")?,
                    timestamp: crate::api::time::confirmed_history_time(
                        tx.time_stamp.parse().ok(),
                        &tx.hash,
                    )?,
                    txid: tx.hash,
                })
            })
            .collect::<Result<Vec<_>, ApiError>>()?;
        Ok((entries, full))
    }

    /// Every ERC-721 and ERC-1155 token `address` holds, from a Blockscout
    /// instance's inventory, and whether the list is complete. Only an
    /// explorer [`serves_nft_inventory`] is asked.
    pub async fn fetch_nft_inventory(
        &self,
        address: &str,
        base: &str,
    ) -> Result<(Vec<EvmNftHolding>, bool), ApiError> {
        if !serves_nft_inventory(base) {
            return Err(ApiError::invalid("This explorer keeps no NFT inventory"));
        }
        let root = base.trim_end_matches('/').trim_end_matches("/api");
        let address = address.to_lowercase();
        let mut holdings = Vec::new();
        let mut complete = true;
        let mut cursor: Option<Value> = None;
        // Fifty a page; twenty pages are a thousand tokens, and a list past
        // that is reported as not complete rather than read as all there is.
        for _ in 0..20 {
            let mut url = format!("{root}/api/v2/addresses/{address}/nft?type=ERC-721%2CERC-1155");
            if let Some(next) = cursor.as_ref().and_then(Value::as_object) {
                for (key, value) in next {
                    let value = match value {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    };
                    url.push_str(&format!(
                        "&{key}={}",
                        crate::api::history_page::query_value(&value)
                    ));
                }
            }
            let page: Value = self.client.get_json(&url, RetryProfile::ChainRead).await?;
            let (read, whole) = parse_nft_inventory(&page)?;
            holdings.extend(read);
            complete &= whole;
            match page.get("next_page_params").filter(|next| !next.is_null()) {
                Some(next) => cursor = Some(next.clone()),
                None => return Ok((holdings, complete)),
            }
        }
        Ok((holdings, false))
    }
}

/// One page of a Blockscout `/api/v2/addresses/{address}/nft` answer, and
/// whether every row on it was read. A row of another kind (ERC-404, which
/// a type filter can let through) is not an NFT here, nor is a quantity of
/// zero; a row whose contract, id or quantity does not read is left out and
/// the page reported short, rather than one indexer row hiding the others.
fn parse_nft_inventory(page: &Value) -> Result<(Vec<EvmNftHolding>, bool), ApiError> {
    use crate::api::evm_nft::canonical_uint256;
    use crate::registry::NftStandard;
    let items = page
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| ApiError::decode("NFT inventory: missing items"))?;
    let text = |value: Option<&Value>| value.and_then(Value::as_str).map(str::to_string);
    let mut whole = true;
    let mut holdings = Vec::new();
    for item in items {
        let Some(standard) = item
            .get("token_type")
            .and_then(Value::as_str)
            .and_then(NftStandard::parse)
            .filter(|standard| matches!(standard, NftStandard::Erc721 | NftStandard::Erc1155))
        else {
            continue;
        };
        let token = item.get("token").unwrap_or(&Value::Null);
        let contract =
            text(token.get("address_hash").or_else(|| token.get("address"))).filter(|contract| {
                contract.len() == 42
                    && contract.starts_with("0x")
                    && contract[2..].bytes().all(|b| b.is_ascii_hexdigit())
            });
        let token_id = text(item.get("id")).as_deref().and_then(canonical_uint256);
        let quantity = match standard {
            NftStandard::Erc721 => Some("1".to_string()),
            // ERC-1155, the only other standard kept above.
            _ => text(item.get("value"))
                .as_deref()
                .and_then(canonical_uint256),
        };
        let (Some(contract), Some(token_id), Some(quantity)) = (contract, token_id, quantity)
        else {
            whole = false;
            continue;
        };
        // A row for an ERC-1155 id the address no longer holds.
        if quantity == "0" {
            continue;
        }
        holdings.push(EvmNftHolding {
            standard,
            contract: contract.to_lowercase(),
            token_id,
            quantity,
            collection: text(token.get("name")).unwrap_or_default(),
            symbol: text(token.get("symbol")).unwrap_or_default(),
            name: text(item.pointer("/metadata/name"))
                .map(|name| name.trim().to_string())
                .filter(|name| !name.is_empty()),
        });
    }
    Ok((holdings, whole))
}

/// What an explorer lists an address holding: each ERC-20 balance, and the
/// ERC-20 contracts it names with a balance that does not parse (not a
/// number, or past `u128`). Those are neither held nor empty: a reader
/// leaves such a token's balance as it was.
#[derive(Debug, Default)]
pub struct TokenList {
    pub held: Vec<crate::api::HeldToken>,
    /// Lowercase contract addresses.
    pub unread: Vec<String>,
}

/// The fungible holdings in a `tokenlist` (Blockscout) or
/// `addresstokenbalance` (Routescan) answer. NFTs are not balances; a row
/// whose balance does not parse is somebody's spam, not a reason to drop the
/// whole list, and is named among the unread.
fn parse_token_list(response: Value) -> Result<TokenList, ApiError> {
    let status = response
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let message = response
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let result = response.get("result").cloned().unwrap_or(Value::Null);
    let field = |row: &Value, names: &[&str]| {
        names
            .iter()
            .find_map(|name| row.get(*name).and_then(Value::as_str))
            .map(str::to_owned)
    };
    let mut list = TokenList::default();
    for row in etherscan_result_rows(&status, &message, result)?
        .iter()
        .filter(|row| field(row, &["type"]).is_none_or(|kind| kind == "ERC-20"))
    {
        let Some(contract) = field(row, &["contractAddress", "TokenAddress"]) else {
            continue;
        };
        let contract = contract.to_lowercase();
        let Some(balance_raw) =
            field(row, &["balance", "TokenQuantity"]).and_then(|balance| balance.parse().ok())
        else {
            list.unread.push(contract);
            continue;
        };
        let decimals = field(row, &["decimals", "TokenDivisor"])
            .and_then(|d| d.parse::<u128>().ok())
            .and_then(|d| crate::api::checked_token_decimals(d).ok());
        list.held.push(crate::api::HeldToken {
            standard: None,
            contract,
            balance_raw,
            decimals,
        });
    }
    Ok(list)
}

#[cfg(test)]
mod a_token_list_reads_both_dialects {
    use super::parse_token_list;
    use serde_json::json;

    /// Shapes captured from `eth.blockscout.com` and Routescan.
    #[test]
    fn fungible_rows_are_kept_and_the_rest_are_not() {
        let blockscout = parse_token_list(json!({"message":"OK","status":"1","result":[
            {"balance":"2000000","contractAddress":"0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48",
             "decimals":"6","name":"USD Coin","symbol":"USDC","type":"ERC-20"},
            {"balance":"1","contractAddress":"0x0000000000696760e15f265e828db644a0c242eb",
             "decimals":"","name":"Wei Name Service","symbol":"WEI","type":"ERC-721"},
            {"balance":"not a number","contractAddress":"0x1111111111111111111111111111111111111111",
             "decimals":"18","name":"Spam","symbol":"SPAM","type":"ERC-20"}
        ]}))
        .expect("a list");
        assert_eq!(
            blockscout.unread,
            ["0x1111111111111111111111111111111111111111"]
        );
        let blockscout = blockscout.held;
        assert_eq!(blockscout.len(), 1);
        assert_eq!(
            blockscout[0].contract,
            "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"
        );
        assert_eq!(blockscout[0].balance_raw, 2_000_000);
        assert_eq!(blockscout[0].decimals, Some(6));

        let routescan = parse_token_list(json!({"status":"1","message":"OK","result":[
            {"TokenAddress":"0x9702230A8Ea53601f5cD2dc00fDBc13d4dF4A8c7","TokenName":"TetherToken",
             "TokenSymbol":"USDt","TokenQuantity":"2002129","TokenDivisor":"6"}
        ]}))
        .expect("a list")
        .held;
        assert_eq!(routescan.len(), 1);
        assert_eq!(routescan[0].balance_raw, 2_002_129);
        assert_eq!(routescan[0].decimals, Some(6));
    }

    /// An address holding nothing is a list; an explorer refusing is not.
    #[test]
    fn an_empty_list_is_data_and_a_refusal_is_an_error() {
        assert!(
            parse_token_list(json!({"status":"0","message":"No tokens found","result":[]}))
                .expect("empty is data")
                .held
                .is_empty()
        );
        assert!(
            parse_token_list(json!({"status":"0","message":"NOTOK",
                "result":"Error! Missing Or invalid Action name"}))
            .is_err()
        );
    }
}

#[cfg(test)]
mod a_refusal_is_not_an_empty_history {
    use super::etherscan_result_rows;
    use serde_json::json;

    /// The payloads are the ones these explorers actually return — captured
    /// from `api.etherscan.io` and `base.blockscout.com` rather than guessed.
    ///
    /// All three answer `status: "0"`; each must surface as an error, not as
    /// an empty history.
    #[test]
    fn the_three_shapes_that_all_say_status_zero() {
        // Etherscan V2 with no key. The V2 API has no keyless tier at all, so
        // this is what every EVM history call returned once the key was blank.
        assert!(etherscan_result_rows("0", "NOTOK", json!("Missing/Invalid API Key")).is_err());

        // Blockscout, intermittently — one call in three during this survey.
        assert!(etherscan_result_rows("0", "Something went wrong.", json!(null)).is_err());

        // An address that genuinely has no transactions. The only one of the
        // three that is data.
        assert_eq!(
            etherscan_result_rows("0", "No transactions found", json!([])).expect("empty is data"),
            Vec::<serde_json::Value>::new()
        );
    }

    /// Judged on the shape, so it does not depend on an explorer's wording.
    #[test]
    fn a_populated_result_passes_whatever_the_message_says() {
        let rows = etherscan_result_rows("1", "OK", json!([{"hash": "0x1"}])).expect("rows");
        assert_eq!(rows.len(), 1);
    }

    /// `status: "1"` with a non-list result is malformed, not empty.
    #[test]
    fn success_with_the_wrong_shape_is_still_a_failure() {
        assert!(etherscan_result_rows("1", "OK", json!("not a list")).is_err());
    }
}

#[cfg(test)]
mod explorer_queries {
    use super::explorer_query_url;

    /// A keyless source carries the chain in its base, so no `chainid` and no
    /// key go on the query.
    #[test]
    fn an_open_source_sends_neither_a_chainid_nor_a_key() {
        assert_eq!(
            explorer_query_url(
                "https://eth.blockscout.com",
                "module=account&action=txlist&address=0xabc",
            ),
            "https://eth.blockscout.com/api?module=account&action=txlist&address=0xabc"
        );
    }

    #[test]
    fn explicit_history_api_paths_are_not_extended() {
        for base in ["https://example.org/api", "https://example.org/etherscan/"] {
            assert_eq!(
                explorer_query_url(base, "action=txlist"),
                format!("{}?action=txlist", base.trim_end_matches('/'))
            );
        }
    }
}

#[cfg(test)]
mod history_page_tests {
    use super::*;
    use serde_json::json;
    use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

    #[tokio::test]
    async fn native_history_obeys_page_and_size_and_propagates_errors() {
        let server = MockServer::start().await;
        Mock::given(any()).respond_with(|request: &Request| {
            let query: std::collections::HashMap<_,_> = request.url.query_pairs().into_owned().collect();
            let page = &query["page"];
            if page == "3" {
                return ResponseTemplate::new(200).set_body_json(json!({"status":"0","message":"NOTOK","result":"rate limited"}));
            }
            ResponseTemplate::new(200).set_body_json(json!({"status":"1","message":"OK","result":[{
                "hash":format!("page-{page}"), "blockNumber":"123", "timeStamp":"456", "from":"from", "to":"to",
                "value":"1", "gasPrice":"1", "gasUsed":"21000", "isError":"0"
            }]}))
        }).mount(&server).await;
        let source = Box::leak(server.uri().into_boxed_str());
        let client = BlockscoutClient::new();
        for page in [1, 2] {
            let rows = client.fetch_history("FROM", source, page, 7).await.unwrap();
            assert_eq!(rows[0].txid, format!("page-{page}"));
        }
        assert!(client.fetch_history("from", source, 3, 7).await.is_err());
        for request in server.received_requests().await.unwrap() {
            let query: std::collections::HashMap<_, _> =
                request.url.query_pairs().into_owned().collect();
            assert_eq!(query["offset"], "7");
            assert_eq!(query["action"], "txlist");
        }
    }
}

#[cfg(test)]
mod execution_history_regressions {
    use super::*;
    use serde_json::json;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};
    #[tokio::test]
    async fn history_preserves_reverts_and_refuses_unknown_execution_status() {
        for (flags, expected) in [
            (
                json!({"isError":"1", "txreceipt_status":"0"}),
                Some("failed"),
            ),
            (json!({"isError":"0"}), Some("confirmed")),
            (json!({}), None),
        ] {
            let server = MockServer::start().await;
            let mut row = json!({"hash":"tx","blockNumber":"1","timeStamp":"1700000000","from":"from","to":"to","value":"100","gasPrice":"1","gasUsed":"1"});
            row.as_object_mut()
                .unwrap()
                .extend(flags.as_object().unwrap().clone());
            Mock::given(any())
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"status":"1","message":"OK","result":[row]})),
                )
                .mount(&server)
                .await;
            let source = Box::leak(server.uri().into_boxed_str());
            let result = BlockscoutClient::new()
                .fetch_history("from", source, 1, 20)
                .await;
            match expected {
                Some(status) => assert_eq!(result.unwrap()[0].status, status),
                None => assert!(result.is_err()),
            }
        }
    }
}

#[cfg(test)]
mod nft_answers {
    use super::*;
    use crate::registry::NftStandard;
    use serde_json::json;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::query_param};

    fn fixture() -> Value {
        serde_json::from_str(include_str!("../../tests/fixtures/blockscout-nft.json")).unwrap()
    }

    /// The inventory page Blockscout answered: both standards, collection
    /// names it could not read as `null`, metadata names where tokens have
    /// them, contracts checksummed.
    #[test]
    fn an_inventory_page_reads_as_tokens_not_balances() {
        let (holdings, whole) = parse_nft_inventory(&fixture()["inventory"]).unwrap();
        assert!(whole);
        assert_eq!(holdings.len(), 3);
        assert_eq!(
            holdings[0],
            EvmNftHolding {
                standard: NftStandard::Erc721,
                contract: "0x1338f0bce9fc48373bfa96f0d4d558497b2ea230".into(),
                token_id: "0".into(),
                quantity: "1".into(),
                collection: "QA-Test-NFT".into(),
                symbol: "QANFT".into(),
                name: None,
            }
        );
        assert_eq!(holdings[1].standard, NftStandard::Erc1155);
        assert_eq!(
            (holdings[1].token_id.as_str(), holdings[1].quantity.as_str()),
            ("2", "1")
        );
        assert_eq!(holdings[1].collection, "");
        assert!(holdings[1].name.is_some());

        // Rows that do not read are left out and the page reported short; a
        // row of another standard, or an emptied ERC-1155 id, is no NFT.
        let mut page = fixture()["inventory"].clone();
        let items = page["items"].as_array_mut().unwrap();
        items[0]["id"] = json!("1.5");
        items[1]["value"] = json!("0");
        items[2]["token_type"] = json!("ERC-404");
        let (holdings, whole) = parse_nft_inventory(&page).unwrap();
        assert!(holdings.is_empty() && !whole);
        // Leaving those two out is no gap in the list.
        let mut page = fixture()["inventory"].clone();
        page["items"][1]["value"] = json!("0");
        page["items"][2]["token_type"] = json!("ERC-404");
        let (holdings, whole) = parse_nft_inventory(&page).unwrap();
        assert!(whole);
        assert_eq!(holdings.len(), 1);
        assert!(parse_nft_inventory(&json!({"message": "Not found"})).is_err());
    }

    /// The inventory follows `next_page_params` to its end, and Routescan,
    /// which keeps none, is never asked for one.
    #[tokio::test]
    async fn the_inventory_is_read_to_its_end() {
        let server = MockServer::start().await;
        let next = fixture()["next_page_params"].clone();
        let mut first = fixture()["inventory"].clone();
        first["next_page_params"] = next.clone();
        Mock::given(query_param("token_id", "1"))
            .and(query_param(
                "token_contract_address_hash",
                next["token_contract_address_hash"].as_str().unwrap(),
            ))
            .and(query_param("items_count", "50"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"items": [fixture()["inventory"]["items"][0]], "next_page_params": null}),
            ))
            .mount(&server)
            .await;
        Mock::given(query_param("type", "ERC-721,ERC-1155"))
            .respond_with(ResponseTemplate::new(200).set_body_json(first))
            .mount(&server)
            .await;
        let client = BlockscoutClient::new();
        let (holdings, complete) = client
            .fetch_nft_inventory("0x000000000000000000000000000000000000dEaD", &server.uri())
            .await
            .unwrap();
        assert!(complete);
        assert_eq!(holdings.len(), 4);
        let paths: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|request| request.url.path().to_string())
            .collect();
        assert_eq!(
            paths,
            vec!["/api/v2/addresses/0x000000000000000000000000000000000000dead/nft"; 2]
        );
        let routescan = "https://api.routescan.io/v2/network/mainnet/evm/43114/etherscan";
        assert!(!serves_nft_inventory(routescan));
        assert!(
            client
                .fetch_nft_inventory("0xabc", routescan)
                .await
                .is_err()
        );
    }

    /// Both transfer lists, as Blockscout and Routescan answer them: token
    /// ids and whole quantities, a collection without a name read as empty.
    #[tokio::test]
    async fn transfers_carry_ids_and_quantities() {
        for (answer, standard, expected) in [
            (
                fixture()["erc721_transfers"].clone(),
                NftStandard::Erc721,
                vec![("0", "1", "QA-Test-NFT")],
            ),
            (
                fixture()["erc1155_transfers"].clone(),
                NftStandard::Erc1155,
                vec![("1", "1", ""), ("2", "1", "")],
            ),
            (
                fixture()["routescan_erc1155_transfers"].clone(),
                NftStandard::Erc1155,
                vec![("1780468422553", "1", "Frqtal FNFT"); 2],
            ),
        ] {
            let server = MockServer::start().await;
            let action = if standard == NftStandard::Erc721 {
                "tokennfttx"
            } else {
                "token1155tx"
            };
            Mock::given(query_param("action", action))
                .respond_with(ResponseTemplate::new(200).set_body_json(answer))
                .mount(&server)
                .await;
            let (entries, full) = BlockscoutClient::new()
                .fetch_nft_transfers(
                    "0x000000000000000000000000000000000000dead",
                    &server.uri(),
                    standard,
                    1,
                    2,
                )
                .await
                .unwrap();
            assert_eq!(full, expected.len() == 2);
            assert_eq!(
                entries
                    .iter()
                    .map(|e| (
                        e.token_id.as_str(),
                        e.quantity.as_str(),
                        e.collection.as_str()
                    ))
                    .collect::<Vec<_>>(),
                expected
            );
            assert!(entries.iter().all(|e| e.standard == standard
                && e.to == "0x000000000000000000000000000000000000dead"
                && e.timestamp > 0));
        }
    }

    /// A fungible transfer list never carries an NFT's row as an amount, and
    /// a tracked token's row is kept when the explorer leaves its decimals
    /// out: the tracked token's own decimals scale it. Rows carry no log
    /// index, as Blockscout's and Routescan's did on 2026-11-26.
    #[tokio::test]
    async fn fungible_rows_are_raw_amounts_of_fungible_tokens() {
        let row = |token_id: Option<&str>, decimals: &str| {
            let mut row = json!({"blockNumber": "1", "timeStamp": "1700000000", "hash": "0xh",
                "from": "0xA", "to": "0xB", "contractAddress": "0xC", "tokenName": "T",
                "tokenSymbol": "T", "tokenDecimal": decimals, "value": "1000"});
            if let Some(id) = token_id {
                row["tokenID"] = json!(id);
            }
            row
        };
        let server = MockServer::start().await;
        Mock::given(query_param("action", "tokentx"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "1", "message": "OK",
                "result": [row(None, "6"), row(Some("7"), ""), row(None, "")]})))
            .mount(&server)
            .await;
        let (entries, full) = BlockscoutClient::new()
            .fetch_token_transfers("0xa", &server.uri(), 1, 3)
            .await
            .unwrap();
        // The page was full: an NFT row on it still counts towards that.
        assert!(full);
        assert_eq!(entries.len(), 2);
        assert!(
            entries
                .iter()
                .all(|e| e.amount_raw == "1000" && e.contract == "0xc")
        );
    }
}

#[cfg(test)]
mod approval_logs {
    use super::{
        APPROVAL_FOR_ALL_TOPIC, APPROVAL_TOPIC, Approval, ApprovalKind, BlockscoutClient,
        PERMIT2_APPROVAL_TOPIC, PERMIT2_PERMIT_TOPIC,
    };
    use serde_json::json;
    use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

    const PERMIT2: &str = "0x000000000022d473030f116ddee9f6b43ac78ba3";

    fn topic(hex: &str) -> String {
        format!("0x{hex:0>64}")
    }

    /// An explorer holding `rows`, which it answers in their order from the
    /// asked block on, whichever contract logged them.
    async fn explorer(rows: Vec<serde_json::Value>) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(move |request: &Request| {
                let query: std::collections::HashMap<String, String> =
                    request.url.query_pairs().into_owned().collect();
                let limit = query
                    .get("offset")
                    .and_then(|offset| offset.parse().ok())
                    .unwrap_or(100);
                let from: u64 = query["fromBlock"].parse().unwrap();
                let answer: Vec<_> = rows
                    .iter()
                    .filter(|row| {
                        let block = row["blockNumber"]
                            .as_str()
                            .unwrap()
                            .trim_start_matches("0x");
                        row["topics"][0] == query["topic0"].as_str()
                            && u64::from_str_radix(block, 16).unwrap() >= from
                    })
                    .take(limit)
                    .cloned()
                    .collect();
                ResponseTemplate::new(200)
                    .set_body_json(json!({"status": "1", "message": "OK", "result": answer}))
            })
            .mount(&server)
            .await;
        server
    }

    /// `count` ERC-20 approvals `owner` logged, one block each, oldest first.
    fn approvals(owner: &str, count: u64) -> Vec<serde_json::Value> {
        (0..count)
            .map(|index| {
                json!({"address": format!("0x{index:040x}"), "blockNumber": format!("0x{:x}", 100 + index),
                    "logIndex": "0x0", "transactionHash": format!("0x{index:064x}"),
                    "topics": [APPROVAL_TOPIC, topic(&owner[2..]), topic("22")]})
            })
            .collect()
    }

    /// An operator's grant is its collection's, one that indexes a token id
    /// is that NFT's alone, and an allowance kept in Permit2 is the token's it
    /// names, whether its owner set it or signed it. The same events from a
    /// contract that is not Permit2 are no approval. An NFT has the approval
    /// logged last, and none once that is to the zero address.
    #[tokio::test]
    async fn each_event_is_read_as_the_approval_it_grants() {
        let owner = format!("0x{}", "11".repeat(20));
        let [token, spender] = ["22", "33"].map(|byte| byte.repeat(20));
        let log = |index: u64, address: &str, event: &str, indexed: &[&str]| {
            let mut topics = vec![event.to_string(), topic(&owner[2..])];
            topics.extend(indexed.iter().map(|argument| topic(argument)));
            json!({"address": address, "blockNumber": "0x64", "logIndex": format!("0x{index:x}"),
                "transactionHash": topic("1"), "topics": topics})
        };
        let collection = format!("0x{}", "44".repeat(20));
        // 2^160 + 7: wider than an address.
        let wide_id = format!("1{:040x}", 7);
        let nft = |id: &str| ApprovalKind::Nft {
            token_id: id.into(),
        };
        let server = explorer(vec![
            log(1, PERMIT2, PERMIT2_APPROVAL_TOPIC, &[&token, &spender]),
            log(2, PERMIT2, PERMIT2_PERMIT_TOPIC, &[&token, "55"]),
            log(3, PERMIT2, PERMIT2_PERMIT_TOPIC, &[&token, &spender]),
            log(4, &collection, PERMIT2_PERMIT_TOPIC, &[&token, "66"]),
            log(5, &collection, APPROVAL_FOR_ALL_TOPIC, &[&spender]),
            log(6, &collection, APPROVAL_TOPIC, &[&spender, &wide_id]),
            log(7, &collection, APPROVAL_TOPIC, &["66", "8"]),
            log(8, &collection, APPROVAL_TOPIC, &["0", "8"]),
            log(9, &collection, APPROVAL_TOPIC, &["66", "9"]),
            log(10, &collection, APPROVAL_TOPIC, &[&spender, "9"]),
        ])
        .await;
        let logs = BlockscoutClient::new()
            .fetch_approval_logs(&owner, PERMIT2, &server.uri())
            .await
            .unwrap();
        let approval = |kind, token: &str, spender: &str| Approval {
            kind,
            token: token.into(),
            spender: spender.into(),
        };
        let (token, spender) = (format!("0x{token}"), format!("0x{spender}"));
        assert_eq!(
            logs.approvals,
            [
                approval(ApprovalKind::Permit2, &token, &spender),
                approval(ApprovalKind::Permit2, &token, &format!("0x{:0>40}", "55")),
                approval(ApprovalKind::Operator, &collection, &spender),
                approval(
                    nft("1461501637330902918203684832716283019655932542983"),
                    &collection,
                    &spender
                ),
                approval(nft("9"), &collection, &spender),
            ]
        );
        assert!(logs.complete);
    }

    /// A wallet that logged more approvals of single NFTs than are read gives
    /// its latest ones and says there are more; its allowances are all there.
    #[tokio::test]
    async fn only_the_latest_approvals_of_single_nfts_are_given() {
        let owner = format!("0x{}", "11".repeat(20));
        let mut rows = approvals(&owner, 250);
        for (index, row) in rows.iter_mut().enumerate().skip(1) {
            let id = topic(&format!("{index:x}"));
            row["topics"].as_array_mut().unwrap().push(json!(id));
        }
        let logs = BlockscoutClient::new()
            .fetch_approval_logs(&owner, PERMIT2, &explorer(rows).await.uri())
            .await
            .unwrap();
        assert!(!logs.complete);
        let ids: Vec<u32> = logs
            .approvals
            .iter()
            .map(|approval| match &approval.kind {
                ApprovalKind::Nft { token_id } => token_id.parse().unwrap(),
                _ => 0,
            })
            .collect();
        let expected: Vec<u32> = std::iter::once(0).chain(150..250).collect();
        assert_eq!(ids, expected);
    }

    /// The next page is read from the last block of a full one, which leads
    /// to the rest only when the page came oldest first: newest first, the
    /// scan says it stopped short.
    #[tokio::test]
    async fn a_full_page_leads_on_only_when_it_is_oldest_first() {
        let owner = format!("0x{}", "11".repeat(20));
        let oldest_first = approvals(&owner, 1500);
        let mut newest_first = oldest_first.clone();
        newest_first.reverse();
        // The first page ends past a row it has not shown, which a read from
        // its last block on would pass over.
        let mut unordered = oldest_first.clone();
        unordered.swap(0, 1);
        let late = unordered.remove(500);
        unordered.push(late);
        for (rows, complete) in [
            (oldest_first, true),
            (newest_first, false),
            (unordered, false),
        ] {
            let logs = BlockscoutClient::new()
                .fetch_approval_logs(&owner, PERMIT2, &explorer(rows).await.uri())
                .await
                .unwrap();
            assert_eq!(logs.complete, complete);
            assert_eq!(logs.approvals.len(), if complete { 1500 } else { 1000 });
        }
    }

    /// An owner with more approvals than an explorer answers by default gets
    /// them all. (Routescan answers 100 rows unless asked for an `offset`;
    /// the scan asked for none and read a page of 100 as the whole list.)
    #[tokio::test]
    async fn the_scan_asks_for_its_page_size() {
        let owner = format!("0x{}", "11".repeat(20));
        let server = explorer(approvals(&owner, 150)).await;
        let logs = BlockscoutClient::new()
            .fetch_approval_logs(&owner, PERMIT2, &server.uri())
            .await
            .unwrap();
        assert_eq!(logs.approvals.len(), 150);
        assert!(logs.complete);
    }
}

#[cfg(test)]
mod explorer_dialects {
    use super::*;
    use crate::registry::NftStandard;
    use serde_json::json;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

    const ZKSYNC: &str = "https://block-explorer-api.mainnet.zksync.io/api";
    const CONFLUXSCAN: &str = "https://chainscan.0g.ai/open/api";

    #[test]
    fn each_explorer_is_asked_only_what_it_serves() {
        assert!(serves_nft_transfers(ZKSYNC, NftStandard::Erc721));
        assert!(!serves_nft_transfers(ZKSYNC, NftStandard::Erc1155));
        assert!(serves_nft_transfers(CONFLUXSCAN, NftStandard::Erc1155));
        assert!(serves_nft_transfers(
            "https://eth.blockscout.com",
            NftStandard::Erc1155
        ));
        for base in [ZKSYNC, CONFLUXSCAN, "https://x.test/evm/1/etherscan"] {
            assert!(!serves_nft_inventory(base), "{base}");
        }
        assert!(!serves_approval_logs(ZKSYNC));
        assert!(!serves_approval_logs(CONFLUXSCAN));
        assert!(serves_approval_logs("https://x.test/evm/1/etherscan"));
        assert!(serves_nft_inventory("https://eth.blockscout.com/"));
        // A page is what the shortest of the explorers answers.
        let both = [ZKSYNC, CONFLUXSCAN].map(str::to_string);
        assert_eq!(page_rows(&both, 500), 100);
        assert_eq!(page_rows(&both[..1], 501), 500);
        assert_eq!(page_rows(&both, 20), 20);
    }

    /// Rows as `chainscan.0g.ai` writes them.
    #[tokio::test]
    async fn hex_gas_and_a_plain_timestamp_are_read() {
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "1", "message": "OK", "result": [{
                    "blockNumber": "53923481", "timestamp": "1798257553", "hash": "0xee",
                    "from": "0xaa", "to": "0xbb", "value": "5", "gas": "0xc077",
                    "gasPrice": "3880000007", "gasUsed": "0xb47a", "isError": "0",
                    "txreceipt_status": "1"
                }]
            })))
            .mount(&server)
            .await;
        let rows = BlockscoutClient::new()
            .fetch_history("0xBB", &format!("{}/open/api", server.uri()), 1, 20)
            .await
            .unwrap();
        assert_eq!(rows[0].timestamp, 1_798_257_553);
        assert_eq!(rows[0].fee_wei, (3_880_000_007u128 * 0xb47a).to_string());
        assert!(rows[0].is_incoming);
    }

    /// ConfluxScan answers 100 rows at most, so a hundred may not be all.
    #[tokio::test]
    async fn a_list_that_may_go_on_is_refused() {
        for (tokens, whole) in [(99, true), (100, false)] {
            let server = MockServer::start().await;
            let rows: Vec<_> = (0..tokens)
                .map(|index| {
                    json!({"TokenAddress": format!("0x{index:040x}"),
                        "TokenQuantity": "1", "TokenDivisor": "18"})
                })
                .collect();
            Mock::given(any())
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"status": "1", "message": "OK", "result": rows})),
                )
                .mount(&server)
                .await;
            let list = BlockscoutClient::new()
                .fetch_token_holdings("0xabc", &format!("{}/open/api", server.uri()))
                .await;
            assert_eq!(list.is_ok(), whole, "{tokens}");
        }
    }
}

#[cfg(test)]
mod routescan_holdings {
    use super::{ApiError, BlockscoutClient, TokenList};
    use serde_json::json;
    use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

    /// What is read of a wallet holding `tokens` tokens and one NFT from an
    /// explorer that answers the page asked for, and after its first answer
    /// lists token 500 no more.
    async fn read(tokens: usize) -> Result<TokenList, ApiError> {
        let answered = std::sync::atomic::AtomicBool::new(false);
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(move |request: &Request| {
                let query: std::collections::HashMap<String, String> =
                    request.url.query_pairs().into_owned().collect();
                let [page, offset]: [usize; 2] =
                    ["page", "offset"].map(|key| query[key].parse().unwrap());
                let later = answered.swap(true, std::sync::atomic::Ordering::SeqCst);
                let rows: Vec<_> = (0..=tokens)
                    .filter(|index| !later || *index != 500)
                    .skip((page - 1) * offset)
                    .take(offset)
                    .map(|index| {
                        let kind = if index == 0 { "ERC-721" } else { "ERC-20" };
                        json!({"TokenAddress": format!("0x{index:040x}"), "TokenQuantity": "1",
                            "TokenDivisor": "6", "type": kind})
                    })
                    .collect();
                ResponseTemplate::new(200)
                    .set_body_json(json!({"status": "1", "message": "OK", "result": rows}))
            })
            .mount(&server)
            .await;
        BlockscoutClient::new()
            .fetch_token_holdings("0xabc", &format!("{}/etherscan", server.uri()))
            .await
    }

    /// Every token is read in one answer. In two, one that drops out in
    /// between would move another onto the page already read, unseen.
    #[tokio::test]
    async fn a_token_that_drops_out_hides_no_other() {
        let held = read(1200).await.unwrap().held;
        assert_eq!(held.len(), 1200);
    }

    /// A list as long as the explorer's window may go on past it, an NFT's row
    /// among those counted.
    #[tokio::test]
    async fn a_list_that_fills_the_window_is_refused() {
        assert_eq!(read(9_998).await.unwrap().held.len(), 9_998);
        assert!(read(9_999).await.is_err());
    }
}
