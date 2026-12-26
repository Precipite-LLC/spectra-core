//! Substrate transfers — the network's coin, and on Asset Hub an `Assets`
//! pallet asset — bound to a validated runtime contract.

use crate::api::substrate_json_rpc::assets::{AssetAccountStatus, AssetStatus, AssetTransferState};
use crate::api::substrate_json_rpc::{
    AssetTransferCall, PinnedRuntime, SubstrateClient, SubstrateContext, SubstrateExtension,
    SubstrateRuntime,
};
use crate::derivation::polkadot::decode_ss58;
use crate::registry::Chain;
use crate::send::error::SendError;
use parity_scale_codec::{Compact, Encode};
use serde::{Deserialize, Serialize};

/// How many blocks a transaction's era lasts from its birth block, the
/// finalized head it is built at, where the runtime keeps that many block
/// hashes. Its life covers the review, signing and broadcast, so it is
/// counted on the fastest network: Asset Hub's blocks come about every two
/// seconds, which makes this about seventeen minutes less finality's lag
/// there, about fifty minutes on Astar's six-second blocks and an hour
/// and three-quarters on Bittensor's twelve-second ones. Every supported
/// runtime keeps more hashes (`System::BlockHashCount`: 4,096 on the Asset
/// Hubs and Astar, 2,400 on Bittensor).
pub(crate) const ERA_PERIOD: u64 = 512;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreparedSubstrateTransaction {
    pub runtime: SubstrateRuntime,
    pub sender: [u8; 32],
    /// Exact metadata-encoded call, shared by transfers and staking.
    pub call_data: Vec<u8>,
    pub nonce: u32,
    /// What leaves the account of the network's coin, beside the fee.
    #[serde(with = "crate::amount::units_u128")]
    pub amount: u128,
    /// The asset an `Assets.transfer` moves, checked again before signing.
    pub asset: Option<PreparedAssetTransfer>,
    #[serde(with = "crate::amount::units_u128")]
    pub fee: u128,
    /// The finalized head the transaction was built at: its era's birth
    /// block, whose hash it signs. No block up to it holds the
    /// transaction, so polling starts after it, then persists progress.
    pub finalized_number: u64,
    pub finalized_hash: [u8; 32],
    /// How many blocks its era lasts from `finalized_number`.
    pub era_period: u64,
}

/// An `Assets.transfer`: which asset, to whom, how much of it, and the
/// decimals the amount was reviewed at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedAssetTransfer {
    pub id: u32,
    pub recipient: [u8; 32],
    #[serde(with = "crate::amount::units_u128")]
    pub amount: u128,
    pub decimals: u8,
}

impl PreparedSubstrateTransaction {
    /// `call_data` from `sender` at `nonce`, under `context`'s runtime and
    /// born at its finalized head, its era `ERA_PERIOD` long or the longest
    /// power of two the runtime's `BlockHashCount` covers. Its fee is quoted
    /// once the transaction is whole.
    pub(crate) fn new(
        context: &SubstrateContext,
        sender: [u8; 32],
        call_data: Vec<u8>,
        nonce: u32,
        amount: u128,
        asset: Option<PreparedAssetTransfer>,
    ) -> Result<Self, SendError> {
        let kept = 1u64 << context.runtime.block_hash_count.max(1).ilog2();
        let prepared = Self {
            runtime: context.runtime.clone(),
            sender,
            call_data,
            nonce,
            amount,
            asset,
            fee: 0,
            finalized_number: context.finalized_number,
            finalized_hash: decode_hash_hex(&context.finalized_hash)?,
            era_period: ERA_PERIOD.min(kept),
        };
        prepared.era()?;
        // Finality stalled for a whole era: no block the node builds next
        // could hold a transaction born at its finalized head.
        if !prepared.includable_after(context.best_number) {
            return Err(SendError::invalid(
                "Substrate finality has stalled; try again later",
            ));
        }
        Ok(prepared)
    }

