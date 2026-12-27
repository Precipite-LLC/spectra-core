//! A Substrate multisig account's sessions (`pallet-multisig`, on Polkadot
//! Asset Hub and Bittensor): a transfer the account makes once its
//! signatories approve it on chain. Approvals are transactions here, not
//! signatures gathered as data: each signatory signs as a wallet of its
//! own, which submits its approval and pays its fee, and the first reserves
//! the pallet's deposit until the operation ends; a session's review states
//! both for its next approval, and an approval that would cost more is
//! refused. The approval that meets the threshold carries the transfer, and
//! the runtime executes it, so a session has nothing left to submit; it is
//! sent once that approval's block shows the transfer succeeded. What
//! travels between signatories is the transfer's call; who approved it is
//! read from the network before every approval.
//!
//! Every approval is mortal. What came of one sent from this device is read
//! from the network when the session is refreshed, with no key: an approval
//! the operation lists is on chain; one whose signatory's nonce at its last
//! valid block, final, has not passed its own never landed, so the session
//! takes another in its place; and one whose nonce was used while no
//! operation lists it is looked for in the finalized blocks that can hold
//! it, whose events tell an approval that failed from an operation since
//! ended. Why one did not count stays on the session until the next goes
//! out.
//!
//! The signatory whose approval came first can end the operation instead:
//! `cancel_as_multi` drops the approvals and returns the deposit that
//! signatory reserved. It is a send of that signatory's own
//! ([`WalletOperation::CancelMultisig`]), built from the session and signed
//! and broadcast as any send is; while it is out the session takes no
//! approval.
//!
//! The approval that executes is the one that spends from the account: a
//! history record under the session's id follows it, written before it is
//! sent, and settles on what the session reads came of it.
use super::*;
use super::{
    MultisigAccount, MultisigOutput, MultisigPermission, MultisigScheme, MultisigSigner,
    MultisigSpend, SessionBody, SessionReview, StoredSession,
};
use crate::api::substrate_json_rpc::SubstrateFinalizedOutcome;
use crate::api::substrate_json_rpc::multisig::{
    ApprovalOutcome, MultisigSnapshot, PendingMultisig, TransferCalls,
};
use crate::derivation::substrate_multisig::SubstrateMultisig;
use crate::error::LocalizableMessage;
use crate::send::payload::SignedPayload;
use crate::send::stages::{
    NewArtifact, PreparedPayload, SendArtifact, SendArtifactReview, StoredSend, WalletOperation,
};
use crate::send::substrate::{PreparedSubstrateTransaction, check_asset_transfer};
use crate::send::substrate_multisig::{self as substrate, MultisigTransfer, Timepoint};
use crate::service::pending_status::UnlandedSend;
use crate::store::state::WalletState;

/// How many finalized blocks one look for an approval reads.
const OUTCOME_BLOCKS: u64 = 64;

/// A session's content: the transfer, what the network last showed of its
/// approvals, and what the next one costs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SubstrateSession {
    /// The transfer the account makes, hex, as its runtime encodes it.
    pub call: String,
    /// Where the runtime the call was encoded under has its transfer calls.
    pub calls: TransferCalls,
    /// The operation's timepoint, once its first approval is on chain. Kept
    /// once the network no longer holds the operation: it ended, executed
    /// or cancelled, and takes no further approval.
    pub timepoint: Option<Timepoint>,
    /// Who reserved the deposit of the operation on chain and how much, as
    /// its record says.
    pub reserved: Option<Reserved>,
    /// The signatories whose approvals are on chain, or in `sent`;
    /// addresses.
    pub approvals: Vec<String>,
    /// What the next approval costs the signatory that submits it, as last
    /// quoted; nothing once the approval that executes is out.
    pub cost: ApprovalCost,
    /// Approvals short of the threshold submitted from this device that no
    /// read has found on chain yet, while they may still land.
    pub sent: Vec<Sent>,
    /// The approval that executes the transfer, once submitted, until its
    /// block shows what came of it.
    pub execution: Option<Execution>,
    /// What came of the last approval that was to execute the transfer,
    /// for the history record that follows it.
    pub settled: Option<Settled>,
    /// The network no longer holds the operation the session's approvals
    /// went to: it was executed or cancelled, and takes no further approval.
    pub ended: bool,
    /// Why the last approval from this device that came to nothing did,
    /// until the next goes out.
    pub notice: Option<Notice>,
}

/// The deposit an operation on chain holds: the signatory it returns to is
/// the only one the pallet lets cancel the operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Reserved {
    /// An address.
    pub depositor: String,
    #[serde(with = "crate::amount::units_u128")]
    pub deposit: u128,
}

/// Why an approval sent from this device came to nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Notice {
    /// The pallet ended the operation and dispatched its call, which failed.
    TransferRefused,
    /// No block that could hold the executing approval does.
    ExecutionExpired,
    /// The executing approval failed, or was recorded and executed nothing.
    NotExecuted,
    /// No block that could hold an approval short of the threshold does.
    ApprovalExpired,
    /// An approval short of the threshold is in a block, and failed.
    ApprovalFailed,
}

impl Notice {
    fn message(self) -> LocalizableMessage {
        match self {
            Self::TransferRefused => LocalizableMessage::sentence(
                "The approvals met the threshold, but the network refused the transfer: nothing was sent, and it needs every approval again.",
            ),
            Self::ExecutionExpired => LocalizableMessage::sentence(
                "The approval that was to execute the transfer expired before a block took it; nothing was sent.",
            ),
            Self::NotExecuted => LocalizableMessage::sentence(
                "The approval that was to execute the transfer did not execute it; nothing was sent.",
            ),
            Self::ApprovalExpired => LocalizableMessage::sentence(
                "The approval sent from this device never reached a block and no longer counts; approve again.",
            ),
            Self::ApprovalFailed => LocalizableMessage::sentence(
                "The network refused the approval sent from this device, so it does not count.",
            ),
        }
    }
}

/// Why no approval goes out while the executing one is.
fn executing() -> LocalizableMessage {
    LocalizableMessage::sentence(
        "The approval that executes the transfer is not in a finalized block yet; try again shortly.",
    )
}

/// Why no approval goes out while a cancellation is.
fn cancelling() -> LocalizableMessage {
    LocalizableMessage::sentence(
        "The cancellation of this transfer is not in a block yet, so it takes no approval.",
    )
}

/// The operation's timepoint as a session shows it.
fn sequence((height, index): Timepoint) -> String {
    format!("{height}-{index}")
}

