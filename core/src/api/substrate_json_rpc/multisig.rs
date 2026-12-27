//! A multisig account's state on one verified node, pinned to one block:
//! the runtime's Multisig pallet, the operation in flight on a call hash, and
//! the account's balance; the weight a call dispatches with, which the
//! approval that executes it caps; and, from a finalized block's events,
//! what that approval came to.
use super::*;
use parity_scale_codec::Encode;

/// Where a runtime's transfer calls sit, by pallet and call index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TransferCalls {
    /// `Balances.transfer_keep_alive`.
    pub coin: (u8, u8),
    /// `Assets.transfer`, on a network whose tokens are its assets.
    pub asset: Option<AssetTransferCall>,
}

impl PinnedRuntime {
    pub fn transfer_calls(&self, chain: Chain) -> Result<TransferCalls, ApiError> {
        let runtime = &self.context.runtime;
        Ok(TransferCalls {
            coin: (runtime.transfer_pallet, runtime.transfer_call),
            asset: chain
                .hosts_tokens()
                .then(|| self.metadata.asset_transfer_call())
                .transpose()?,
        })
    }
}

/// The runtime's Multisig pallet: where its calls sit, and what an
/// operation's first approval reserves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultisigPallet {
    pub index: u8,
    pub as_multi: u8,
    pub approve_as_multi: u8,
    pub cancel_as_multi: u8,
    pub deposit_base: u128,
    pub deposit_factor: u128,
    pub max_signatories: u32,
}

impl MultisigPallet {
    /// What the first approval of an operation reserves from its signer:
    /// `DepositBase + DepositFactor × threshold`.
    pub fn deposit(&self, threshold: u16) -> Option<u128> {
        self.deposit_factor
            .checked_mul(u128::from(threshold))?
            .checked_add(self.deposit_base)
    }
}

/// An operation in flight: where its first approval landed, who reserved
/// its deposit, and the signatories who approved it, sorted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingMultisig {
    pub height: u32,
    pub index: u32,
    pub deposit: u128,
    pub depositor: [u8; 32],
    pub approvals: Vec<[u8; 32]>,
}

impl PendingMultisig {
    /// A `Multisigs` record, as its runtime's types read it.
    pub(super) fn read(record: &Value) -> Result<Self, ApiError> {
        let approvals = record["approvals"]
            .as_array()
            .filter(|approvals| !approvals.is_empty())
            .or_decode("Invalid Multisig.Multisigs storage")?
            .iter()
            .map(account_id)
            .collect::<Result<_, _>>()?;
        Ok(Self {
            height: u32_number(&record["when"]["height"])?,
            index: u32_number(&record["when"]["index"])?,
            deposit: number(&record["deposit"])?,
            depositor: account_id(&record["depositor"])?,
            approvals,
        })
    }
}

/// A multisig account's operation and balance at the block `pinned` is of.
pub struct MultisigSnapshot {
    pub pinned: PinnedRuntime,
    pub pallet: MultisigPallet,
    pub pending: Option<PendingMultisig>,
    pub balance: SubstrateBalance,
}

/// What an approval that was to execute an operation came to, as its
/// block's events tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalOutcome {
    /// The approval failed: nothing it did stands.
    Failed,
    /// It was recorded, and executed nothing.
    Approved,
    /// The operation ended and its call was dispatched: `true` if the call
    /// succeeded (`MultisigExecuted.result` is `Ok`).
    Executed(bool),
}

impl SubstrateClient {
    /// `account`'s operation on `call_hash` and its balance, at the block
    /// `pinned` is of.
    pub async fn multisig_snapshot(
        &self,
        pinned: PinnedRuntime,
        chain: Chain,
        account: &[u8; 32],
        call_hash: &[u8; 32],
    ) -> Result<MultisigSnapshot, ApiError> {
        let pallet = pinned.metadata.multisig_pallet(chain)?;
        let pending = self
            .storage_value(
                &pinned.metadata,
                "Multisig",
                "Multisigs",
                &(account, call_hash).encode(),
                &pinned.context.block_hash,
            )
            .await?
            .as_ref()
            .map(PendingMultisig::read)
            .transpose()?;
        let balance = self.pinned_balance(&pinned, account).await?;
        Ok(MultisigSnapshot {
            pinned,
            pallet,
            pending,
            balance,
        })
    }

    /// The weight `extrinsic`'s call dispatches with, as
    /// `payment_queryInfo` reports it: `ref_time` and `proof_size`.
    pub async fn query_weight(
        &self,
        extrinsic: &[u8],
        block_hash: &str,
    ) -> Result<(u64, u64), ApiError> {
        let value = self
            .rpc_call(
                "payment_queryInfo",
                json!([format!("0x{}", hex::encode(extrinsic)), block_hash]),
            )
            .await?;
        let part = |camel: &str, snake: &str| {
            let field = &value["weight"][camel];
            let field = if field.is_null() {
                &value["weight"][snake]
            } else {
                field
            };
            field
                .as_u64()
                .or_else(|| field.as_str().and_then(|text| text.parse().ok()))
                .or_decode("Missing Substrate call weight")
        };
        Ok((
            part("refTime", "ref_time")?,
            part("proofSize", "proof_size")?,
        ))
    }

    /// What became of `extrinsic` (its hash), an approval by `approving` of
    /// `account`'s operation on `call_hash`: looked for in the finalized
    /// blocks after `after`, at most `limit` of them, and read from its
    /// block's `System.Events` under the runtime that executed the block.
    /// `None` while no block scanned holds it; the second value is the last
    /// block scanned, safe to resume after. `held`'s metadata reads the
    /// events where the block ran the runtime `held` pins, on this node.
    #[allow(clippy::too_many_arguments)]
    pub async fn approval_outcome(
        &self,
        held: Option<&PinnedRuntime>,
        chain: Chain,
        extrinsic: &str,
        account: &[u8; 32],
        call_hash: &[u8; 32],
        approving: &[u8; 32],
        after: u64,
        limit: u64,
    ) -> Result<(Option<ApprovalOutcome>, u64), ApiError> {
        let (block, through) = self
            .finalized_extrinsic(chain, extrinsic, after, limit)
            .await?;
        let Some(block) = block else {
            return Ok((None, through));
        };
        let fetched;
        let layout = match held {
            Some(pinned) if self.runs_at(pinned, &block.parent).await? => &*pinned.metadata,
            _ => {
                fetched = self.layout_at(&block.parent).await?;
                &fetched
            }
        };
        let outcome = layout.approval_outcome(
            &self.events_in(&block).await?,
            block.index,
            account,
            call_hash,
            approving,
        )?;
        Ok((Some(outcome), through))
    }

    /// Whether the runtime `pinned` is of is the one of the state at block
    /// `at`, whose metadata is then the same.
    async fn runs_at(&self, pinned: &PinnedRuntime, at: &str) -> Result<bool, ApiError> {
        let version = self
            .rpc_call("state_getRuntimeVersion", json!([at]))
            .await?;
        Ok(decode_runtime_version(&version)? == pinned.metadata.runtime_version()?)
    }
}
