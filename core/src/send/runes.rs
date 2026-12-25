//! Runes, ord's fungible tokens on Bitcoin: the id a rune is known by, the
//! runestone a transfer of one carries, and the places the transaction that
//! etched one gave it. A runestone is an output
//! `OP_RETURN OP_13 <payload>`, its payload LEB128 integers: tagged fields,
//! then edicts that move amounts of runes to outputs. Every rune its inputs
//! hold that no edict moves goes to the output its pointer names, or to the
//! first output that is not an `OP_RETURN` when it names none. A runestone
//! the protocol cannot read (a cenotaph) burns every rune its inputs hold,
//! so core writes only the one form a transfer needs.

/// A rune's id: the block it was etched in and its transaction's index
/// there, written `<block>:<tx>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct RuneId {
    pub block: u64,
    pub tx: u32,
}

impl RuneId {
    /// `text` as a rune's id: two canonical decimals, the block past the
    /// genesis block's zero.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let (block, tx) = text.trim().split_once(':')?;
        let canonical = |t: &str| {
            !t.is_empty()
                && t.bytes().all(|b| b.is_ascii_digit())
                && (t == "0" || !t.starts_with('0'))
        };
        if !canonical(block) || !canonical(tx) {
            return None;
        }
        let id = Self {
            block: block.parse().ok()?,
            tx: tx.parse().ok()?,
        };
        (id.block > 0).then_some(id)
    }
}

impl std::fmt::Display for RuneId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.block, self.tx)
    }
}

/// UNCOMMON•GOODS, the one rune no transaction etched: the protocol holds it
/// from its start, of no places.
pub(crate) const UNETCHED: RuneId = RuneId { block: 1, tx: 0 };

/// The tag after which a runestone's integers are edicts.
const BODY: u128 = 0;
/// The tag of a rune's places, and the most it can have.
const DIVISIBILITY: u128 = 1;
const MAX_DIVISIBILITY: u128 = 38;
/// The tag of the flags, whose first says that the runestone etches a rune.
const FLAGS: u128 = 2;
const ETCHING: u128 = 1;
/// The tag of the output that receives every rune no edict moves.
const POINTER: u128 = 22;

/// The runestone of a transfer: `amount` of `rune`, in its smallest unit,
/// to output `output`, and every other rune the inputs hold to output
/// `pointer`. Its payload is at most 46 bytes, one direct push.
pub(crate) fn transfer_runestone(rune: RuneId, amount: u128, output: u32, pointer: u32) -> Vec<u8> {
    let mut payload = Vec::new();
    for n in [
        POINTER,
        u128::from(pointer),
        BODY,
        u128::from(rune.block),
        u128::from(rune.tx),
        amount,
        u128::from(output),
    ] {
        super::leb128::write(n, &mut payload);
    }
    let mut script = vec![0x6a, 0x5d, payload.len() as u8];
    script.extend(payload);
    script
}

/// The places of the rune `transaction` etches, as ord reads them
/// (`Runestone::decipher`): its first output that is a runestone, whose
/// pushes together are the integers, each field's first value its own, and a
/// rune that names no places, or more than there can be, of none. `None`
/// where it etches no rune, or its runestone cannot be read; a rune etched
/// by one ord reads but refuses is one nobody holds.
pub(crate) fn etched_divisibility(transaction: &bitcoin::Transaction) -> Option<u8> {
    use bitcoin::opcodes::all::{OP_PUSHNUM_13, OP_RETURN};
    use bitcoin::script::Instruction;
    let pushes = transaction.output.iter().find_map(|output| {
        let mut script = output.script_pubkey.instructions();
        let opens = script.next() == Some(Ok(Instruction::Op(OP_RETURN)))
            && script.next() == Some(Ok(Instruction::Op(OP_PUSHNUM_13)));
        opens.then_some(script)
    })?;
    let mut payload = Vec::new();
    for push in pushes {
        match push {
            Ok(Instruction::PushBytes(bytes)) => payload.extend_from_slice(bytes.as_bytes()),
            _ => return None,
        }
    }
    let mut rest = payload.as_slice();
    let mut integers = Vec::new();
    while !rest.is_empty() {
        integers.push(super::leb128::read_u128(&mut rest).ok()?);
    }
    let field = |tag: u128| {
        integers
            .as_chunks::<2>()
            .0
            .iter()
            .take_while(|pair| pair[0] != BODY)
            .find(|pair| pair[0] == tag)
            .map(|pair| pair[1])
    };
    if field(FLAGS)? & ETCHING == 0 {
        return None;
    }
    Some(match field(DIVISIBILITY) {
        Some(places) if places <= MAX_DIVISIBILITY => places as u8,
        _ => 0,
    })
}

#[cfg(test)]
#[path = "tests/runes.rs"]
mod tests;
