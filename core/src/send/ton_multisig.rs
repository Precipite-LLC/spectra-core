//! TON's multisig v2 contract (ton-blockchain/multisig-contract-v2): its
//! signers propose an order, a dictionary of actions, which the multisig
//! deploys as an Order contract at an address derived from its number; the
//! signers approve the order there, and the approval that meets the
//! threshold sends it back to the multisig, which executes it. Approvals
//! are internal messages from each signer's own wallet.
//!
//! The orders Spectra writes and reads hold one action: a payment from the
//! multisig, sent in mode 3, of TON or of a jetton out of the multisig's own
//! jetton wallet; or the multisig's new threshold, signers and proposers
//! (`update_multisig_params`). An order read from the network is decoded and
//! written again; one that does not come out the same is refused.
//!
//! The multisig executes an order only while the signers it was proposed
//! under are still its own, and only if the approvals gathered meet its
//! threshold then (`op::execute` in `contracts/multisig.func`). The Order
//! contract has marked itself executed by that time, so an order the
//! multisig turns away is spent: changing the signers, or raising the
//! threshold, ends every order already proposed.

use crate::derivation::ton_cell::{Cell, CellReader, dictionary, single_entry_dictionary};
use crate::send::error::SendError;
use crate::send::ton::{
    JETTON_ATTACHED_NANOTONS, OP_JETTON_TRANSFER, comment_cell, internal_message,
    jetton_transfer_body,
};

/// The multisig contract's code hash (v2, as deployed by its UI).
pub(crate) const MULTISIG_CODE_HASH: &str =
    "d3d14da9a627f0ec3533341829762af92b9540b21bf03665fac09c2b46eabbac";
/// The Order contract's code, which its state names as a library.
const ORDER_CODE_HASH: &str = "6305a8061c856c2ccf05dcb0df5815c71475870567cab5f049e340bcf59251f3";

const OP_NEW_ORDER: u64 = 0xf718_510f;
const OP_APPROVE: u64 = 0xa762_230f;
const ACTION_SEND_MESSAGE: u64 = 0xf138_1e5b;
const ACTION_UPDATE_PARAMS: u64 = 0x1d0c_fbd3;
/// The mode an order's transfer is sent in: pay fees apart, ignore errors.
const SEND_MODE: u64 = 3;

/// The query id of an order's jetton transfer. An order is written before it
/// has a number, so it has none of its own to give.
pub(crate) const JETTON_QUERY_ID: u64 = 0;

/// A standard address: workchain and account.
pub(crate) type TonAccount = (i8, [u8; 32]);

fn unread() -> SendError {
    SendError::invalid("The order is not a payment or a change of signers as Spectra writes one.")
}

/// A multisig's data: the next order's number, the threshold, its signers
/// by index, its proposers by index, and whether orders may take any number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MultisigData {
    pub next_order_seqno: u64,
    pub threshold: u8,
    pub signers: Vec<TonAccount>,
    pub proposers: Vec<TonAccount>,
    pub allow_arbitrary_seqno: bool,
}

/// An index-keyed dictionary of addresses, its keys 0, 1, ….
fn addresses(dict: &Cell) -> Result<Vec<TonAccount>, SendError> {
    let mut entries = dictionary(dict, 8)?;
    entries.sort_by_key(|(key, _)| *key);
    entries
        .into_iter()
        .enumerate()
        .map(|(index, (key, mut value))| {
            if key != index as u64 {
                return Err(SendError::invalid("A signer index is missing."));
            }
            let address = value.address()?;
            value.end()?;
            Ok(address)
        })
        .collect()
}