    /// Its era, born at `finalized_number`: a period the encoding holds as
    /// it is, within the block hashes the runtime keeps, and a phase it
    /// holds unrounded, so the block the runtime counts the era from is the
    /// one whose hash is signed.
    fn era(&self) -> Result<MortalEra, SendError> {
        let era = MortalEra::new(self.era_period, self.finalized_number);
        if era.period != self.era_period
            || era.period > u64::from(self.runtime.block_hash_count)
            || era.birth(self.finalized_number) != self.finalized_number
        {
            return Err(SendError::invalid("Invalid Substrate transaction era"));
        }
        Ok(era)
    }

    /// The last block that can hold the transaction: `CheckMortality` reads
    /// the birth block's hash from `BlockHash`, which holds a block's hash
    /// from the next block on, and the era ends `era_period` blocks after
    /// its birth.
    pub(crate) fn last_valid_block(&self) -> u64 {
        self.finalized_number
            .saturating_add(self.era_period)
            .saturating_sub(1)
    }

    /// Whether the block after `best_number`, the next a node builds, can
    /// still hold the transaction.
    fn includable_after(&self, best_number: u64) -> bool {
        best_number < self.last_valid_block()
    }

    /// SignedPayload encodes call, all Extra, then all AdditionalSigned in
    /// metadata order. The era is mortal, its birth block's hash in the
    /// payload. Fees are paid in the chain's native asset, without a tip.
    /// The metadata hash is enabled, so the runtime refuses a signature made
    /// over a call laid out by any metadata but its own.
    fn extensions(&self) -> Result<(Vec<u8>, Vec<u8>), SendError> {
        let mut extra = Vec::new();
        let mut additional = Vec::new();
        let genesis = decode_hash_hex(&self.runtime.genesis_hash)?;
        for extension in &self.runtime.extensions {
            match extension {
                SubstrateExtension::Unit => {}
                SubstrateExtension::SpecVersion => {
                    additional.extend(self.runtime.spec_version.to_le_bytes())
                }
                SubstrateExtension::TransactionVersion => {
                    additional.extend(self.runtime.transaction_version.to_le_bytes())
                }
                SubstrateExtension::Genesis => additional.extend(genesis),
                SubstrateExtension::Mortality => {
                    extra.extend(self.era()?.encode());
                    additional.extend(self.finalized_hash);
                }
                SubstrateExtension::Nonce => extra.extend(Compact(self.nonce).encode()),
                SubstrateExtension::NativePayment => extra.push(0), // zero native tip
                SubstrateExtension::AssetPayment => extra.extend([0, 0]), // zero tip, None asset_id
                SubstrateExtension::MetadataHash => {
                    extra.push(1); // Mode::Enabled
                    additional.push(1); // Some(hash)
                    additional.extend(self.runtime.metadata_hash);
                }
            }
        }
        Ok((extra, additional))
    }

    pub fn signing_payload(&self) -> Result<Vec<u8>, SendError> {
        let (extra, additional) = self.extensions()?;
        let mut payload = self.call_data.clone();
        payload.extend(extra);
        payload.extend(additional);
        Ok(payload)
    }

    fn extrinsic(&self, signature: [u8; 64]) -> Result<Vec<u8>, SendError> {
        let mut body = vec![0x84, 0]; // signed v4, MultiAddress::Id
        body.extend(self.sender);
        body.push(1); // MultiSignature::Sr25519
        body.extend(signature);
        body.extend(self.extensions()?.0);
        body.extend(&self.call_data);
        let mut bytes = Compact(u32::try_from(body.len()).map_err(SendError::invalid)?).encode();
        bytes.extend(body);
        Ok(bytes)
    }

    /// QueryInfo decodes a signed envelope without verifying its signature.
    /// Its length, call and extension bytes match the real send.
    pub fn fee_extrinsic(&self) -> Result<Vec<u8>, SendError> {
        self.extrinsic([0; 64])
    }