/// An approval short of the threshold, submitted from this device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Sent {
    /// Its extrinsic hash.
    pub extrinsic: String,
    /// The signatory that submitted it, an address.
    pub signatory: String,
    /// The last finalized block read without finding it.
    pub through: u64,
    /// The nonce it takes from its signatory's account.
    pub nonce: u32,
    /// The last block that can hold it.
    pub last_valid: u64,
}

/// What an approval costs its signatory.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ApprovalCost {
    /// Its fee, quoted at the largest nonce so that no signatory's is higher.
    #[serde(with = "crate::amount::units_u128")]
    pub fee: u128,
    /// What it reserves until the operation ends: the pallet's deposit, on
    /// the first approval only.
    #[serde(with = "crate::amount::units_u128")]
    pub deposit: u128,
}

/// The approval that executes the transfer, submitted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Execution {
    /// Its extrinsic hash.
    pub extrinsic: String,
    /// The signatory that submitted it, an address.
    pub signatory: String,
    /// The last finalized block read without finding it.
    pub through: u64,
    /// The last block that can hold it: once that block is finalized
    /// without it, it never lands.
    pub last_valid: u64,
}

/// What came of an approval that was to execute the transfer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Settled {
    /// Its extrinsic hash.
    pub extrinsic: String,
    /// The finalized block that holds it; none where it can no longer land.
    pub block: Option<u64>,
    /// Whether the transfer was made.
    pub executed: bool,
}

/// What the session read of the approval `hash` that was to execute its
/// transfer: whether it did and in which block. `None` while it is out, and
/// where it never landed ([`unlanded`]).
pub(super) fn outcome(session: &SubstrateSession, hash: &str) -> Option<SubstrateFinalizedOutcome> {
    let settled = session.settled.as_ref()?;
    (settled.extrinsic == hash)
        .then_some(settled.block)?
        .map(|block_number| SubstrateFinalizedOutcome {
            succeeded: settled.executed,
            block_number,
        })
}

/// Whether the session read that the approval `hash` can no longer land.
pub(super) fn unlanded(session: &SubstrateSession, hash: &str) -> UnlandedSend {
    match &session.settled {
        Some(settled) if settled.extrinsic == hash && settled.block.is_none() => {
            UnlandedSend::Expired
        }
        _ => UnlandedSend::Open,
    }
}

fn policy(wallet: &WalletState) -> Result<SubstrateMultisig, SpectraBridgeError> {
    Ok(SubstrateMultisig::parse(
        wallet.chain_id,
        wallet.multisig_policy.as_deref().ok_or_else(|| {
            SpectraBridgeError::invalid("This wallet is not a Substrate multisig account.")
        })?,
    )?)
}

fn members(policy: &SubstrateMultisig, approvals: &[String]) -> Vec<MultisigSigner> {
    policy
        .signatories
        .iter()
        .map(|key| {
            let address = policy.address_of(key);
            MultisigSigner {
                signed: approvals.contains(&address),
                signer: address,
                weight: 1,
                wallet_id: None,
            }
        })
        .collect()
}

fn decode_call(text: &str) -> Result<Vec<u8>, SpectraBridgeError> {
    hex::decode(text.trim().trim_start_matches("0x"))
        .map_err(|_| SpectraBridgeError::invalid("Not a Substrate call."))
}

/// The session's policy, call and transfer.
fn read(
    wallet: &WalletState,
    session: &SubstrateSession,
) -> Result<(SubstrateMultisig, Vec<u8>, MultisigTransfer), SpectraBridgeError> {
    let policy = policy(wallet)?;
    let call = decode_call(&session.call)?;
    let transfer = substrate::decode_transfer(&call, &session.calls)?;
    Ok((policy, call, transfer))
}

/// The approvals `pending` holds, as addresses.
fn approvals_of(policy: &SubstrateMultisig, pending: &PendingMultisig) -> Vec<String> {
    pending
        .approvals
        .iter()
        .map(|key| policy.address_of(key))
        .collect()
}

/// The key of `address`, one of the policy's signatories.
fn signatory_key(
    policy: &SubstrateMultisig,
    address: &str,
) -> Result<[u8; 32], SpectraBridgeError> {
    policy
        .signatories
        .iter()
        .copied()
        .find(|key| policy.address_of(key) == address)
        .ok_or_else(|| SpectraBridgeError::failure("Unknown signatory"))
}

/// What a signature is given for: the transfer's call, and what the next
/// approval costs.
fn digest(hash: &[u8; 32], cost: &ApprovalCost) -> String {
    hex::encode(crate::derivation::primitives::blake2b::<32>(&[
        hash.as_slice(),
        &cost.fee.to_le_bytes(),
        &cost.deposit.to_le_bytes(),
    ]))
}

pub(super) fn review(
    wallet: &WalletState,
    session: &SubstrateSession,
) -> Result<SessionReview, SpectraBridgeError> {
    let (policy, call, transfer) = read(wallet, session)?;
    let hash = substrate::call_hash(&call);
    let signers = members(&policy, &session.approvals);
    let approved = signers.iter().filter(|signer| signer.signed).count() as u64;
    Ok(SessionReview {
        change: None,
        transaction_id: format!("0x{}", hex::encode(hash)),
        digest: digest(&hash, &session.cost),
        threshold: u64::from(policy.threshold),
        signers,
        inputs: Vec::new(),
        outputs: vec![MultisigOutput {
            address: policy.address_of(&transfer.recipient),
            value: transfer.amount.to_string(),
            is_change: false,
            data: None,
            asset: transfer.asset.map(|id| id.to_string()),
            memo: None,
            ..Default::default()
        }],
        // The next approval's own, paid by its signatory.
        fee: session.cost.fee.to_string(),
        sequence: session.timepoint.map(sequence),
        expires_at: None,
        expires_at_height: None,
        complete: approved >= u64::from(policy.threshold),
        data: format!("0x{}", hex::encode(&call)),
    })
}

/// What the next approval reserves from its signatory until the operation
/// ends, where it reserves anything.
pub(super) fn deposit(session: &SubstrateSession) -> Option<String> {
    (session.cost.deposit > 0).then(|| session.cost.deposit.to_string())
}

/// Whether one of `cancellations`, each named by its operation's timepoint,
/// is of the operation the session's approvals went to: an operation begun
/// since is another one.
fn cancelled(session: &SubstrateSession, cancellations: &[String]) -> bool {
    !session.ended
        && session
            .timepoint
            .is_some_and(|timepoint| cancellations.contains(&sequence(timepoint)))
}

