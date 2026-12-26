//! The CBOR Cardano's transactions, native scripts and CIP-8 signatures are
//! written in: definite lengths, each head as short as its number allows,
//! and a map's entries in the order given. Each function writes one item.

/// An item's head: its major type and its value, length or count.
fn head(major: u8, argument: u64) -> Vec<u8> {
    let major = major << 5;
    match argument {
        0..=23 => vec![major | argument as u8],
        24..=0xff => vec![major | 24, argument as u8],
        0x100..=0xffff => [&[major | 25][..], &(argument as u16).to_be_bytes()].concat(),
        0x1_0000..=0xffff_ffff => [&[major | 26][..], &(argument as u32).to_be_bytes()].concat(),
        _ => [&[major | 27][..], &argument.to_be_bytes()].concat(),
    }
}

pub(crate) fn uint(value: u64) -> Vec<u8> {
    head(0, value)
}

/// A number of either sign: one below zero is written as how far below -1 it
/// is.
pub(crate) fn int(value: i64) -> Vec<u8> {
    if value < 0 {
        head(1, !value as u64)
    } else {
        head(0, value as u64)
    }
}

pub(crate) fn bytes(value: &[u8]) -> Vec<u8> {
    [&head(2, value.len() as u64)[..], value].concat()
}

pub(crate) fn text(value: &str) -> Vec<u8> {
    [&head(3, value.len() as u64)[..], value.as_bytes()].concat()
}

pub(crate) fn array(items: &[Vec<u8>]) -> Vec<u8> {
    let mut out = head(4, items.len() as u64);
    out.extend(items.iter().flatten());
    out
}

/// A set, an array under tag 258.
pub(crate) fn set(items: &[Vec<u8>]) -> Vec<u8> {
    [head(6, 258), array(items)].concat()
}

pub(crate) fn map(entries: &[(Vec<u8>, Vec<u8>)]) -> Vec<u8> {
    let mut out = head(5, entries.len() as u64);
    out.extend(
        entries
            .iter()
            .flat_map(|(key, value)| key.iter().chain(value)),
    );
    out
}

pub(crate) fn boolean(value: bool) -> Vec<u8> {
    head(7, if value { 21 } else { 20 })
}

pub(crate) fn null() -> Vec<u8> {
    head(7, 22)
}

#[cfg(test)]
#[path = "tests/cardano_cbor.rs"]
mod tests;