    /// Sign with `private_key`, the sender's sr25519 seed or a soft
    /// junction's expanded key (`substrate_path::signing_keypair`).
    pub fn sign(&self, private_key: &[u8], public_key: &[u8; 32]) -> Result<Vec<u8>, SendError> {
        if *public_key != self.sender {
            return Err(SendError::invalid(
                "sr25519 key does not match the reviewed sender",
            ));
        }
        let pair = crate::derivation::substrate_path::signing_keypair(private_key, &self.sender)
            .map_err(|_| SendError::invalid("sr25519 key does not match the reviewed sender"))?;
        let payload = self.signing_payload()?;
        let input = if payload.len() > 256 {
            crate::derivation::primitives::blake2b::<32>(&[&payload]).to_vec()
        } else {
            payload
        };
        self.extrinsic(pair.sign_simple(b"substrate", &input).to_bytes())
    }

    fn validate_funds(
        &self,
        balance: crate::api::substrate_json_rpc::SubstrateBalance,
    ) -> Result<(), SendError> {
        let required = self
            .amount
            .checked_add(self.fee)
            .ok_or_else(|| SendError::invalid("Amount and fee overflow"))?;
        if required > balance.keep_alive_spendable(self.runtime.existential_deposit) {
            return Err(SendError::invalid(
                "Insufficient Substrate funds after freezes, fee and existential deposit",
            ));
        }
        Ok(())
    }

    pub async fn validate_for_signing(
        &self,
        client: &SubstrateClient,
        chain: Chain,
        address: &str,
    ) -> Result<(), SendError> {
        let pinned = client.pinned_runtime(chain).await?;
        let context = &pinned.context;
        if context.runtime != self.runtime || client.fetch_nonce(address).await? != self.nonce {
            return Err(SendError::invalid(
                "Substrate runtime, network or nonce changed; build and review again",
            ));
        }
        if !self.includable_after(context.best_number) {
            return Err(SendError::invalid(
                "Substrate transaction expired; build and review again",
            ));
        }
        if let Some(asset) = &self.asset {
            let state = client
                .asset_transfer_state(&pinned, asset.id, &self.sender, &asset.recipient)
                .await?;
            check_asset_transfer(&context.runtime, &state, asset.amount)?;
            if state.decimals != asset.decimals {
                return Err(SendError::invalid("Asset precision changed; review again"));
            }
            if asset_transfer_call(state.call, asset) != self.call_data {
                return Err(SendError::invalid(
                    "Substrate runtime changed; build and review again",
                ));
            }
        }
        if client
            .query_fee(&self.fee_extrinsic()?, &context.block_hash)
            .await?
            > self.fee
        {
            return Err(SendError::invalid(
                "Substrate fee increased; build and review again",
            ));
        }
        self.validate_funds(client.pinned_balance(&pinned, &self.sender).await?)
    }
    /// A Substrate signature has no fee cap: check the reviewed budget on
    /// every selected broadcast node, without requiring an unused nonce, and
    /// that the node's next block can still hold the transaction.
    pub async fn validate_for_submission(
        &self,
        client: &SubstrateClient,
        chain: Chain,
    ) -> Result<(), SendError> {
        let context = client.pinned_runtime(chain).await?.context;
        if context.runtime != self.runtime {
            return Err(SendError::invalid(
                "Substrate runtime changed; build and review again",
            ));
        }
        if !self.includable_after(context.best_number) {
            return Err(SendError::invalid(
                "Signed transaction expired; inspect its on-chain status before building a new transaction",
            ));
        }
        if client
            .query_fee(&self.fee_extrinsic()?, &context.block_hash)
            .await?
            > self.fee
        {
            return Err(SendError::invalid(
                "Substrate fee increased; build and review again",
            ));
        }
        Ok(())
    }
}