/// The dictionary [`addresses`] reads, of one address or more, each label in
/// the shortest form as TON's serializer writes it.
fn address_dictionary(accounts: &[TonAccount]) -> Result<Cell, SendError> {
    /// The edge of `entries`, whose keys have `n` bits still untold.
    fn edge(entries: &[(u8, &TonAccount)], n: usize) -> Result<Cell, SendError> {
        let ([(first, account), ..], [.., (last, _)]) = (entries, entries) else {
            return Err(unread());
        };
        let told = |key: u8| u16::from(key) & ((1 << n) - 1);
        // Keys ascend, so what the first and last share, all share.
        let differing = 16 - (told(*first) ^ told(*last)).leading_zeros() as usize;
        let length = n - differing;
        let label = u64::from(told(*first) >> differing);
        let width = (usize::BITS - n.leading_zeros()) as usize;
        let (short, long) = (2 + 2 * length, 2 + width + length);
        let mut cell = Cell::default();
        if (label == 0 || label == (1 << length) - 1) && 3 + width < short.min(long) {
            cell.uint(0b11, 2)?
                .uint(u64::from(label != 0), 1)?
                .uint(length as u64, width)?;
        } else if long < short {
            cell.uint(0b10, 2)?
                .uint(length as u64, width)?
                .uint(label, length)?;
        } else {
            cell.uint(0, 1)?;
            for _ in 0..length {
                cell.uint(1, 1)?;
            }
            cell.uint(0, 1)?.uint(label, length)?;
        }
        if differing == 0 {
            cell.address(account.0, &account.1)?;
            return Ok(cell);
        }
        let ones = entries.partition_point(|(key, _)| key >> (differing - 1) & 1 == 0);
        let (left, right) = entries.split_at(ones);
        cell.reference(edge(left, differing - 1)?)?
            .reference(edge(right, differing - 1)?)?;
        Ok(cell)
    }
    let entries = accounts
        .iter()
        .enumerate()
        .map(|(index, account)| Ok((u8::try_from(index).map_err(|_| unread())?, account)))
        .collect::<Result<Vec<_>, SendError>>()?;
    edge(&entries, 8)
}

impl MultisigData {
    pub(crate) fn parse(data: &Cell) -> Result<Self, SendError> {
        let mut reader = data.reader();
        let next_order_seqno = reader.uint256_as_u64()?;
        let threshold = reader.uint(8)? as u8;
        let signers = addresses(reader.reference()?)?;
        let signers_num = reader.uint(8)? as usize;
        let proposers = reader
            .maybe_reference()?
            .map(addresses)
            .transpose()?
            .unwrap_or_default();
        let allow_arbitrary_seqno = reader.bit()?;
        reader.end()?;
        if signers_num != signers.len() || threshold == 0 || usize::from(threshold) > signers.len()
        {
            return Err(SendError::invalid(
                "The multisig's signers are inconsistent.",
            ));
        }
        Ok(Self {
            next_order_seqno,
            threshold,
            signers,
            proposers,
            allow_arbitrary_seqno,
        })
    }
}

/// An order's state once its multisig deployed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OrderState {
    pub threshold: u8,
    pub sent_for_execution: bool,
    pub signers: Vec<TonAccount>,
    /// The signers who approved, by index.
    pub approvals: Vec<u8>,
    pub expiration: u64,
    pub order: Cell,
}

impl OrderState {
    /// An order's data, refused unless it is `multisig`'s order `seqno`;
    /// `None` while the multisig has not initialized it.
    pub(crate) fn parse(
        data: &Cell,
        multisig: &TonAccount,
        seqno: u64,
    ) -> Result<Option<Self>, SendError> {
        let mut reader = data.reader();
        if reader.address()? != *multisig || reader.uint256_as_u64()? != seqno {
            return Err(SendError::invalid(
                "The order belongs to another multisig or number.",
            ));
        }
        if reader.remaining_bits() == 0 {
            reader.end()?;
            return Ok(None);
        }
        let threshold = reader.uint(8)? as u8;
        let sent_for_execution = reader.bit()?;
        let signers = addresses(reader.reference()?)?;
        let mask: [u8; 32] = reader.bytes()?;
        let approvals_num = reader.uint(8)?;
        let expiration = reader.uint(48)?;
        let order = reader.reference()?.clone();
        reader.end()?;
        let approvals: Vec<u8> = (0..=255u8)
            .filter(|index| mask[31 - usize::from(*index) / 8] >> (index % 8) & 1 == 1)
            .collect();
        if approvals.len() as u64 != approvals_num
            || approvals
                .iter()
                .any(|index| usize::from(*index) >= signers.len())
        {
            return Err(SendError::invalid(
                "The order's approvals are inconsistent.",
            ));
        }
        Ok(Some(Self {
            threshold,
            sent_for_execution,
            signers,
            approvals,
            expiration,
            order,
        }))
    }
}

/// The one action an order has the multisig take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TonOrder {
    Transfer(TonTransferOrder),
    Jetton(TonJettonOrder),
    Parameters(TonParameters),
}

