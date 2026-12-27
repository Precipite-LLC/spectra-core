//! A Substrate multisig account's calls (`pallet-multisig`): the transfer
//! the account makes, of the network's coin or of an asset, and the approvals its signatories submit for it, each
//! from its own account. Every approval but the one that meets the
//! threshold names the transfer by its hash (`approve_as_multi`); that one
//! carries the call itself, and the weight it may dispatch with
//! (`as_multi`), and the runtime executes it. All but the first name the
//! block and extrinsic index of the first, the operation's timepoint. The
//! signatory who submitted the first can end the operation instead
//! (`cancel_as_multi`), which drops its approvals and returns the deposit
//! that signatory reserved.

use parity_scale_codec::{Compact, Decode, Encode};

use crate::api::substrate_json_rpc::multisig::{MultisigPallet, TransferCalls};
use crate::send::error::SendError;
use crate::send::substrate::{asset_transfer_call, transfer_call_at};

/// Where an operation's first approval landed: block height and extrinsic
/// index.
pub(crate) type Timepoint = (u32, u32);

/// The transfer a call makes: `Balances.transfer_keep_alive`, or
/// `Assets.transfer` of an asset, as the runtime's pallet and call indices
/// lay them out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MultisigTransfer {
    pub recipient: [u8; 32],
    pub amount: u128,
    /// The asset's id; `None` for the network's coin.
    pub asset: Option<u32>,
}

/// `call` as a transfer by one of `calls`, refused unless it encodes back
/// byte for byte.
pub(crate) fn decode_transfer(
    call: &[u8],
    calls: &TransferCalls,
) -> Result<MultisigTransfer, SendError> {
    let unread = || SendError::invalid("The call is not a transfer as Spectra writes one.");
    let (index, mut input) = call.split_at_checked(2).ok_or_else(unread)?;
    let index = (index[0], index[1]);
    let asset = if index == calls.coin {
        None
    } else if calls
        .asset
        .is_some_and(|asset| index == (asset.pallet, asset.call))
    {
        Some(Compact::<u32>::decode(&mut input).map_err(|_| unread())?.0)
    } else {
        return Err(unread());
    };
    // `MultiAddress::Id`, then the amount.
    let (_, recipient, amount) =
        <(u8, [u8; 32], Compact<u128>)>::decode(&mut input).map_err(|_| unread())?;
    let transfer = MultisigTransfer {
        recipient,
        amount: amount.0,
        asset,
    };
    if transfer.amount == 0 || transfer_call(calls, &transfer).as_deref() != Some(call) {
        return Err(unread());
    }
    Ok(transfer)
}

/// The call making `transfer`; `None` for an asset's where the network has
/// none.
pub(crate) fn transfer_call(calls: &TransferCalls, transfer: &MultisigTransfer) -> Option<Vec<u8>> {
    let (to, amount) = (&transfer.recipient, transfer.amount);
    Some(match transfer.asset {
        None => transfer_call_at(calls.coin, to, amount),
        Some(id) => asset_transfer_call(calls.asset?, id, to, amount),
    })
}

/// A call's hash, which names its operation: `blake2_256(call)`.
pub(crate) fn call_hash(call: &[u8]) -> [u8; 32] {
    crate::derivation::primitives::blake2b::<32>(&[call])
}

fn approval_head(
    pallet: &MultisigPallet,
    call: u8,
    threshold: u16,
    others: &[[u8; 32]],
    timepoint: Option<Timepoint>,
) -> Vec<u8> {
    let mut out = vec![pallet.index, call];
    out.extend(threshold.encode());
    out.extend(others.to_vec().encode());
    match timepoint {
        Some((height, index)) => {
            out.push(1);
            out.extend(height.encode());
            out.extend(index.encode());
        }
        None => out.push(0),
    }
    out
}

/// An approval naming the operation by its call's hash. It dispatches
/// nothing, so it caps no weight.
pub(crate) fn approve_as_multi(
    pallet: &MultisigPallet,
    threshold: u16,
    others: &[[u8; 32]],
    timepoint: Option<Timepoint>,
    hash: &[u8; 32],
) -> Vec<u8> {
    let mut out = approval_head(
        pallet,
        pallet.approve_as_multi,
        threshold,
        others,
        timepoint,
    );
    out.extend(hash);
    out.extend(Compact(0u64).encode());
    out.extend(Compact(0u64).encode());
    out
}

/// The approval carrying `call`, which the runtime dispatches once it meets
/// the threshold, within `max_weight`.
pub(crate) fn as_multi(
    pallet: &MultisigPallet,
    threshold: u16,
    others: &[[u8; 32]],
    timepoint: Option<Timepoint>,
    call: &[u8],
    max_weight: (u64, u64),
) -> Vec<u8> {
    let mut out = approval_head(pallet, pallet.as_multi, threshold, others, timepoint);
    out.extend(call);
    out.extend(Compact(max_weight.0).encode());
    out.extend(Compact(max_weight.1).encode());
    out
}

/// The call ending the operation on `hash` at `timepoint`, which the
/// runtime takes from the signatory who reserved its deposit alone.
pub(crate) fn cancel_as_multi(
    pallet: &MultisigPallet,
    threshold: u16,
    others: &[[u8; 32]],
    timepoint: Timepoint,
    hash: &[u8; 32],
) -> Vec<u8> {
    let mut out = vec![pallet.index, pallet.cancel_as_multi];
    out.extend((threshold, others, timepoint, hash).encode());
    out
}

/// The operation a `cancel_as_multi` ends.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CancelledOperation {
    /// The multisig account's id.
    pub account: [u8; 32],
    pub timepoint: Timepoint,
    /// The call its approvals name.
    pub call_hash: [u8; 32],
}

/// The operation a `cancel_as_multi` from `sender` ends, read from `call`
/// whole. Which pallet and call its first two bytes name, only the
/// network's metadata says; signing compares them with it.
pub(crate) fn cancelled_operation(sender: &[u8; 32], call: &[u8]) -> Option<CancelledOperation> {
    let mut arguments = call.get(2..)?;
    let (threshold, mut signatories, timepoint, call_hash) =
        <(u16, Vec<[u8; 32]>, Timepoint, [u8; 32])>::decode(&mut arguments).ok()?;
    if !arguments.is_empty() {
        return None;
    }
    signatories.push(*sender);
    signatories.sort_unstable();
    Some(CancelledOperation {
        account: crate::derivation::substrate_multisig::account_id(&signatories, threshold),
        timepoint,
        call_hash,
    })
}

#[cfg(test)]
#[path = "tests/substrate_multisig.rs"]
mod tests;