pub async fn prepare_transfer(
    client: &SubstrateClient,
    chain: Chain,
    sender: &str,
    recipient: &str,
    amount: u128,
) -> Result<PreparedSubstrateTransaction, SendError> {
    if chain.substrate_balance_bytes() == Some(8) && amount > u128::from(u64::MAX) {
        return Err(SendError::invalid(
            "Amount exceeds the Substrate runtime balance type",
        ));
    }
    if amount == 0 {
        return Err(SendError::invalid(
            "Substrate transfer amount must be positive",
        ));
    }
    let sender_key = decode_ss58(chain, sender)?;
    let recipient_key = decode_ss58(chain, recipient)?;
    let pinned = client.pinned_runtime(chain).await?;
    let context = &pinned.context;
    let mut prepared = PreparedSubstrateTransaction::new(
        context,
        sender_key,
        native_transfer_call(&context.runtime, &recipient_key, amount),
        client.fetch_nonce(sender).await?,
        amount,
        None,
    )?;
    prepared.fee = client
        .query_fee(&prepared.fee_extrinsic()?, &context.block_hash)
        .await?;
    prepared.validate_funds(client.pinned_balance(&pinned, &sender_key).await?)?;
    let destination = client.pinned_balance(&pinned, &recipient_key).await?;
    if destination
        .free
        .checked_add(amount)
        .is_none_or(|v| v < prepared.runtime.existential_deposit)
    {
        return Err(SendError::invalid(
            "Recipient balance would be below the Substrate existential deposit or overflow",
        ));
    }
    Ok(prepared)
}

/// Largest compact amount and actual nonce bound the preview's encoded fee.
pub async fn preview_transfer(
    client: &SubstrateClient,
    chain: Chain,
    address: &str,
) -> Result<(u128, u128, usize), SendError> {
    let pinned = client.pinned_runtime(chain).await?;
    let context = &pinned.context;
    let sender = decode_ss58(chain, address)?;
    let largest = if chain.substrate_balance_bytes() == Some(8) {
        u128::from(u64::MAX)
    } else {
        u128::MAX
    };
    let prepared = PreparedSubstrateTransaction::new(
        context,
        sender,
        native_transfer_call(&context.runtime, &sender, largest),
        client.fetch_nonce(address).await?,
        largest,
        None,
    )?;
    let extrinsic = prepared.fee_extrinsic()?;
    let fee = client.query_fee(&extrinsic, &context.block_hash).await?;
    let balance = client.pinned_balance(&pinned, &sender).await?;
    Ok((
        fee,
        balance.keep_alive_spendable(prepared.runtime.existential_deposit),
        extrinsic.len(),
    ))
}

/// Native transfers and staking use one extrinsic envelope and one signature model.
pub fn native_transfer_call(
    runtime: &SubstrateRuntime,
    recipient: &[u8; 32],
    amount: u128,
) -> Vec<u8> {
    transfer_call_at(
        (runtime.transfer_pallet, runtime.transfer_call),
        recipient,
        amount,
    )
}

/// `Balances.transfer_keep_alive` at a runtime's `(pallet, call)` indices.
pub(crate) fn transfer_call_at(indices: (u8, u8), recipient: &[u8; 32], amount: u128) -> Vec<u8> {
    let mut call = vec![indices.0, indices.1, 0];
    call.extend(recipient);
    call.extend(Compact(amount).encode());
    call
}

/// `call_data`, laid out by `pinned`'s metadata, as a transaction of `sender`'s
/// that moves `spend_amount` of the network's coin, quoted at `pinned`'s block.
pub async fn prepare_call(
    client: &SubstrateClient,
    chain: Chain,
    sender: &str,
    pinned: &PinnedRuntime,
    call_data: Vec<u8>,
    spend_amount: u128,
) -> Result<PreparedSubstrateTransaction, SendError> {
    if call_data.len() < 2 {
        return Err(SendError::invalid("Invalid Substrate call"));
    }
    let sender_key = decode_ss58(chain, sender)?;
    let context = &pinned.context;
    let mut prepared = PreparedSubstrateTransaction::new(
        context,
        sender_key,
        call_data,
        client.fetch_nonce(sender).await?,
        spend_amount,
        None,
    )?;
    prepared.fee = client
        .query_fee(&prepared.fee_extrinsic()?, &context.block_hash)
        .await?;
    prepared.validate_funds(client.pinned_balance(pinned, &sender_key).await?)?;
    Ok(prepared)
}

/// `Assets.transfer` of `asset` at the runtime's indices: the asset id, the
/// recipient as `MultiAddress::Id`, the amount.
pub(crate) fn asset_transfer_call(
    call: AssetTransferCall,
    asset: &PreparedAssetTransfer,
) -> Vec<u8> {
    let mut bytes = vec![call.pallet, call.call];
    bytes.extend(Compact(asset.id).encode());
    bytes.push(0);
    bytes.extend(asset.recipient);
    bytes.extend(Compact(asset.amount).encode());
    bytes
}

