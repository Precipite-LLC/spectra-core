//! CashTokens (CHIP-2022-02): the token a Bitcoin Cash output carries,
//! written before its locking script in the output's script field, which the
//! field's length covers.

use std::collections::BTreeMap;

use crate::api::error::ApiError;
use crate::derivation::primitives::ByteReader;

/// The first byte of an output's script field that carries a token.
pub(crate) const PREFIX_TOKEN: u8 = 0xef;

const RESERVED: u8 = 0x80;
const HAS_COMMITMENT_LENGTH: u8 = 0x40;
const HAS_NFT: u8 = 0x20;
const HAS_AMOUNT: u8 = 0x10;
const CAPABILITY: u8 = 0x0f;
/// The longest commitment consensus takes.
const MAX_COMMITMENT: usize = 40;

/// The non-fungible token an output holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CashNft {
    /// 0 immutable, 1 mutable, 2 minting.
    pub capability: u8,
    pub commitment: Vec<u8>,
}

/// What one output holds of one category: an NFT, fungible tokens or both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CashToken {
    /// The category as the wire orders it, reversed from the transaction id
    /// people read.
    pub category: [u8; 32],
    pub nft: Option<CashNft>,
    /// The fungible tokens, 0 beside an NFT alone.
    pub amount: u64,
}

impl CashToken {
    /// `amount` fungible tokens of `category`; `None` for an amount no
    /// output can hold.
    pub(crate) fn fungible(category: [u8; 32], amount: u64) -> Option<Self> {
        (1..=i64::MAX as u64).contains(&amount).then_some(Self {
            category,
            nft: None,
            amount,
        })
    }

    /// The token a script field carries, if any, and the locking script
    /// after it. Refused for a prefix the CHIP calls invalid, whose output
    /// no one can spend.
    pub(crate) fn read(field: &[u8]) -> Result<(Option<Self>, &[u8]), ApiError> {
        let refuse = |what: &'static str| ApiError::decode(format!("a CashToken prefix: {what}"));
        let mut reader = ByteReader::new(field, refuse);
        if field.first() != Some(&PREFIX_TOKEN) {
            return Ok((None, field));
        }
        reader.u8()?;
        let category = reader.array()?;
        let bitfield = reader.u8()?;
        let has = |flag: u8| bitfield & flag != 0;
        let capability = bitfield & CAPABILITY;
        if has(RESERVED)
            || capability > 2
            || !(has(HAS_NFT) || has(HAS_AMOUNT))
            || (!has(HAS_NFT) && (capability != 0 || has(HAS_COMMITMENT_LENGTH)))
        {
            return Err(refuse("an invalid bitfield"));
        }
        let commitment = if has(HAS_COMMITMENT_LENGTH) {
            let length = usize::try_from(reader.compact_size()?)
                .ok()
                .filter(|length| (1..=MAX_COMMITMENT).contains(length))
                .ok_or_else(|| refuse("an invalid commitment length"))?;
            reader.take(length)?.to_vec()
        } else {
            Vec::new()
        };
        let amount = if has(HAS_AMOUNT) {
            Some(reader.compact_size()?)
                .filter(|amount| (1..=i64::MAX as u64).contains(amount))
                .ok_or_else(|| refuse("an invalid amount"))?
        } else {
            0
        };
        Ok((
            Some(Self {
                category,
                nft: has(HAS_NFT).then_some(CashNft {
                    capability,
                    commitment,
                }),
                amount,
            }),
            reader.rest(),
        ))
    }

    /// The token as an output writes it before `script`.
    pub(crate) fn before(&self, script: &[u8]) -> Vec<u8> {
        let mut field = vec![PREFIX_TOKEN];
        field.extend(self.category);
        let mut bitfield = 0;
        let mut body = Vec::new();
        if let Some(nft) = &self.nft {
            bitfield |= HAS_NFT | nft.capability;
            if !nft.commitment.is_empty() {
                bitfield |= HAS_COMMITMENT_LENGTH;
                body.extend(compact_size(nft.commitment.len() as u64));
                body.extend(&nft.commitment);
            }
        }
        if self.amount > 0 {
            bitfield |= HAS_AMOUNT;
            body.extend(compact_size(self.amount));
        }
        field.push(bitfield);
        field.extend(body);
        field.extend(script);
        field
    }

    /// The bytes the token puts before a locking script.
    pub(crate) fn prefix(&self) -> Vec<u8> {
        self.before(&[])
    }

    /// The category as wallets, explorers and registries write it.
    pub(crate) fn identifier(&self) -> String {
        category_identifier(&self.category)
    }
}

fn compact_size(value: u64) -> Vec<u8> {
    bitcoin::consensus::serialize(&bitcoin::VarInt(value))
}

/// The locking script of `field`, whatever token it carries; `None` behind a
/// prefix that is not valid.
pub(crate) fn locking_script(field: &[u8]) -> Option<&[u8]> {
    CashToken::read(field).ok().map(|(_, script)| script)
}

/// `category`, of the wire's order, as people read it.
pub(crate) fn category_identifier(category: &[u8; 32]) -> String {
    let mut bytes = *category;
    bytes.reverse();
    hex::encode(bytes)
}

/// The category `identifier` names, in the wire's order.
pub(crate) fn parse_category(identifier: &str) -> Option<[u8; 32]> {
    let mut bytes: [u8; 32] = hex::decode(identifier.trim()).ok()?.try_into().ok()?;
    bytes.reverse();
    Some(bytes)
}

/// The fungible tokens of each category among `fields`, or `None` where one
/// carries an NFT, its prefix is not valid, or a sum is past what a category
/// can hold.
pub(crate) fn fungible_totals<'a>(
    fields: impl IntoIterator<Item = &'a [u8]>,
) -> Option<BTreeMap<[u8; 32], u64>> {
    let tokens = fields
        .into_iter()
        .map(|field| CashToken::read(field).map(|(token, _)| token))
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    totals(tokens.iter().flatten())
}

/// [`fungible_totals`] of `tokens` already read.
pub(crate) fn totals<'a>(
    tokens: impl IntoIterator<Item = &'a CashToken>,
) -> Option<BTreeMap<[u8; 32], u64>> {
    let mut totals = BTreeMap::<[u8; 32], u64>::new();
    for token in tokens {
        if token.nft.is_some() {
            return None;
        }
        let total = totals.entry(token.category).or_default();
        *total = total
            .checked_add(token.amount)
            .filter(|total| *total <= i64::MAX as u64)?;
    }
    Some(totals)
}

#[cfg(test)]
#[path = "tests/cash_token.rs"]
pub(crate) mod tests;