/// What the session waits for, or why its last approval came to nothing.
/// `cancellations` are those this device sent.
pub(super) fn notice(
    session: &SubstrateSession,
    cancellations: &[String],
) -> Option<LocalizableMessage> {
    if session.ended {
        return Some(LocalizableMessage::sentence(
            "The network no longer holds this transfer's approvals: it was executed or cancelled, and takes no more.",
        ));
    }
    if cancelled(session, cancellations) {
        return Some(cancelling());
    }
    if session.execution.is_some() {
        return Some(executing());
    }
    session.notice.map(Notice::message)
}

/// Whether a signatory's approval could go out now: not while the one that
/// executes is, nor the operation's cancellation, nor once it ended.
pub(super) fn takes_approvals(session: &SubstrateSession, cancellations: &[String]) -> bool {
    session.execution.is_none() && !session.ended && !cancelled(session, cancellations)
}

/// The signatory that could cancel the operation now, an address.
pub(super) fn canceller<'a>(
    session: &'a SubstrateSession,
    cancellations: &[String],
) -> Option<&'a str> {
    takes_approvals(session, cancellations)
        .then_some(session.reserved.as_ref()?)
        .map(|reserved| reserved.depositor.as_str())
}

pub(super) fn account(wallet: &WalletState) -> Result<MultisigAccount, SpectraBridgeError> {
    let policy = policy(wallet)?;
    Ok(MultisigAccount {
        wallet_id: wallet.id.clone(),
        chain: wallet.chain_id,
        scheme: MultisigScheme::SubstrateMultisig,
        address: policy.address(),
        permissions: vec![MultisigPermission {
            name: "multisig".into(),
            threshold: u64::from(policy.threshold),
            signers: members(&policy, &[]),
            covers: Vec::new(),
        }],
        warnings: Vec::new(),
        submission: MultisigScheme::SubstrateMultisig.submission(),
        pays_tokens: MultisigScheme::SubstrateMultisig.pays_tokens(wallet.chain_id),
        signer_rules: MultisigScheme::SubstrateMultisig.signer_rules(),
        signer_sets: Vec::new(),
        signer_wallet_ids: Vec::new(),
    })
}

/// Approvals are transactions: there is no finished transaction to hand
/// over or submit.
pub(super) fn refuse_submission() -> SpectraBridgeError {
    SpectraBridgeError::invalid(
        "Each signatory's approval goes to the network as it signs; the one that meets the threshold executes the transfer.",
    )
}

/// The approval `signatory` submits for the operation on `call` at
/// `timepoint`, and what it reserves: by hash, the first reserving the
/// pallet's deposit, until the one that `executes` carries the call and the
/// weight it dispatches with.
async fn approval(
    client: &SubstrateClient,
    snapshot: &MultisigSnapshot,
    policy: &SubstrateMultisig,
    signatory: &[u8; 32],
    call: &[u8],
    executes: bool,
    timepoint: Option<Timepoint>,
) -> Result<(Vec<u8>, u128), SpectraBridgeError> {
    let others = policy.others(signatory);
    let context = &snapshot.pinned.context;
    if executes {
        let dispatch = PreparedSubstrateTransaction::new(
            context,
            policy.account_id(),
            call.to_vec(),
            0,
            0,
            None,
        )?;
        let weight = client
            .query_weight(&dispatch.fee_extrinsic()?, &context.block_hash)
            .await?;
        return Ok((
            substrate::as_multi(
                &snapshot.pallet,
                policy.threshold,
                &others,
                timepoint,
                call,
                weight,
            ),
            0,
        ));
    }
    let deposit = match timepoint {
        None => snapshot
            .pallet
            .deposit(policy.threshold)
            .ok_or_else(|| SpectraBridgeError::failure("Deposit overflow"))?,
        Some(_) => 0,
    };
    Ok((
        substrate::approve_as_multi(
            &snapshot.pallet,
            policy.threshold,
            &others,
            timepoint,
            &substrate::call_hash(call),
        ),
        deposit,
    ))
}

/// What the next approval costs once `approvals` signatories approved at
/// `timepoint`: the fee of the approval any signatory would submit, quoted
/// at the largest nonce, and what it reserves.
async fn quote(
    client: &SubstrateClient,
    snapshot: &MultisigSnapshot,
    policy: &SubstrateMultisig,
    call: &[u8],
    approvals: usize,
    timepoint: Option<Timepoint>,
) -> Result<ApprovalCost, SpectraBridgeError> {
    let signatory = policy.signatories[0];
    // A timepoint is fixed width: one not on chain yet is quoted as any.
    let timepoint = (approvals > 0).then(|| timepoint.unwrap_or((u32::MAX, u32::MAX)));
    let executes = approvals + 1 >= usize::from(policy.threshold);
    let (call_data, deposit) = approval(
        client, snapshot, policy, &signatory, call, executes, timepoint,
    )
    .await?;
    let quoted = PreparedSubstrateTransaction::new(
        &snapshot.pinned.context,
        signatory,
        call_data,
        u32::MAX,
        0,
        None,
    )?;
    Ok(ApprovalCost {
        fee: client
            .query_fee(
                &quoted.fee_extrinsic()?,
                &snapshot.pinned.context.block_hash,
            )
            .await?,
        deposit,
    })
}

/// What a read made of the approvals in flight short of the threshold.
#[derive(Default)]
struct InFlight {
    /// Those that may still land, or whose block is not read yet.
    kept: Vec<Sent>,
    /// The signatories whose approvals a finalized block records and the
    /// operation, at a later one, does not: it ended.
    landed: Vec<String>,
    /// Why one of them came to nothing.
    notice: Option<Notice>,
}