/// Refuse what the runtime would reject, and what it would take but lose:
/// a holding left below the asset's minimum balance is removed, and what it
/// held is gone with it.
fn check_asset_transfer(
    runtime: &SubstrateRuntime,
    state: &AssetTransferState,
    amount: u128,
) -> Result<(), SendError> {
    let details = state.details;
    match details.status {
        AssetStatus::Live => {}
        AssetStatus::Frozen => {
            return Err(SendError::invalid(
                "This asset is frozen; it cannot be sent",
            ));
        }
        AssetStatus::Destroying => {
            return Err(SendError::invalid(
                "This asset is being destroyed; it cannot be sent",
            ));
        }
    }
    let held = state
        .sender
        .ok_or_else(|| SendError::invalid("This account holds none of this asset"))?;
    if held.status != AssetAccountStatus::Liquid {
        return Err(SendError::invalid(
            "This account's holding of the asset is frozen; it cannot send it",
        ));
    }
    let rest = held
        .balance
        .checked_sub(amount)
        .ok_or_else(|| SendError::invalid("Insufficient asset balance"))?;
    if rest != 0 && rest < details.min_balance {
        return Err(SendError::invalid(
            "Send all of it, or leave at least the asset's minimum balance: less would be removed",
        ));
    }
    match state.recipient {
        Some(holding) if holding.status == AssetAccountStatus::Blocked => {
            return Err(SendError::invalid(
                "The recipient's holding of this asset is blocked; it cannot receive it",
            ));
        }
        Some(holding) if holding.balance.checked_add(amount).is_none() => {
            return Err(SendError::invalid("Recipient asset balance would overflow"));
        }
        Some(_) => {}
        None if amount < details.min_balance => {
            return Err(SendError::invalid(
                "The recipient holds none of this asset; send at least its minimum balance",
            ));
        }
        None if !details.is_sufficient
            && state.recipient_native.free < runtime.existential_deposit =>
        {
            return Err(SendError::invalid(
                "This asset cannot open an account: the recipient needs DOT of its own first",
            ));
        }
        None => {}
    }
    Ok(())
}

/// Build an `Assets.transfer` of asset `id`, its fee paid in the network's
/// coin, after checking it against the state it will meet.
pub async fn prepare_asset_transfer(
    client: &SubstrateClient,
    chain: Chain,
    sender: &str,
    recipient: &str,
    id: u32,
    amount: u128,
) -> Result<PreparedSubstrateTransaction, SendError> {
    if amount == 0 {
        return Err(SendError::invalid(
            "Substrate transfer amount must be positive",
        ));
    }
    let sender_key = decode_ss58(chain, sender)?;
    let recipient_key = decode_ss58(chain, recipient)?;
    let pinned = client.pinned_runtime(chain).await?;
    let context = &pinned.context;
    let state = client
        .asset_transfer_state(&pinned, id, &sender_key, &recipient_key)
        .await?;
    check_asset_transfer(&context.runtime, &state, amount)?;
    let asset = PreparedAssetTransfer {
        id,
        recipient: recipient_key,
        amount,
        decimals: state.decimals,
    };
    let mut prepared = PreparedSubstrateTransaction::new(
        context,
        sender_key,
        asset_transfer_call(state.call, &asset),
        client.fetch_nonce(sender).await?,
        0,
        Some(asset),
    )?;
    prepared.fee = client
        .query_fee(&prepared.fee_extrinsic()?, &context.block_hash)
        .await?;
    prepared.validate_funds(client.pinned_balance(&pinned, &sender_key).await?)?;
    Ok(prepared)
}

