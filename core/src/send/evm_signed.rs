//! A signed EVM transaction read back from its bytes: its network, nonce and
//! fees, what it calls, and the account its signature recovers to. The bytes are a node's
//! answer, or rebuilt from the fields a node gives for a hash
//! (`eth_getTransactionByHash`); only bytes that hash to the transaction's
//! hash say anything about it. Signing is [`super::evm`]'s.
//!
//! Read: legacy transactions signed under EIP-155, EIP-2930 (type 1),
//! EIP-1559 (type 2) and EIP-7702 (type 4). A legacy transaction signed
//! without a chain id names no network, and a blob transaction (type 3) is
//! never a wallet's send; neither is read, nor is any network's own type.

use crate::api::evm_json_rpc::EvmFeeEstimate;
use alloy_rlp::{Decodable, Header};
use serde_json::Value;

/// What a signed EVM transaction commits to.
#[derive(Debug, Clone)]
pub(crate) struct SignedEvmTransaction {
    pub chain_id: u64,
    pub nonce: u64,
    /// Its `maxFeePerGas` and `maxPriorityFeePerGas`, or a legacy or
    /// EIP-2930 transaction's one `gasPrice` in both.
    pub fees: EvmFeeEstimate,
    /// The account its signature recovers to.
    pub sender: [u8; 20],
    /// The account or contract it calls; `None` where it creates a contract.
    pub to: Option<[u8; 20]>,
    /// What it pays `to`, in the network's smallest unit.
    pub value: u128,
    /// The data it calls `to` with, or a creation's code.
    pub data: Vec<u8>,
    /// Whether it is an EIP-7702 transaction, whose authorizations set the
    /// code of the accounts that signed them.
    pub sets_code: bool,
}

impl SignedEvmTransaction {
    /// The recipient and the value of a transaction that does nothing but
    /// pay the network's coin: a call without data, which sets no account's
    /// code. `None` for any other.
    pub(crate) fn plain_transfer(&self) -> Option<([u8; 20], u128)> {
        let to = self.to?;
        (self.data.is_empty() && !self.sets_code).then_some((to, self.value))
    }
}

/// secp256k1's order halved: EIP-2 refuses a signature whose `s` is above it.
const HALF_ORDER: [u8; 32] = [
    0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0x5d, 0x57, 0x6e, 0x73, 0x57, 0xa4, 0x50, 0x1d, 0xdf, 0xe9, 0x2f, 0x46, 0x68, 0x1b, 0x20, 0xa0,
];

/// `raw`, a signed transaction as the network hashes it, read: `None` for
/// another type, a legacy transaction without EIP-155, a malformed list, or
/// a signature that recovers no key.
pub(crate) fn decode(raw: &[u8]) -> Option<SignedEvmTransaction> {
    let (kind, list) = match raw.split_first()? {
        (first, _) if *first >= 0xc0 => (0, raw),
        (&kind @ (1 | 2 | 4), rest) => (kind, rest),
        _ => return None,
    };
    let mut rest = list;
    let payload = Header::decode_bytes(&mut rest, true).ok()?;
    if !rest.is_empty() {
        return None;
    }
    let items = items(payload)?;
    // The fields each type has, and where its fees are.
    let (count, fee_at) = match kind {
        0 => (9, 1),
        1 => (11, 2),
        2 => (12, 2),
        _ => (13, 2),
    };
    if items.len() != count {
        return None;
    }
    let [unsigned @ .., parity, r, s] = items.as_slice() else {
        return None;
    };
    let mut signing = Vec::new();
    let (chain_id, nonce, parity) = if kind == 0 {
        // EIP-155: `v` is the chain id × 2 + 35 or 36, and the signed
        // payload ends in the chain id, 0 and 0.
        let v = int::<u64>(parity)?.checked_sub(35)?;
        let chain_id = v / 2;
        if chain_id == 0 {
            return None;
        }
        signing.extend(unsigned.concat());
        alloy_rlp::Encodable::encode(&chain_id, &mut signing);
        signing.extend([0x80, 0x80]);
        (chain_id, int::<u64>(unsigned[0])?, (v % 2) as u8)
    } else {
        signing.extend(unsigned.concat());
        let parity = int::<u8>(parity).filter(|parity| *parity <= 1)?;
        (int::<u64>(unsigned[0])?, int::<u64>(unsigned[1])?, parity)
    };
    let mut payload = Vec::new();
    Header {
        list: true,
        payload_length: signing.len(),
    }
    .encode(&mut payload);
    payload.extend(signing);
    if kind != 0 {
        payload.insert(0, kind);
    }
    let fees = if matches!(kind, 0 | 1) {
        let price = int::<u128>(unsigned[fee_at])?;
        EvmFeeEstimate {
            priority_fee_wei: price,
            max_fee_per_gas_wei: price,
        }
    } else {
        EvmFeeEstimate {
            priority_fee_wei: int::<u128>(unsigned[fee_at])?,
            max_fee_per_gas_wei: int::<u128>(unsigned[fee_at + 1])?,
        }
    };
    let (r, s) = (word(r)?, word(s)?);
    if r == [0; 32] || s == [0; 32] || s > HALF_ORDER {
        return None;
    }
    let mut signature = [r, s].concat();
    signature.push(27 + parity);
    let digest = crate::derivation::evm::keccak256(&payload);
    let sender = super::safe::recover_signer(&digest, &signature).ok()?;
    // Every type has the recipient, value and data in that order, after the
    // fees and the gas limit.
    let to_at = fee_at + if matches!(kind, 0 | 1) { 2 } else { 3 };
    let to = match string_of(unsigned[to_at])? {
        [] => None,
        to => Some(to.try_into().ok()?),
    };
    Some(SignedEvmTransaction {
        chain_id,
        nonce,
        fees,
        sender,
        to,
        value: int::<u128>(unsigned[to_at + 1])?,
        data: string_of(unsigned[to_at + 2])?.to_vec(),
        sets_code: kind == 4,
    })
}