/// What became of `sent`, as `snapshot` and the finalized chain show it: one
/// the operation lists is on chain, and one whose signatory's nonce after
/// its last valid block, final, has not passed its own never landed and
/// never can. One whose nonce was used while the operation does not list it
/// is looked for in the finalized blocks that can hold it: its events tell
/// that it failed, or that it was recorded in an operation since ended; in
/// none of them, another transaction took its nonce.
async fn in_flight(
    client: &SubstrateClient,
    chain: Chain,
    snapshot: &MultisigSnapshot,
    policy: &SubstrateMultisig,
    call_hash: &[u8; 32],
    sent: &[Sent],
) -> Result<InFlight, SpectraBridgeError> {
    let listed = snapshot
        .pending
        .as_ref()
        .map(|pending| approvals_of(policy, pending))
        .unwrap_or_default();
    let context = &snapshot.pinned.context;
    // No later than the block the operation was read at, so that a block
    // that records an approval it does not list says the operation ended.
    let finalized = context.finalized_number.min(context.best_number);
    let mut read = InFlight::default();
    for approval in sent {
        if listed.contains(&approval.signatory) {
            continue;
        }
        let key = signatory_key(policy, &approval.signatory)?;
        let nonce = client
            .finalized_nonce_at(chain, &key, finalized.min(approval.last_valid))
            .await?;
        if nonce.is_none_or(|nonce| nonce <= approval.nonce) {
            if nonce.is_some() && finalized >= approval.last_valid {
                read.notice = Some(Notice::ApprovalExpired);
            } else {
                read.kept.push(approval.clone());
            }
            continue;
        }
        let limit = finalized
            .saturating_sub(approval.through)
            .min(OUTCOME_BLOCKS);
        let (outcome, through) = client
            .approval_outcome(
                Some(&snapshot.pinned),
                chain,
                &approval.extrinsic,
                &policy.account_id(),
                call_hash,
                &key,
                approval.through,
                limit,
            )
            .await?;
        match outcome {
            Some(ApprovalOutcome::Failed) => read.notice = Some(Notice::ApprovalFailed),
            Some(ApprovalOutcome::Approved | ApprovalOutcome::Executed(_)) => {
                read.landed.push(approval.signatory.clone());
            }
            None if through >= approval.last_valid => {
                read.notice = Some(Notice::ApprovalExpired);
            }
            None => read.kept.push(Sent {
                through: through.max(approval.through),
                ..approval.clone()
            }),
        }
    }
    Ok(read)
}

/// `call`'s session as `snapshot` shows its operation, with the approvals
/// `in_flight` from this device that no block shows yet. An operation
/// `prior` held a timepoint for that the network no longer holds ended,
/// executed or cancelled, and so did one a block records an approval in: the
/// session keeps what it knew of it, and takes no further approval.
async fn observed(
    client: &SubstrateClient,
    snapshot: &MultisigSnapshot,
    policy: &SubstrateMultisig,
    call: &[u8],
    calls: TransferCalls,
    prior: Option<&SubstrateSession>,
    in_flight: InFlight,
) -> Result<SubstrateSession, SpectraBridgeError> {
    let reserved = snapshot.pending.as_ref().map(|pending| Reserved {
        depositor: policy.address_of(&pending.depositor),
        deposit: pending.deposit,
    });
    let (timepoint, mut approvals, sent, ended) = match (&snapshot.pending, prior) {
        (Some(pending), _) => (
            Some((pending.height, pending.index)),
            approvals_of(policy, pending),
            in_flight.kept,
            false,
        ),
        (None, Some(prior)) if prior.timepoint.is_some() || prior.ended => {
            (prior.timepoint, prior.approvals.clone(), Vec::new(), true)
        }
        (None, _) if !in_flight.landed.is_empty() => (None, in_flight.landed, Vec::new(), true),
        (None, _) => (None, Vec::new(), in_flight.kept, false),
    };
    for approval in &sent {
        if !approvals.contains(&approval.signatory) {
            approvals.push(approval.signatory.clone());
        }
    }
    Ok(SubstrateSession {
        call: format!("0x{}", hex::encode(call)),
        calls,
        cost: quote(client, snapshot, policy, call, approvals.len(), timepoint).await?,
        timepoint,
        reserved,
        approvals,
        sent,
        execution: None,
        settled: prior.and_then(|prior| prior.settled.clone()),
        ended,
        notice: in_flight
            .notice
            .or_else(|| prior.and_then(|prior| prior.notice)),
    })
}

/// Refuse a transfer the runtime would turn away as `snapshot` has it, or
/// take and lose part of: one of the coin beyond what the account can spend
/// and keep its existential deposit, or leaving the recipient less than that
/// deposit; one of an asset as [`check_asset_transfer`] refuses a single
/// key's. The account pays no fee: the approvals' signatories do.
async fn require_payable(
    client: &SubstrateClient,
    snapshot: &MultisigSnapshot,
    account: &[u8; 32],
    transfer: &MultisigTransfer,
) -> Result<(), SpectraBridgeError> {
    let runtime = &snapshot.pinned.context.runtime;
    if let Some(id) = transfer.asset {
        let state = client
            .asset_transfer_state(&snapshot.pinned, id, account, &transfer.recipient)
            .await?;
        return Ok(check_asset_transfer(runtime, &state, transfer.amount)?);
    }
    let existential = runtime.existential_deposit;
    if transfer.amount > snapshot.balance.keep_alive_spendable(existential) {
        return Err(SpectraBridgeError::invalid(
            "The account cannot pay this and keep its existential deposit.",
        ));
    }
    let destination = client
        .pinned_balance(&snapshot.pinned, &transfer.recipient)
        .await?;
    if destination
        .free
        .checked_add(transfer.amount)
        .is_none_or(|total| total < existential)
    {
        return Err(SpectraBridgeError::invalid(
            "The recipient would hold less than the existential deposit.",
        ));
    }
    Ok(())
}

/// What one read of the network made of a session's approvals in flight.
enum Look {
    /// The executing approval's block, this one, shows the transfer
    /// succeeded.
    Executed(u64),
    /// No finalized block read holds the executing approval, and later ones
    /// still can: the last block read.
    Waiting(u64),
    /// The session as the network shows it now, and why an approval that was
    /// out came to nothing, where this read found it did.
    Current(Box<SubstrateSession>, Option<Notice>),
}

/// What signing reads from the network before an approval goes out.
enum Approval {
    /// The approval, built and not yet signed, and the session once it is
    /// out.
    Ready {
        prepared: Box<PreparedSubstrateTransaction>,
        timepoint: Option<Timepoint>,
        reserved: Option<Reserved>,
        /// The signatories approved once it is out, those in flight
        /// included; addresses.
        approvals: Vec<String>,
        /// The approvals sent before it that are still in flight.
        carried: Vec<Sent>,
        executes: bool,
        next: ApprovalCost,
        finalized: u64,
    },
    /// It would cost more than the review showed: the session as the network
    /// shows it now.
    Dearer(SubstrateSession),
}

impl WalletService {
    async fn substrate_endpoints(
        &self,
        chain: Chain,
    ) -> Result<Arc<Vec<String>>, SpectraBridgeError> {
        self.endpoints_for(chain, &[EndpointCapability::Verification])
            .await
    }