/// An asset transfer's fee, quoted at the largest amount so the transfer
/// built later costs no more, and the account's balance of the asset.
pub async fn preview_asset_transfer(
    client: &SubstrateClient,
    chain: Chain,
    address: &str,
    id: u32,
) -> Result<(u128, u128, usize), SendError> {
    let sender = decode_ss58(chain, address)?;
    let pinned = client.pinned_runtime(chain).await?;
    let context = &pinned.context;
    let state = client
        .asset_transfer_state(&pinned, id, &sender, &sender)
        .await?;
    let asset = PreparedAssetTransfer {
        id,
        recipient: sender,
        amount: u128::MAX,
        decimals: state.decimals,
    };
    let prepared = PreparedSubstrateTransaction::new(
        context,
        sender,
        asset_transfer_call(state.call, &asset),
        client.fetch_nonce(address).await?,
        0,
        Some(asset),
    )?;
    let extrinsic = prepared.fee_extrinsic()?;
    let fee = client.query_fee(&extrinsic, &context.block_hash).await?;
    Ok((
        fee,
        state.sender.map_or(0, |holding| holding.balance),
        extrinsic.len(),
    ))
}

fn decode_hash_hex(hex_str: &str) -> Result<[u8; 32], SendError> {
    let s = hex_str.strip_prefix("0x").unwrap_or(hex_str);
    let bytes =
        hex::decode(s).map_err(|e| SendError::Invalid(format!("hash decode: {e}").into()))?;
    bytes
        .try_into()
        .map_err(|_| SendError::Invalid(format!("hash wrong length: {}", hex_str).into()))
}

/// A mortal transaction's era, `sp_runtime::generic::Era::Mortal`: a period
/// and the phase within it of the block it is born at. The runtime counts
/// the era `current` falls in from `birth(current)`, signs that block's hash
/// (`CheckMortality`), and takes the transaction only while the birth block
/// is the one signed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MortalEra {
    period: u64,
    phase: u64,
}

impl MortalEra {
    /// `Era::mortal(period, current)`: `period` rounded up to a power of two
    /// within 4..=65536, and `current`'s place in it, rounded down to a
    /// multiple of `period / 4096` where that is above one.
    fn new(period: u64, current: u64) -> Self {
        let period = period
            .checked_next_power_of_two()
            .unwrap_or(1 << 16)
            .clamp(4, 1 << 16);
        let quantize = (period >> 12).max(1);
        Self {
            period,
            phase: current % period / quantize * quantize,
        }
    }

    /// The block the era `current` falls in starts at.
    fn birth(self, current: u64) -> u64 {
        (current.max(self.phase) - self.phase) / self.period * self.period + self.phase
    }

    /// Its two bytes, little-endian: the period's power of two less one in
    /// the low four bits, the phase in units of `period / 4096` above them.
    fn encode(self) -> [u8; 2] {
        let quantize = (self.period >> 12).max(1);
        let exponent = (self.period.trailing_zeros().saturating_sub(1)).clamp(1, 15) as u16;
        (exponent | ((self.phase / quantize) << 4) as u16).to_le_bytes()
    }
}

#[cfg(test)]
#[path = "tests/substrate.rs"]
mod tests;

#[cfg(test)]
mod asset_tests {
    use super::*;
    use serde_json::Value;

    fn fixture() -> Value {
        serde_json::from_str(include_str!("../../tests/fixtures/asset-hub-assets.json")).unwrap()
    }

    #[test]
    fn asset_transfers_match_independent_polkadot_js_calls() {
        let fixture = fixture();
        let recipient = [9; 32];
        for network in ["polkadot", "westend"] {
            let vectors = &fixture[network];
            let call = AssetTransferCall {
                pallet: vectors["transfer"]["pallet"].as_u64().unwrap() as u8,
                call: vectors["transfer"]["call"].as_u64().unwrap() as u8,
            };
            for (name, id, amount) in [("usdt", 1984, 1_234_567), ("max", u32::MAX, u128::MAX)] {
                let encoded = asset_transfer_call(
                    call,
                    &PreparedAssetTransfer {
                        id,
                        recipient,
                        amount,
                        decimals: 6,
                    },
                );
                assert_eq!(
                    format!("0x{}", hex::encode(encoded)),
                    vectors["calls"][name],
                    "{network} {name}"
                );
            }
        }
    }
}