/// The signed bytes of the transaction `fields` describes, as
/// `eth_getTransactionByHash` gives them, for [`decode`] and its hash to
/// check. `None` for a type [`decode`] does not read, or a field missing or
/// not in the form the method gives it. An access list left out, as 0G's
/// and some proxies' nodes leave out an empty one, is read as none.
pub(crate) fn rebuild(fields: &Value) -> Option<Vec<u8>> {
    let kind = match fields.get("type") {
        None | Some(Value::Null) => 0,
        Some(kind) => u8::try_from(quantity_u64(kind)?).ok()?,
    };
    let field = |name: &str| fields.get(name);
    let quantity = |name: &str| quantity(field(name)?);
    let parity = || quantity("yParity").or_else(|| quantity("v"));
    let to = || match field("to") {
        None | Some(Value::Null) => Some(string(&[])),
        Some(to) => address(to),
    };
    let input = || Some(string(&bytes(field("input")?)?));
    let none = Value::Array(Vec::new());
    let access_list = || access_list(field("accessList").unwrap_or(&none));
    let items = match kind {
        0 => vec![
            quantity("nonce")?,
            quantity("gasPrice")?,
            quantity("gas")?,
            to()?,
            quantity("value")?,
            input()?,
            quantity("v")?,
            quantity("r")?,
            quantity("s")?,
        ],
        1 => vec![
            quantity("chainId")?,
            quantity("nonce")?,
            quantity("gasPrice")?,
            quantity("gas")?,
            to()?,
            quantity("value")?,
            input()?,
            access_list()?,
            parity()?,
            quantity("r")?,
            quantity("s")?,
        ],
        2 | 4 => {
            let mut items = vec![
                quantity("chainId")?,
                quantity("nonce")?,
                quantity("maxPriorityFeePerGas")?,
                quantity("maxFeePerGas")?,
                quantity("gas")?,
                to()?,
                quantity("value")?,
                input()?,
                access_list()?,
            ];
            if kind == 4 {
                items.push(authorization_list(field("authorizationList")?)?);
            }
            items.extend([parity()?, quantity("r")?, quantity("s")?]);
            items
        }
        _ => return None,
    };
    let mut raw = if kind == 0 { vec![] } else { vec![kind] };
    raw.extend(list(&items));
    Some(raw)
}