    /// A transfer from the account of the network's coin, or of the token
    /// `spend` names, one of the wallet's token list, that the runtime would
    /// accept now ([`require_payable`]).
    pub(super) async fn create_substrate(
        &self,
        wallet: &WalletState,
        spend: &MultisigSpend,
        open: &[StoredSession],
    ) -> Result<SessionBody, SpectraBridgeError> {
        let chain = wallet.chain_id;
        let policy = policy(wallet)?;
        let to = spend.to_address.trim();
        let recipient = crate::derivation::primitives::decode_ss58(to, chain.ss58_prefix())
            .map(|(_, key)| key)
            .map_err(|_| {
                SpectraBridgeError::refused(
                    "Not an address on %@: %@",
                    [chain.chain_display_name(), to],
                )
            })?;
        let (token, amount) = self.spent_units(wallet, spend).await?;
        if token.is_none()
            && chain.substrate_balance_bytes() == Some(8)
            && amount > u128::from(u64::MAX)
        {
            return Err(SpectraBridgeError::invalid("Invalid amount"));
        }
        let transfer = MultisigTransfer {
            recipient,
            amount,
            asset: token
                .map(|token| crate::service::network_tokens::asset_id(&token.contract))
                .transpose()?,
        };
        let account = policy.account_id();
        let (policy, account, transfer) = (&policy, &account, &transfer);
        let body = crate::api::http::race(
            &self.substrate_endpoints(chain).await?,
            |endpoint| async move {
                let client = SubstrateClient::new(Arc::new(vec![endpoint]));
                let pinned = client.pinned_runtime(chain).await?;
                let calls = pinned.transfer_calls(chain)?;
                let call = substrate::transfer_call(&calls, transfer)
                    .ok_or_else(|| SpectraBridgeError::failure("No asset transfers here"))?;
                let snapshot = client
                    .multisig_snapshot(pinned, chain, account, &substrate::call_hash(&call))
                    .await?;
                if snapshot.pallet.max_signatories < policy.signatories.len() as u32 {
                    return Err(SpectraBridgeError::invalid(
                        "The runtime takes fewer signatories than this account has.",
                    ));
                }
                require_payable(&client, &snapshot, account, transfer).await?;
                observed(
                    &client,
                    &snapshot,
                    policy,
                    &call,
                    calls,
                    None,
                    InFlight::default(),
                )
                .await
            },
        )
        .await?;
        if open.iter().any(
            |stored| matches!(&stored.body, SessionBody::Substrate(held) if held.call == body.call),
        ) {
            return Err(SpectraBridgeError::invalid(
                "An open session already makes this transfer.",
            ));
        }
        Ok(SessionBody::Substrate(body))
    }

    /// A transfer another signatory sent: its call, read under the runtime
    /// the network runs, with the approvals the network shows. A call an
    /// open session holds joins it, unless that session's executing
    /// approval is out, whose block alone tells what came of it.
    pub(super) async fn import_substrate(
        &self,
        wallet: &WalletState,
        open: Vec<StoredSession>,
        data: &str,
    ) -> Result<StoredSession, SpectraBridgeError> {
        let chain = wallet.chain_id;
        let policy = policy(wallet)?;
        let call = decode_call(data)?;
        let text = format!("0x{}", hex::encode(&call));
        let held = open.into_iter().find(
            |stored| matches!(&stored.body, SessionBody::Substrate(held) if held.call == text),
        );
        let held = match held {
            Some(stored) if matches!(&stored.body, SessionBody::Substrate(held) if held.execution.is_some()) =>
            {
                return Ok(stored);
            }
            held => held,
        };
        // Approvals sent from here may not have reached a block yet.
        let prior = match held.as_ref().map(|stored| &stored.body) {
            Some(SessionBody::Substrate(held)) => Some(held.clone()),
            _ => None,
        };
        let account = policy.account_id();
        let hash = substrate::call_hash(&call);
        let (policy, account, call, hash, prior) =
            (&policy, &account, &call, &hash, prior.as_ref());
        let session = crate::api::http::race(
            &self.substrate_endpoints(chain).await?,
            |endpoint| async move {
                let client = SubstrateClient::new(Arc::new(vec![endpoint]));
                let pinned = client.pinned_runtime(chain).await?;
                let calls = pinned.transfer_calls(chain)?;
                substrate::decode_transfer(call, &calls)?;
                let snapshot = client
                    .multisig_snapshot(pinned, chain, account, hash)
                    .await?;
                let in_flight = match prior {
                    Some(prior) => {
                        in_flight(&client, chain, &snapshot, policy, hash, &prior.sent).await?
                    }
                    None => InFlight::default(),
                };
                observed(&client, &snapshot, policy, call, calls, prior, in_flight).await
            },
        )
        .await?;
        Ok(match held {
            Some(mut stored) => {
                stored.body = SessionBody::Substrate(session);
                stored
            }
            None => StoredSession::new(wallet, SessionBody::Substrate(session)),
        })
    }

