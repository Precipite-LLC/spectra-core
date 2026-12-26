//! The Substrate JSON-RPC adapter, for every Substrate network alike
//! (`Chain::is_substrate`): the `System.Account` balance, what signing needs,
//! and extrinsic submission. A node keeps no account history, and no keyless
//! indexer is configured.

use crate::api::error::{ApiError, OrDecode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::endpoint::EndpointApi;
use crate::api::http::HttpClient;
use crate::api::json_rpc::decode_hex;
use crate::registry::Chain;

pub mod assets;
mod metadata;
pub mod multisig;
pub mod pools;
pub use metadata::{AssetTransferCall, PoolCalls, SubstrateExtension, SubstrateRuntime};
use metadata::{account_id, number, u32_number};

const SYSTEM_EVENTS_KEY: &str =
    "0x26aa394eea5630e07c48ae0c9558cef780d41e5e16056765bc8461851072c9d7";

#[derive(Debug)]
pub struct SubstrateContext {
    pub runtime: SubstrateRuntime,
    /// The best block, whose state the context was read at.
    pub block_hash: String,
    /// Its number: the next block, which a transaction submitted now goes
    /// into, is the one after it.
    pub best_number: u64,
    /// The finalized head, a transaction's birth block: no fork can drop it.
    pub finalized_hash: String,
    pub finalized_number: u64,
}

/// A runtime at one block of one node: what a transaction needs of it, and
/// its metadata, which every call is laid out by and every storage item at
/// that block is read by. An operation pins one and passes
/// it on, so its metadata is fetched and decoded once.
pub struct PinnedRuntime {
    pub context: SubstrateContext,
    metadata: metadata::Metadata,
}

/// A finalized block that holds an extrinsic asked about.
struct ExtrinsicBlock {
    /// The extrinsic's index in the block.
    index: u32,
    number: u64,
    hash: String,
    /// The block's parent, whose state holds the runtime that executed the
    /// block, one that installs a runtime upgrade included.
    parent: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct SubstrateFinalizedOutcome {
    pub succeeded: bool,
    pub block_number: u64,
}

/// `twox128("System") ++ twox128("Account")`: the storage prefix of every
/// account record, fixed by the pallet and item names.
const SYSTEM_ACCOUNT_PREFIX: [u8; 32] = [
    0x26, 0xaa, 0x39, 0x4e, 0xea, 0x56, 0x30, 0xe0, 0x7c, 0x48, 0xae, 0x0c, 0x95, 0x58, 0xce, 0xf7,
    0xb9, 0x9d, 0x88, 0x0e, 0xc6, 0x81, 0x79, 0x9c, 0x0c, 0xf3, 0x0e, 0x88, 0x86, 0x37, 0x1d, 0xa9,
];

/// An account's `AccountData`, in the chain's smallest unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubstrateBalance {
    pub free: u128,
    pub reserved: u128,
    pub frozen: u128,
}

impl SubstrateBalance {
    /// The balance in a `System.Account` record, as its runtime's types read
    /// it.
    fn read(record: &Value) -> Result<Self, ApiError> {
        let data = &record["data"];
        Ok(Self {
            free: number(&data["free"])?,
            reserved: number(&data["reserved"])?,
            frozen: number(&data["frozen"])?,
        })
    }

    /// What the account can move: `free` less the part `frozen` holds beyond
    /// what is already reserved. Staked funds are frozen, so they are not in it.
    pub fn transferable(self) -> u128 {
        self.free
            .saturating_sub(self.frozen.saturating_sub(self.reserved))
    }

    /// `Balances::reducible_balance(Preserve, Polite)`: retain the larger
    /// of the existential deposit and the freeze not covered by reserves.
    pub fn keep_alive_spendable(self, existential_deposit: u128) -> u128 {
        self.free
            .saturating_sub(existential_deposit.max(self.frozen.saturating_sub(self.reserved)))
    }
}

/// `System.Account`'s key for `account`: the prefix, `blake2_128(account)`,
/// then the account itself (`Blake2_128Concat`).
fn system_account_key(account: &[u8; 32]) -> String {
    let mut key = SYSTEM_ACCOUNT_PREFIX.to_vec();
    key.extend_from_slice(&crate::derivation::primitives::blake2b::<16>(&[account]));
    key.extend_from_slice(account);
    format!("0x{}", hex::encode(key))
}

/// The nonce an `AccountInfo` starts with: four `u32` counters, three
/// balances of `balance_bytes` each and a `u128` of flags, and any other
/// length is refused. A status read, which has no metadata, takes it from
/// its place instead of downloading the metadata for one number.
fn account_nonce(record: &[u8], balance_bytes: usize) -> Result<u32, ApiError> {
    record
        .first_chunk::<4>()
        .filter(|_| record.len() == 16 + 3 * balance_bytes + 16)
        .map(|nonce| u32::from_le_bytes(*nonce))
        .ok_or_else(|| {
            ApiError::Decode(format!(
                "Substrate account record is {} bytes, not the expected layout",
                record.len()
            ))
        })
}

pub struct SubstrateClient {
    pub(crate) rpc_endpoints: std::sync::Arc<Vec<String>>,
    pub(crate) client: std::sync::Arc<HttpClient>,
}

impl SubstrateClient {
    pub fn new(rpc_endpoints: std::sync::Arc<Vec<String>>) -> Self {
        Self {
            rpc_endpoints,
            client: HttpClient::shared(),
        }
    }

    pub(crate) async fn rpc_call(&self, method: &str, params: Value) -> Result<Value, ApiError> {
        crate::api::json_rpc::call(
            EndpointApi::SubstrateJsonRpc,
            &self.client,
            &self.rpc_endpoints,
            method,
            params,
        )
        .await
    }

    pub async fn fetch_nonce(&self, address: &str) -> Result<u32, ApiError> {
        let result = self
            .rpc_call("system_accountNextIndex", json!([address]))
            .await?;
        let value = result
            .as_u64()
            .or_decode("system_accountNextIndex: expected number")?;
        u32::try_from(value).map_err(ApiError::decode)
    }

    /// Submit a signed extrinsic, fresh or saved for rebroadcast.
    pub async fn submit_extrinsic_hex(&self, hex: &str) -> Result<String, ApiError> {
        let result = self
            .rpc_call("author_submitExtrinsic", json!([hex]))
            .await?;
        let txid = decode_hash(&result)?;
        let expected = blake2_hash(&decode_hex(hex)?);
        if txid != expected {
            return Err(ApiError::Decode(
                "Node returned a different extrinsic hash".into(),
            ));
        }
        Ok(txid)
    }

    pub async fn verify_substrate_genesis(&self, chain: Chain) -> Result<String, ApiError> {
        let expected = chain
            .substrate_genesis_hash()
            .or_decode("Missing Substrate network identity")?;
        let actual = decode_hash(&self.rpc_call("chain_getBlockHash", json!([0])).await?)?;
        if actual != expected {
            return Err(ApiError::wrong_network(
                "Endpoint is on the wrong Substrate network",
            ));
        }
        Ok(actual)
    }

    /// The runtime at the best block of a node verified to be `chain`'s, and
    /// the metadata it was read from. Call on a single endpoint, so that the
    /// metadata, storage and quote share one network and one explicitly
    /// pinned state, even while a runtime upgrades. A node whose runtime
    /// version is not the one the metadata names is refused: the name and
    /// version go into the metadata hash and are signed.
    pub async fn pinned_runtime(&self, chain: Chain) -> Result<PinnedRuntime, ApiError> {
        let genesis_hash = self.verify_substrate_genesis(chain).await?;
        let block_hash = decode_hash(&self.rpc_call("chain_getBlockHash", json!([])).await?)?;
        let best_number = self.header_number(&block_hash).await?;
        let version = self
            .rpc_call("state_getRuntimeVersion", json!([block_hash]))
            .await?;
        let stated = decode_runtime_version(&version)?;
        let metadata = self.metadata_at(&block_hash).await?;
        let (spec_name, spec_version, transaction_version) = metadata.runtime_version()?;
        if stated != (spec_name.clone(), spec_version, transaction_version) {
            return Err(ApiError::decode(
                "Substrate runtime version does not match its metadata",
            ));
        }
        let (transfer_pallet, transfer_call, existential_deposit, extensions, block_hash_count) =
            metadata.contract(chain)?;
        let metadata_hash = metadata.metadata_hash(chain, &spec_name, spec_version)?;
        let (finalized_hash, finalized_number) = self.finalized_head().await?;
        Ok(PinnedRuntime {
            context: SubstrateContext {
                runtime: SubstrateRuntime {
                    spec_version,
                    transaction_version,
                    genesis_hash,
                    metadata_hash,
                    transfer_pallet,
                    transfer_call,
                    existential_deposit,
                    extensions,
                    block_hash_count,
                },
                block_hash,
                best_number,
                finalized_hash,
                finalized_number,
            },
            metadata,
        })
    }

    /// The runtime's V15 metadata at block `at`, through the runtime API
    /// (`Metadata_metadata_at_version`, its argument the SCALE `u32` 15).
    async fn metadata_at(&self, at: &str) -> Result<metadata::Metadata, ApiError> {
        let value = self
            .rpc_call(
                "state_call",
                json!(["Metadata_metadata_at_version", "0x0f000000", at]),
            )
            .await?;
        metadata::Metadata::decode_versioned(&decode_hex(
            value.as_str().or_decode("Missing runtime metadata")?,
        )?)
    }

    /// The runtime's storage layout at block `at`, for what is only read:
    /// its V15 metadata, or where it serves none that decodes, the newest
    /// other stable version it lists (`Metadata_metadata_versions`), or where
    /// it lists none, what `state_getMetadata` answers.
    async fn layout_at(&self, at: &str) -> Result<metadata::Layout, ApiError> {
        match self.metadata_at(at).await {
            Ok(metadata) => return Ok(metadata.into_layout()),
            Err(error) if error.is_transient() => return Err(error),
            Err(_) => {}
        }
        let call = |function: &'static str, argument: String| async move {
            let value = self
                .rpc_call("state_call", json!([function, argument, at]))
                .await?;
            decode_hex(value.as_str().or_decode("Missing runtime metadata")?)
        };
        let listed = match call("Metadata_metadata_versions", "0x".into()).await {
            Ok(versions) => metadata::decode_versions(&versions)?,
            Err(error) if error.is_transient() => return Err(error),
            Err(_) => Vec::new(),
        };
        if let Some(version) = [16u32, 14].into_iter().find(|v| listed.contains(v)) {
            let argument = format!("0x{}", hex::encode(version.to_le_bytes()));
            let metadata = call("Metadata_metadata_at_version", argument).await?;
            return metadata::Layout::decode_versioned(&metadata);
        }
        let value = self.rpc_call("state_getMetadata", json!([at])).await?;
        metadata::Layout::decode(&decode_hex(
            value.as_str().or_decode("Missing runtime metadata")?,
        )?)
    }

    /// The best block of a node verified to be `chain`'s, and the layout its
    /// storage is read by: what a balance needs, and nothing signing does.
    /// The runtime must lay `System.Account` out as core decodes it.
    async fn pinned_layout(&self, chain: Chain) -> Result<(String, metadata::Layout), ApiError> {
        self.verify_substrate_genesis(chain).await?;
        let block_hash = decode_hash(&self.rpc_call("chain_getBlockHash", json!([])).await?)?;
        let layout = self.layout_at(&block_hash).await?;
        layout.check_account(chain)?;
        Ok((block_hash, layout))
    }

    /// A storage value at block `at`, decoded by the runtime's own type for
    /// it; `None` where the item holds nothing for `key`.
    async fn storage_value(
        &self,
        metadata: &metadata::Layout,
        pallet: &str,
        item: &str,
        key: &[u8],
        at: &str,
    ) -> Result<Option<Value>, ApiError> {
        let key = metadata.storage_key(pallet, item, key)?;
        let raw = self.rpc_call("state_getStorage", json!([key, at])).await?;
        if raw.is_null() {
            return Ok(None);
        }
        Ok(Some(metadata.decode_storage(
            pallet,
            item,
            &decode_hex(raw.as_str().or_decode("Invalid runtime storage")?)?,
        )?))
    }

    /// `account`'s balance at block `at`, read by `layout`, which lays
    /// `System.Account` out as `Layout::check_account` has checked. An
    /// account without a record holds nothing.
    async fn balance_at(
        &self,
        layout: &metadata::Layout,
        account: &[u8; 32],
        at: &str,
    ) -> Result<SubstrateBalance, ApiError> {
        match self
            .storage_value(layout, "System", "Account", account, at)
            .await?
        {
            Some(record) => SubstrateBalance::read(&record),
            None => Ok(SubstrateBalance {
                free: 0,
                reserved: 0,
                frozen: 0,
            }),
        }
    }

    /// `account`'s balance at the block `pinned` is of.
    pub async fn pinned_balance(
        &self,
        pinned: &PinnedRuntime,
        account: &[u8; 32],
    ) -> Result<SubstrateBalance, ApiError> {
        self.balance_at(&pinned.metadata, account, &pinned.context.block_hash)
            .await
    }

    /// A verified runtime and storage snapshot from one concrete network.
    pub async fn fetch_balance(
        &self,
        chain: Chain,
        account: &[u8; 32],
    ) -> Result<SubstrateBalance, ApiError> {
        crate::api::http::race(&self.rpc_endpoints, |endpoint| async move {
            let node = Self::new(std::sync::Arc::new(vec![endpoint]));
            let (block_hash, layout) = node.pinned_layout(chain).await?;
            node.balance_at(&layout, account, &block_hash).await
        })
        .await
    }

    /// [`Self::fetch_balance`] with the runtime's existential deposit, both
    /// from the same state.
    pub async fn fetch_balance_and_deposit(
        &self,
        chain: Chain,
        account: &[u8; 32],
    ) -> Result<(SubstrateBalance, u128), ApiError> {
        crate::api::http::race(&self.rpc_endpoints, |endpoint| async move {
            let node = Self::new(std::sync::Arc::new(vec![endpoint]));
            let (block_hash, layout) = node.pinned_layout(chain).await?;
            Ok((
                node.balance_at(&layout, account, &block_hash).await?,
                layout.existential_deposit(chain)?,
            ))
        })
        .await
    }

    pub async fn query_fee(&self, extrinsic: &[u8], block_hash: &str) -> Result<u128, ApiError> {
        let value = self
            .rpc_call(
                "payment_queryInfo",
                json!([format!("0x{}", hex::encode(extrinsic)), block_hash]),
            )
            .await?;
        let fee = value["partialFee"]
            .as_str()
            .or_decode("Missing Asset Hub fee quote")?
            .parse::<u128>()
            .map_err(ApiError::decode)?;
        if fee == 0 {
            return Err(ApiError::Decode("Invalid zero Substrate fee quote".into()));
        }
        Ok(fee)
    }

    pub async fn finalized_head(&self) -> Result<(String, u64), ApiError> {
        let hash = decode_hash(&self.rpc_call("chain_getFinalizedHead", json!([])).await?)?;
        let number = self.header_number(&hash).await?;
        Ok((hash, number))
    }

    /// The number of block `hash`, from its header.
    async fn header_number(&self, hash: &str) -> Result<u64, ApiError> {
        let header = self.rpc_call("chain_getHeader", json!([hash])).await?;
        parse_block_number(&header["number"])
    }

    /// The finalized head's number on `chain`'s network: once it reaches a
    /// mortal transaction's last valid block without it, no block can hold
    /// it.
    pub async fn finalized_number(&self, chain: Chain) -> Result<u64, ApiError> {
        self.verify_substrate_genesis(chain).await?;
        Ok(self.finalized_head().await?.1)
    }

    /// The nonce `account` holds after finalized block `number` on `chain`'s
    /// network: how many transactions it has sent by then. `None` where the
    /// block holds no record of the account. An error where this node has
    /// not finalized `number`, whose hash it could still replace.
    pub async fn finalized_nonce_at(
        &self,
        chain: Chain,
        account: &[u8; 32],
        number: u64,
    ) -> Result<Option<u32>, ApiError> {
        self.verify_finalized(chain, number).await?;
        self.nonce_at(chain, account, number).await
    }

    /// Refuse a node that is not on `chain`'s network, or has not finalized
    /// block `number`, whose hash it could still replace.
    async fn verify_finalized(&self, chain: Chain, number: u64) -> Result<(), ApiError> {
        self.verify_substrate_genesis(chain).await?;
        if self.finalized_head().await?.1 < number {
            return Err(ApiError::rejected(
                "Substrate node has not finalized the block asked about",
            ));
        }
        Ok(())
    }

    /// What became of the transaction `transaction_hash`, which `account`
    /// signed with `nonce` on `chain`'s network and only the blocks after
    /// `after` and through `last` can hold. `None` where none of them does:
    /// the account's nonce is unused at `last`, or the block that used it
    /// holds another transaction in its place. An error where this node has
    /// not finalized `last`, or its state does not say.
    pub(crate) async fn finalized_nonce_outcome(
        &self,
        chain: Chain,
        transaction_hash: &str,
        account: &[u8; 32],
        nonce: u32,
        after: u64,
        last: u64,
    ) -> Result<Option<SubstrateFinalizedOutcome>, ApiError> {
        self.verify_finalized(chain, last).await?;
        let unused = |held: Option<u32>| held.is_some_and(|held| held <= nonce);
        let mut held = self.nonce_at(chain, account, last).await?;
        if unused(held) {
            return Ok(None);
        }
        if !unused(self.nonce_at(chain, account, after).await?) {
            return Err(ApiError::rejected(
                "Substrate history does not hold the nonce's use",
            ));
        }
        let (mut before, mut by) = (after, last);
        while before + 1 < by {
            let middle = before + (by - before) / 2;
            let there = self.nonce_at(chain, account, middle).await?;
            if unused(there) {
                before = middle;
            } else {
                (by, held) = (middle, there);
            }
        }
        let (outcome, _) = self
            .finalized_outcome(chain, transaction_hash, before, 1)
            .await?;
        // A record that is gone says that the account was removed, not that
        // its nonce was used.
        if outcome.is_none() && held.is_none() {
            return Err(ApiError::rejected(
                "Substrate account was removed before it used the nonce",
            ));
        }
        Ok(outcome)
    }

    /// [`Self::finalized_nonce_at`], of a block known to be final.
    async fn nonce_at(
        &self,
        chain: Chain,
        account: &[u8; 32],
        number: u64,
    ) -> Result<Option<u32>, ApiError> {
        let hash = decode_hash(&self.rpc_call("chain_getBlockHash", json!([number])).await?)?;
        if self.header_number(&hash).await? != number {
            return Err(ApiError::decode(
                "Finalized block number does not match request",
            ));
        }
        match self
            .rpc_call(
                "state_getStorage",
                json!([system_account_key(account), hash]),
            )
            .await?
        {
            Value::Null => Ok(None),
            Value::String(record) => account_nonce(
                &decode_hex(&record)?,
                chain
                    .substrate_balance_bytes()
                    .or_decode("Unsupported Substrate balance layout")?,
            )
            .map(Some),
            _ => Err(ApiError::Decode("Invalid System.Account storage".into())),
        }
    }

    /// What became of `transaction_hash`, looked for in the finalized blocks
    /// after `after`, at most `limit` of them; and the last block read, safe
    /// to resume after.
    pub async fn finalized_outcome(
        &self,
        chain: Chain,
        transaction_hash: &str,
        after: u64,
        limit: u64,
    ) -> Result<(Option<SubstrateFinalizedOutcome>, u64), ApiError> {
        let (block, through) = self
            .finalized_extrinsic(chain, transaction_hash, after, limit)
            .await?;
        let Some(block) = block else {
            return Ok((None, through));
        };
        let layout = self.layout_at(&block.parent).await?;
        let succeeded = layout.dispatch_outcome(&self.events_in(&block).await?, block.index)?;
        Ok((
            Some(SubstrateFinalizedOutcome {
                succeeded,
                block_number: block.number,
            }),
            through,
        ))
    }

    /// The block that holds `extrinsic` (its hash) among the finalized ones
    /// after `after`, at most `limit` of them, on `chain`'s network. The
    /// cursor beside it is the last block read, that one where it is found,
    /// and safe to persist: an error never skips an unread block.
    async fn finalized_extrinsic(
        &self,
        chain: Chain,
        extrinsic: &str,
        after: u64,
        limit: u64,
    ) -> Result<(Option<ExtrinsicBlock>, u64), ApiError> {
        self.verify_substrate_genesis(chain).await?;
        let expected = decode_hash(&Value::String(extrinsic.to_string()))?;
        let (_, finalized) = self.finalized_head().await?;
        let end = finalized.min(after.saturating_add(limit));
        if end <= after {
            return Ok((None, after));
        }
        for number in after + 1..=end {
            let hash = decode_hash(&self.rpc_call("chain_getBlockHash", json!([number])).await?)?;
            let block = self.rpc_call("chain_getBlock", json!([hash])).await?;
            if parse_block_number(&block["block"]["header"]["number"])? != number {
                return Err(ApiError::Decode(
                    "Finalized block number does not match request".into(),
                ));
            }
            let extrinsics = block["block"]["extrinsics"]
                .as_array()
                .or_decode("Missing finalized extrinsics")?;
            for (index, held) in extrinsics.iter().enumerate() {
                let bytes = decode_hex(held.as_str().or_decode("Invalid finalized extrinsic")?)?;
                if blake2_hash(&bytes) == expected {
                    let found = ExtrinsicBlock {
                        index: u32::try_from(index).map_err(ApiError::decode)?,
                        number,
                        parent: decode_hash(&block["block"]["header"]["parentHash"])?,
                        hash,
                    };
                    return Ok((Some(found), number));
                }
            }
        }
        Ok((None, end))
    }

    /// `block`'s `System.Events`, undecoded.
    async fn events_in(&self, block: &ExtrinsicBlock) -> Result<Vec<u8>, ApiError> {
        let events = self
            .rpc_call("state_getStorage", json!([SYSTEM_EVENTS_KEY, block.hash]))
            .await?;
        decode_hex(
            events
                .as_str()
                .or_decode("Missing finalized dispatch events")?,
        )
    }
}