/// A transfer of TON from the multisig.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TonTransferOrder {
    pub destination: TonAccount,
    pub bounce: bool,
    pub nanotons: u64,
    pub comment: Option<String>,
}

/// A transfer of a jetton from the multisig, asked of the jetton wallet the
/// order names. Which jetton that wallet holds, and for whom, the order does
/// not say: the caller proves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TonJettonOrder {
    /// The multisig's jetton wallet.
    pub wallet: TonAccount,
    pub recipient: TonAccount,
    /// Where what is left of the TON attached goes back to.
    pub response: TonAccount,
    pub amount: u128,
    pub comment: Option<String>,
}

/// The parameters an order gives the multisig, in place of all it has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TonParameters {
    pub threshold: u8,
    pub signers: Vec<TonAccount>,
    pub proposers: Vec<TonAccount>,
}

/// An order of one action, under index 0.
fn order_of(action: Cell) -> Result<Cell, SendError> {
    let mut value = Cell::default();
    value.reference(action)?;
    Ok(single_entry_dictionary(8, 0, value)?)
}

/// The order that sends `message`: `send_message` in mode 3.
fn sending(message: Cell) -> Result<Cell, SendError> {
    let mut action = Cell::default();
    action
        .uint(ACTION_SEND_MESSAGE, 32)?
        .uint(SEND_MODE, 8)?
        .reference(message)?;
    order_of(action)
}

fn comment_of(comment: Option<&str>) -> Result<Option<Cell>, SendError> {
    comment
        .filter(|text| !text.is_empty())
        .map(comment_cell)
        .transpose()
}

/// The text of a comment's cell and those it goes on in.
fn read_comment(mut body: CellReader<'_>) -> Result<String, SendError> {
    if body.uint(32)? != 0 {
        return Err(unread());
    }
    let mut text = Vec::new();
    loop {
        if !body.remaining_bits().is_multiple_of(8) {
            return Err(unread());
        }
        while body.remaining_bits() > 0 {
            text.push(body.uint(8)? as u8);
        }
        match body.reference() {
            Ok(next) => body = next.reader(),
            Err(_) => break,
        }
    }
    String::from_utf8(text).map_err(|_| unread())
}

impl TonTransferOrder {
    pub(crate) fn order(&self) -> Result<Cell, SendError> {
        let (workchain, account) = &self.destination;
        sending(internal_message(
            *workchain,
            account,
            self.bounce,
            self.nanotons,
            comment_of(self.comment.as_deref())?,
        )?)
    }
}

impl TonJettonOrder {
    /// The order, its message the one a single-key send's wallet sends
    /// ([`crate::send::ton::build_jetton_transfer`]) but for its query id.
    pub(crate) fn order(&self) -> Result<Cell, SendError> {
        let body = jetton_transfer_body(
            JETTON_QUERY_ID,
            self.amount,
            (self.recipient.0, &self.recipient.1),
            (self.response.0, &self.response.1),
            self.comment.as_deref(),
        )?;
        sending(internal_message(
            self.wallet.0,
            &self.wallet.1,
            true,
            JETTON_ATTACHED_NANOTONS,
            Some(body),
        )?)
    }
}

impl TonParameters {
    pub(crate) fn order(&self) -> Result<Cell, SendError> {
        let mut action = Cell::default();
        action
            .uint(ACTION_UPDATE_PARAMS, 32)?
            .uint(u64::from(self.threshold), 8)?
            .reference(address_dictionary(&self.signers)?)?;
        if self.proposers.is_empty() {
            action.uint(0, 1)?;
        } else {
            action
                .uint(1, 1)?
                .reference(address_dictionary(&self.proposers)?)?;
        }
        order_of(action)
    }
}

impl TonOrder {
    pub(crate) fn order(&self) -> Result<Cell, SendError> {
        match self {
            Self::Transfer(transfer) => transfer.order(),
            Self::Jetton(transfer) => transfer.order(),
            Self::Parameters(parameters) => parameters.order(),
        }
    }

    /// `order` as the one action it takes; refused unless it encodes back to
    /// the same cell.
    pub(crate) fn decode(order: &Cell) -> Result<Self, SendError> {
        let decoded = Self::read(order).map_err(|_| unread())?;
        if decoded.order()?.hash_depth().0 != order.hash_depth().0 {
            return Err(unread());
        }
        Ok(decoded)
    }