    /// Approve the session's transfer as `signer_wallet_id`, a wallet at one
    /// of the account's signatories: by its hash while approvals are short
    /// of the threshold, and with the transfer itself, which the runtime
    /// then executes, once this approval meets it. The approval is
    /// submitted from the signer's own account, and refused if it would
    /// cost more than the review showed; the session then shows what it
    /// costs now. Refused while the signatory's own approval, or the one
    /// that executes, is in flight: a refresh reads what came of it.
    pub(super) async fn sign_substrate(
        &self,
        wallet: &WalletState,
        stored: &mut StoredSession,
        signer_wallet_id: Option<String>,
        password: Option<zeroize::Zeroizing<String>>,
    ) -> Result<(), SpectraBridgeError> {
        let SessionBody::Substrate(session) = &stored.body else {
            return Err(SpectraBridgeError::failure("not a Substrate session"));
        };
        if session.execution.is_some() {
            return Err(SpectraBridgeError::InvalidInput {
                reason: executing(),
            });
        }
        if cancelled(session, &stored.cancellations) {
            return Err(SpectraBridgeError::InvalidInput {
                reason: cancelling(),
            });
        }
        let chain = wallet.chain_id;
        let signer_wallet_id = signer_wallet_id
            .ok_or_else(|| SpectraBridgeError::invalid("Name the wallet that signs."))?;
        let signer = self.stored_wallet(&signer_wallet_id).await?;
        let (policy, call, transfer) = read(wallet, session)?;
        let signatory = signer
            .address_on(chain)
            .filter(|_| signer.chain_id == chain && !signer.is_watch_only())
            .and_then(|address| {
                crate::derivation::primitives::decode_ss58(address, chain.ss58_prefix()).ok()
            })
            .map(|(_, key)| key)
            .filter(|key| policy.signatories.contains(key))
            .ok_or_else(|| {
                SpectraBridgeError::refused(
                    "%@ is not one of the account's signatories.",
                    [signer.name.as_str()],
                )
            })?;
        let sender = policy.address_of(&signatory);
        if session.sent.iter().any(|sent| sent.signatory == sender) {
            return Err(SpectraBridgeError::invalid(
                "This signatory already approved the transfer.",
            ));
        }
        let identity = self
            .resolve_send_identity(
                chain,
                &signer_wallet_id,
                password.as_deref().map(String::as_str),
            )
            .await?;
        let hash = substrate::call_hash(&call);
        let account = policy.account_id();
        let threshold = usize::from(policy.threshold);
        let (session_ref, policy_ref, call_ref, account_ref, sender_ref, transfer_ref) =
            (session, &policy, &call, &account, &sender, &transfer);
        let plan =
            crate::api::http::race(&self.substrate_endpoints(chain).await?, |endpoint| async move {
                let client = SubstrateClient::new(Arc::new(vec![endpoint]));
                let pinned = client.pinned_runtime(chain).await?;
                let snapshot = client
                    .multisig_snapshot(pinned, chain, account_ref, &hash)
                    .await?;
                let context = &snapshot.pinned.context;
                if snapshot.pinned.transfer_calls(chain)? != session_ref.calls {
                    return Err(SpectraBridgeError::invalid(
                        "The runtime changed since the transfer was built; build it again.",
                    ));
                }
                if snapshot.pallet.max_signatories < policy_ref.signatories.len() as u32 {
                    return Err(SpectraBridgeError::invalid(
                        "The runtime takes fewer signatories than this account has.",
                    ));
                }
                let (timepoint, approved) = match &snapshot.pending {
                    Some(pending) => (
                        Some((pending.height, pending.index)),
                        pending.approvals.clone(),
                    ),
                    // Approved before, yet nothing pending: the first
                    // approval is not in a block, or the operation ended.
                    None if session_ref.timepoint.is_some() || !session_ref.approvals.is_empty() => {
                        return Err(SpectraBridgeError::invalid(
                            "No approval of this transfer is pending: the first is not in a block yet, or the transfer was executed or cancelled.",
                        ));
                    }
                    None => (None, Vec::new()),
                };
                let already = approved.contains(&signatory);
                if already && approved.len() < threshold {
                    return Err(SpectraBridgeError::invalid(
                        "This signatory already approved the transfer.",
                    ));
                }
                let executes = approved.len() + usize::from(!already) >= threshold;
                if executes {
                    require_payable(&client, &snapshot, account_ref, transfer_ref).await?;
                }
                let (approval, reserve) = approval(
                    &client, &snapshot, policy_ref, &signatory, call_ref, executes, timepoint,
                )
                .await?;
                let prepared = crate::send::substrate::prepare_call(
                    &client, chain, sender_ref, &snapshot.pinned, approval, reserve,
                )
                .await?;
                // Approvals sent from here before this one that the
                // operation does not list yet.
                let mut approvals: Vec<String> = approved
                    .iter()
                    .map(|key| policy_ref.address_of(key))
                    .collect();
                let carried: Vec<Sent> = session_ref
                    .sent
                    .iter()
                    .filter(|sent| !approvals.contains(&sent.signatory))
                    .cloned()
                    .collect();
                if prepared.fee > session_ref.cost.fee || reserve > session_ref.cost.deposit {
                    return Ok(Approval::Dearer(
                        observed(
                            &client,
                            &snapshot,
                            policy_ref,
                            call_ref,
                            session_ref.calls,
                            Some(session_ref),
                            InFlight {
                                kept: carried,
                                ..InFlight::default()
                            },
                        )
                        .await?,
                    ));
                }
                if !already {
                    approvals.push(sender_ref.clone());
                }
                for sent in &carried {
                    if !approvals.contains(&sent.signatory) {
                        approvals.push(sent.signatory.clone());
                    }
                }
                let next = if executes {
                    ApprovalCost::default()
                } else {
                    quote(&client, &snapshot, policy_ref, call_ref, approvals.len(), timepoint)
                        .await?
                };
                Ok::<_, SpectraBridgeError>(Approval::Ready {
                    prepared: Box::new(prepared),
                    timepoint,
                    reserved: snapshot.pending.as_ref().map(|pending| Reserved {
                        depositor: policy_ref.address_of(&pending.depositor),
                        deposit: pending.deposit,
                    }),
                    approvals,
                    carried,
                    executes,
                    next,
                    finalized: context.finalized_number,
                })
            })
            .await?;
        let (prepared, timepoint, reserved, approvals, mut carried, executes, next, finalized) =
            match plan {
                Approval::Ready {
                    prepared,
                    timepoint,
                    reserved,
                    approvals,
                    carried,
                    executes,
                    next,
                    finalized,
                } => (
                    prepared, timepoint, reserved, approvals, carried, executes, next, finalized,
                ),
                Approval::Dearer(current) => {
                    stored.body = SessionBody::Substrate(current);
                    self.multisig_save(stored).await?;
                    return Err(SpectraBridgeError::invalid(
                        "The session is not the one reviewed; review it again.",
                    ));
                }
            };
        let key = zeroize::Zeroizing::new(hex::decode(identity.private_key_hex.as_str())?);
        let raw = prepared.sign(&key, &signatory)?;
        let last_valid = prepared.last_valid_block();
        let signed = format!("0x{}", hex::encode(&raw));
        let mut current = SubstrateSession {
            call: session.call.clone(),
            calls: session.calls,
            timepoint,
            reserved,
            approvals,
            cost: next,
            sent: Vec::new(),
            execution: None,
            settled: session.settled.clone(),
            ended: false,
            notice: None,
        };
        // The one that executes is read from its block's events; the others
        // from the operation's record, once a block holds them.
        if executes {
            let extrinsic = format!(
                "0x{}",
                hex::encode(crate::derivation::primitives::blake2b::<32>(&[&raw]))
            );
            current.execution = Some(Execution {
                extrinsic: extrinsic.clone(),
                signatory: sender,
                through: finalized,
                last_valid,
            });
            current.settled = None;
            // It spends from the account, so the session and its record
            // hold it before it is sent: one no node answered may land.
            self.require_broadcast_server(chain).await?;
            stored.body = SessionBody::Substrate(current);
            let submitted = self.multisig_view(wallet, stored).await?;
            self.multisig_save(stored).await?;
            self.submit_recorded(wallet, &submitted, SignedPayload::Hex(signed), extrinsic)
                .await?;
            return Ok(());
        }
        let extrinsic = SubstrateClient::new(
            self.endpoints_for(chain, &[EndpointCapability::Broadcast])
                .await?,
        )
        .submit_extrinsic_hex(&signed)
        .await?;
        carried.push(Sent {
            extrinsic,
            signatory: sender,
            through: finalized,
            nonce: prepared.nonce,
            last_valid,
        });
        current.sent = carried;
        stored.body = SessionBody::Substrate(current);
        Ok(())
    }