/// `specName`, `specVersion` and `transactionVersion`: what the metadata
/// hash and the version extensions commit to.
fn decode_runtime_version(value: &Value) -> Result<(String, u32, u32), ApiError> {
    let number = |field| {
        let value = value[field]
            .as_u64()
            .filter(|v| *v != 0)
            .or_decode("Invalid Substrate runtime version")?;
        u32::try_from(value).map_err(ApiError::decode)
    };
    let name = value["specName"]
        .as_str()
        .filter(|name| !name.is_empty())
        .or_decode("Invalid Substrate runtime version")?;
    Ok((
        name.to_string(),
        number("specVersion")?,
        number("transactionVersion")?,
    ))
}

fn decode_hash(value: &Value) -> Result<String, ApiError> {
    let bytes = decode_hex(
        value
            .as_str()
            .or_decode("Missing Substrate block/transaction hash")?,
    )?;
    if bytes.len() != 32 {
        return Err(ApiError::Decode("Invalid Substrate hash length".into()));
    }
    Ok(format!("0x{}", hex::encode(bytes)))
}

fn parse_block_number(value: &Value) -> Result<u64, ApiError> {
    let text = value
        .as_str()
        .and_then(|s| s.strip_prefix("0x"))
        .or_decode("Invalid Substrate block number")?;
    u64::from_str_radix(text, 16).map_err(ApiError::decode)
}

fn blake2_hash(bytes: &[u8]) -> String {
    format!(
        "0x{}",
        hex::encode(crate::derivation::primitives::blake2b::<32>(&[bytes]))
    )
}

#[cfg(test)]
#[path = "../tests/substrate_json_rpc.rs"]
pub(crate) mod tests;