    /// `order`'s fields. What they leave out, encoding them again shows.
    fn read(order: &Cell) -> Result<Self, SendError> {
        let entries = dictionary(order, 8)?;
        let [(0, value)] = entries.as_slice() else {
            return Err(unread());
        };
        let mut action = value.clone().reference()?.reader();
        match action.uint(32)? {
            ACTION_SEND_MESSAGE => {
                action.uint(8)?;
                Self::read_message(action.reference()?.reader())
            }
            ACTION_UPDATE_PARAMS => Ok(Self::Parameters(TonParameters {
                threshold: action.uint(8)? as u8,
                signers: addresses(action.reference()?)?,
                proposers: action
                    .maybe_reference()?
                    .map(addresses)
                    .transpose()?
                    .unwrap_or_default(),
            })),
            _ => Err(unread()),
        }
    }

    fn read_message(mut message: CellReader<'_>) -> Result<Self, SendError> {
        // int_msg_info, and ihr_disabled.
        message.uint(2)?;
        let bounce = message.bit()?;
        // Not bounced, and no source.
        message.uint(3)?;
        let destination = message.address()?;
        let nanotons = u64::try_from(message.coins()?).map_err(|_| unread())?;
        // No extra currencies, fees, creation time, nor state.
        message.bit()?;
        message.coins()?;
        message.coins()?;
        message.uint(64)?;
        message.uint(32)?;
        message.bit()?;
        let mut body = if message.bit()? {
            message.reference()?.reader()
        } else {
            message
        };
        if body.remaining_bits() == 0 {
            return Ok(Self::Transfer(TonTransferOrder {
                destination,
                bounce,
                nanotons,
                comment: None,
            }));
        }
        let comment = body.clone();
        if body.uint(32)? != OP_JETTON_TRANSFER {
            return Ok(Self::Transfer(TonTransferOrder {
                destination,
                bounce,
                nanotons,
                comment: Some(read_comment(comment)?),
            }));
        }
        body.uint(64)?;
        let amount = body.coins()?;
        let recipient = body.address()?;
        let response = body.address()?;
        // No custom payload, and what is forwarded.
        body.bit()?;
        body.coins()?;
        Ok(Self::Jetton(TonJettonOrder {
            wallet: destination,
            recipient,
            response,
            amount,
            comment: body
                .maybe_reference()?
                .map(|comment| read_comment(comment.reader()))
                .transpose()?,
        }))
    }
}

/// The address of `multisig`'s order `seqno`: the hash of its state, the
/// Order code by library and the multisig and number as its data, on the
/// basic workchain.
pub(crate) fn order_address(multisig: &TonAccount, seqno: u64) -> Result<TonAccount, SendError> {
    let code_hash: [u8; 32] = hex::decode(ORDER_CODE_HASH)
        .expect("constant")
        .try_into()
        .expect("32 bytes");
    let mut data = Cell::default();
    data.address(multisig.0, &multisig.1)?
        .uint(0, 64)?
        .uint(0, 64)?
        .uint(0, 64)?
        .uint(seqno, 64)?;
    let mut state = Cell::default();
    state
        .uint(0, 2)?
        .uint(1, 1)?
        .reference(Cell::library(&code_hash)?)?
        .uint(1, 1)?
        .reference(data)?
        .uint(0, 1)?;
    Ok((0, state.hash_depth().0))
}

/// A signer's proposal of `order` as number `seqno`, which counts as its
/// approval.
pub(crate) fn new_order(
    query_id: u64,
    seqno: u64,
    signer_index: u8,
    expiration: u64,
    order: Cell,
) -> Result<Cell, SendError> {
    let mut body = Cell::default();
    body.uint(OP_NEW_ORDER, 32)?
        .uint(query_id, 64)?
        .uint(0, 64)?
        .uint(0, 64)?
        .uint(0, 64)?
        .uint(seqno, 64)?
        .uint(1, 1)?
        .uint(u64::from(signer_index), 8)?
        .uint(expiration, 48)?
        .reference(order)?;
    Ok(body)
}

/// A signer's approval of the order it is sent to.
pub(crate) fn approve(query_id: u64, signer_index: u8) -> Result<Cell, SendError> {
    let mut body = Cell::default();
    body.uint(OP_APPROVE, 32)?
        .uint(query_id, 64)?
        .uint(u64::from(signer_index), 8)?;
    Ok(body)
}

#[cfg(test)]
#[path = "tests/ton_multisig.rs"]
mod tests;