    /// Read what came of the session's approvals in flight from this
    /// device, from the network alone: no key, password or signature is
    /// needed. The executing approval is looked for in the finalized blocks
    /// after the last one read, and the transfer is sent once its block
    /// shows the call succeeded; until its last valid block is final
    /// without it, it stays out. Otherwise, and for the other approvals,
    /// the session takes the network's state, keeping those that may still
    /// land. Why an approval came to nothing stays on the session, and is
    /// returned by the read that found it. A cancellation sent from this
    /// device is in flight until the network no longer holds the operation.
    /// A session with nothing in flight is not read. What changed is saved.
    pub(super) async fn refresh_substrate(
        &self,
        wallet: &WalletState,
        stored: &mut StoredSession,
    ) -> Result<Option<SpectraBridgeError>, SpectraBridgeError> {
        let SessionBody::Substrate(session) = &stored.body else {
            return Ok(None);
        };
        let cancelling = cancelled(session, &stored.cancellations);
        if session.execution.is_none() && session.sent.is_empty() && !cancelling {
            return Ok(None);
        }
        let session = session.clone();
        let chain = wallet.chain_id;
        let (policy, call, _) = read(wallet, &session)?;
        let (account, hash) = (policy.account_id(), substrate::call_hash(&call));
        // The session without its executing approval, for when that
        // approval sent nothing.
        let base = SubstrateSession {
            approvals: session
                .approvals
                .iter()
                .filter(|address| {
                    session
                        .execution
                        .as_ref()
                        .is_none_or(|execution| execution.signatory != **address)
                })
                .cloned()
                .collect(),
            execution: None,
            ..session.clone()
        };
        let look = {
            let (session, base, policy, call, account, hash) =
                (&session, &base, &policy, &call, &account, &hash);
            crate::api::http::race(
                &self.substrate_endpoints(chain).await?,
                |endpoint| async move {
                    let client = SubstrateClient::new(Arc::new(vec![endpoint]));
                    let (mut outcome, mut settled) = (None, None);
                    if let Some(execution) = &session.execution {
                        let approving = signatory_key(policy, &execution.signatory)?;
                        let (found, through) = client
                            .approval_outcome(
                                None,
                                chain,
                                &execution.extrinsic,
                                account,
                                hash,
                                &approving,
                                execution.through,
                                OUTCOME_BLOCKS,
                            )
                            .await?;
                        match found {
                            Some(ApprovalOutcome::Executed(true)) => {
                                return Ok(Look::Executed(through));
                            }
                            None if through < execution.last_valid => {
                                return Ok(Look::Waiting(through));
                            }
                            found => {
                                settled = Some(Settled {
                                    extrinsic: execution.extrinsic.clone(),
                                    block: found.is_some().then_some(through),
                                    executed: false,
                                });
                                outcome = Some(found);
                            }
                        }
                    }
                    let pinned = client.pinned_runtime(chain).await?;
                    let snapshot = client
                        .multisig_snapshot(pinned, chain, account, hash)
                        .await?;
                    let in_flight =
                        in_flight(&client, chain, &snapshot, policy, hash, &session.sent).await?;
                    let (prior, notice) = match outcome {
                        None => (Some(base), in_flight.notice),
                        // The pallet ended the operation and dispatched its
                        // call, which failed: it starts again.
                        Some(Some(ApprovalOutcome::Executed(_))) => {
                            (None, Some(Notice::TransferRefused))
                        }
                        // The operation ended otherwise, executed or
                        // cancelled: the session shows it so.
                        Some(_) if snapshot.pending.is_none() => (Some(base), None),
                        // Every block that could hold it is finalized
                        // without it.
                        Some(None) => (Some(base), Some(Notice::ExecutionExpired)),
                        Some(Some(ApprovalOutcome::Failed | ApprovalOutcome::Approved)) => {
                            (Some(base), Some(Notice::NotExecuted))
                        }
                    };
                    // A runtime that changed since is refused at the next
                    // approval.
                    let mut current = observed(
                        &client,
                        &snapshot,
                        policy,
                        call,
                        session.calls,
                        prior,
                        in_flight,
                    )
                    .await?;
                    current.notice = notice.or(current.notice);
                    current.settled = settled.or(current.settled);
                    Ok::<_, SpectraBridgeError>(Look::Current(Box::new(current), notice))
                },
            )
            .await?
        };
        let (updated, submitted, notice) = match look {
            Look::Executed(block) => {
                let extrinsic = session
                    .execution
                    .as_ref()
                    .map(|execution| execution.extrinsic.clone());
                (
                    SubstrateSession {
                        execution: None,
                        reserved: None,
                        settled: extrinsic.clone().map(|extrinsic| Settled {
                            extrinsic,
                            block: Some(block),
                            executed: true,
                        }),
                        ..session.clone()
                    },
                    extrinsic,
                    None,
                )
            }
            Look::Waiting(through) => {
                let mut waiting = session.clone();
                if let Some(execution) = &mut waiting.execution {
                    execution.through = through;
                }
                (waiting, None, None)
            }
            Look::Current(current, notice) => (*current, None, notice),
        };
        if updated != session || submitted.is_some() {
            stored.body = SessionBody::Substrate(updated);
            if submitted.is_some() {
                stored.submitted_txid = submitted;
            }
            self.multisig_save(stored).await?;
        }
        Ok(notice.map(|notice| SpectraBridgeError::InvalidInput {
            reason: notice.message(),
        }))
    }

    /// What cancelling the session's operation takes now, read from one
    /// node: the operation's deposit, its timepoint and the call that ends
    /// it. Refused while the approval that executes the transfer is out,
    /// where the network holds no operation, and for any signatory but the
    /// one that reserved its deposit.
    async fn cancellation(
        &self,
        wallet: &WalletState,
        session: &SubstrateSession,
        sender: &str,
        client: &SubstrateClient,
    ) -> Result<Cancellation, SpectraBridgeError> {
        if session.execution.is_some() {
            return Err(SpectraBridgeError::InvalidInput {
                reason: executing(),
            });
        }
        let chain = wallet.chain_id;
        let (policy, call, _) = read(wallet, session)?;
        let hash = substrate::call_hash(&call);
        let pinned = client.pinned_runtime(chain).await?;
        let snapshot = client
            .multisig_snapshot(pinned, chain, &policy.account_id(), &hash)
            .await?;
        let pending = snapshot.pending.ok_or_else(|| {
            SpectraBridgeError::invalid(
                "No approval of this transfer is pending: the first is not in a block yet, or the transfer was executed or cancelled.",
            )
        })?;
        let depositor = policy.address_of(&pending.depositor);
        if depositor != sender {
            return Err(SpectraBridgeError::refused(
                "Only %@, whose approval came first, can cancel this transfer.",
                [depositor],
            ));
        }
        let timepoint = (pending.height, pending.index);
        Ok(Cancellation {
            call: substrate::cancel_as_multi(
                &snapshot.pallet,
                policy.threshold,
                &policy.others(&pending.depositor),
                timepoint,
                &hash,
            ),
            timepoint,
            deposit: pending.deposit,
            pinned: snapshot.pinned,
        })
    }