/// Each item of an RLP list's payload, as it is encoded.
fn items(mut payload: &[u8]) -> Option<Vec<&[u8]>> {
    let mut items = Vec::new();
    while !payload.is_empty() {
        let mut rest = payload;
        let header = Header::decode(&mut rest).ok()?;
        let length = payload.len() - rest.len() + header.payload_length;
        let (item, after) = payload.split_at_checked(length)?;
        items.push(item);
        payload = after;
    }
    Some(items)
}

/// An integer item, refused where it is a list, not in its shortest form,
/// or past `T`.
fn int<T: Decodable>(mut item: &[u8]) -> Option<T> {
    let value = T::decode(&mut item).ok()?;
    item.is_empty().then_some(value)
}

/// A byte string item, refused where it is a list.
fn string_of(mut item: &[u8]) -> Option<&[u8]> {
    let bytes = Header::decode_bytes(&mut item, false).ok()?;
    item.is_empty().then_some(bytes)
}

/// A signature's `r` or `s`, a 256-bit integer in its shortest form.
fn word(item: &[u8]) -> Option<[u8; 32]> {
    let bytes = string_of(item)?;
    if bytes.len() > 32 || bytes.first() == Some(&0) {
        return None;
    }
    let mut word = [0; 32];
    word[32 - bytes.len()..].copy_from_slice(bytes);
    Some(word)
}

fn hex_digits(value: &Value) -> Option<&str> {
    let digits = value.as_str()?.strip_prefix("0x")?;
    digits
        .bytes()
        .all(|digit| digit.is_ascii_hexdigit())
        .then_some(digits)
}

fn bytes(value: &Value) -> Option<Vec<u8>> {
    hex::decode(hex_digits(value)?).ok()
}

fn quantity_u64(value: &Value) -> Option<u64> {
    let digits = hex_digits(value)?;
    u64::from_str_radix(if digits.is_empty() { "0" } else { digits }, 16).ok()
}

/// A hex quantity of any size, encoded as an RLP integer.
fn quantity(value: &Value) -> Option<Vec<u8>> {
    let digits = hex_digits(value)?.trim_start_matches('0');
    let padded = if digits.len() % 2 == 1 {
        format!("0{digits}")
    } else {
        digits.to_string()
    };
    Some(string(&hex::decode(padded).ok()?))
}

fn address(value: &Value) -> Option<Vec<u8>> {
    let address = bytes(value)?;
    (address.len() == 20).then(|| string(&address))
}

/// `[{address, storageKeys}]` as `[[address, [key, …]], …]`.
fn access_list(value: &Value) -> Option<Vec<u8>> {
    let entries = value.as_array()?.iter().map(|entry| {
        let keys = entry.get("storageKeys")?.as_array()?.iter().map(|key| {
            let key = bytes(key)?;
            (key.len() == 32).then(|| string(&key))
        });
        Some(list(&[
            address(entry.get("address")?)?,
            list(&keys.collect::<Option<Vec<_>>>()?),
        ]))
    });
    Some(list(&entries.collect::<Option<Vec<_>>>()?))
}

/// EIP-7702's `[{chainId, address, nonce, yParity, r, s}]` as
/// `[[chain_id, address, nonce, y_parity, r, s], …]`.
fn authorization_list(value: &Value) -> Option<Vec<u8>> {
    let entries = value.as_array()?.iter().map(|entry| {
        let quantity = |name: &str| quantity(entry.get(name)?);
        Some(list(&[
            quantity("chainId")?,
            address(entry.get("address")?)?,
            quantity("nonce")?,
            quantity("yParity").or_else(|| quantity("v"))?,
            quantity("r")?,
            quantity("s")?,
        ]))
    });
    Some(list(&entries.collect::<Option<Vec<_>>>()?))
}

fn string(bytes: &[u8]) -> Vec<u8> {
    if let [byte] = bytes
        && *byte < 0x80
    {
        return vec![*byte];
    }
    let mut out = Vec::new();
    Header {
        list: false,
        payload_length: bytes.len(),
    }
    .encode(&mut out);
    out.extend_from_slice(bytes);
    out
}

fn list(items: &[Vec<u8>]) -> Vec<u8> {
    let payload = items.concat();
    let mut out = Vec::new();
    Header {
        list: true,
        payload_length: payload.len(),
    }
    .encode(&mut out);
    out.extend(payload);
    out
}

#[cfg(test)]
#[path = "tests/evm_signed.rs"]
mod tests;