    /// Before a cancellation is signed, and before it is first broadcast:
    /// the pallet would still take it, for the deposit reviewed.
    pub(in crate::service) async fn validate_multisig_cancellation(
        &self,
        stored: &StoredSend,
    ) -> Result<(), SpectraBridgeError> {
        let (
            Some(WalletOperation::CancelMultisig {
                session_id,
                deposit,
                ..
            }),
            PreparedPayload::Substrate(prepared),
        ) = (&stored.view.operation, &stored.prepared)
        else {
            return Ok(());
        };
        let held = self.multisig_load(session_id).await?;
        let (wallet, _) = self.multisig_wallet(&held.wallet_id).await?;
        let SessionBody::Substrate(session) = &held.body else {
            return Err(SpectraBridgeError::failure("not a Substrate session"));
        };
        let decimals = u32::from(wallet.chain_id.native_decimals());
        let (wallet, sender) = (&wallet, &stored.view.sender);
        let endpoints = self.substrate_endpoints(wallet.chain_id).await?;
        crate::api::http::race(&endpoints, |endpoint| async move {
            let client = SubstrateClient::new(Arc::new(vec![endpoint]));
            let now = self.cancellation(wallet, session, sender, &client).await?;
            if now.call != prepared.call_data
                || crate::amount::decimal::from_units(now.deposit, decimals) != *deposit
            {
                return Err(SpectraBridgeError::invalid(
                    "The transfer's approvals changed; build the cancellation and review it again.",
                ));
            }
            Ok(())
        })
        .await
    }

    /// The artifact [`Self::build_multisig_cancellation`] answers.
    async fn build_cancellation(
        &self,
        session_id: &str,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let mut held = self.multisig_load(session_id).await?;
        let (wallet, _) = self.multisig_wallet(&held.wallet_id).await?;
        if !matches!(held.body, SessionBody::Substrate(_)) {
            return Err(SpectraBridgeError::invalid(
                "Only a Substrate multisig's approvals can be cancelled.",
            ));
        }
        if held.submitted_txid.is_some() {
            return Err(SpectraBridgeError::invalid(
                "This session was already submitted.",
            ));
        }
        if let Some(notice) = self.multisig_refresh(&wallet, &mut held).await? {
            return Err(notice);
        }
        // One that cannot be reviewed is refused.
        let shown = self.multisig_view(&wallet, &held).await?;
        let SessionBody::Substrate(session) = &held.body else {
            return Err(SpectraBridgeError::failure("not a Substrate session"));
        };
        if session.execution.is_some() {
            return Err(SpectraBridgeError::InvalidInput {
                reason: executing(),
            });
        }
        if cancelled(session, &held.cancellations) {
            return Err(SpectraBridgeError::InvalidInput {
                reason: cancelling(),
            });
        }
        let depositor = session.reserved.as_ref().map(|held| &held.depositor);
        let canceller = match (&shown.canceller_wallet_id, depositor) {
            (Some(id), _) => self.stored_wallet(id).await?,
            (None, Some(depositor)) if !session.ended => {
                return Err(SpectraBridgeError::refused(
                    "Only %@, whose approval came first, can cancel this transfer.",
                    [depositor],
                ));
            }
            _ => {
                return Err(SpectraBridgeError::invalid(
                    "No approval of this transfer is pending: the first is not in a block yet, or the transfer was executed or cancelled.",
                ));
            }
        };
        let chain = wallet.chain_id;
        let sender = canceller
            .address_on(chain)
            .ok_or_else(|| SpectraBridgeError::failure("Wallet has no address on this network"))?;
        let wallet = &wallet;
        let endpoints = self.substrate_endpoints(chain).await?;
        let (cancellation, prepared) = crate::api::http::race(&endpoints, |endpoint| async move {
            let client = SubstrateClient::new(Arc::new(vec![endpoint]));
            let cancellation = self.cancellation(wallet, session, sender, &client).await?;
            let prepared = crate::send::substrate::prepare_call(
                &client,
                chain,
                sender,
                &cancellation.pinned,
                cancellation.call.clone(),
                0,
            )
            .await?;
            Ok::<_, SpectraBridgeError>((cancellation, prepared))
        })
        .await?;
        let decimals = u32::from(chain.native_decimals());
        let deposit = crate::amount::decimal::from_units(cancellation.deposit, decimals);
        let mut request = super::coin_request(&canceller.id, chain, sender.to_string());
        request.amount_str = deposit.clone();
        request.fee_amount = Some(crate::amount::decimal::from_units(prepared.fee, decimals));
        self.save_prepared_send(NewArtifact {
            sender: sender.to_string(),
            asset: chain.coin_symbol().into(),
            symbol: chain.coin_symbol().into(),
            staking: None,
            operation: Some(WalletOperation::CancelMultisig {
                session_id: held.id.clone(),
                account: policy(wallet)?.address(),
                transaction: shown.transaction_id,
                timepoint: sequence(cancellation.timepoint),
                deposit,
            }),
            review: SendArtifactReview::default(),
            signing_payload_hex: hex::encode(prepared.signing_payload()?),
            request,
            prepared: PreparedPayload::Substrate(prepared),
        })
        .await
    }
}

/// The call that ends an operation, as one node shows the operation now.
struct Cancellation {
    call: Vec<u8>,
    timepoint: Timepoint,
    deposit: u128,
    pinned: crate::api::substrate_json_rpc::PinnedRuntime,
}

#[uniffi::export(async_runtime = "tokio")]
impl WalletService {
    /// The transaction that ends the transfer a Substrate multisig's session
    /// waits to have approved, from the signatory whose approval came first
    /// ([`MultisigSession::canceller_wallet_id`]): the approvals given are
    /// gone and that signatory's deposit returns. Prepared and stored like
    /// any send, its review stating the fee and the deposit, to be signed
    /// and broadcast through the same stages.
    pub async fn build_multisig_cancellation(
        &self,
        session_id: String,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move { this.build_cancellation(&session_id).await }).await
    }
}

#[cfg(test)]
#[path = "../tests/multisig_substrate.rs"]
mod tests;
