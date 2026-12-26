//! Stellar multisig: what an account's signers authorize together, a
//! payment of lumens or of an issued asset, or a change of the signers
//! themselves.
//!
//! An account names up to twenty signers with weights from 1 to 255, and
//! low, medium and high thresholds; a payment is a medium-threshold
//! operation and a change of signers a high one. The envelope carries every
//! signature, each an ed25519 signature of the transaction hash with the
//! signer key's last four bytes as its hint; time bounds set the deadline
//! and the sequence number is fixed when the transaction is built.
//!
//! A change is one `SET_OPTIONS` for each signer it writes. stellar-core
//! checks the signatures of every operation against the signers the account
//! has before the first is applied (`TransactionFrame::processSignatures`,
//! since protocol 10), so no operation can take away the authority of the
//! next. What each finds when it is applied is the account as the one
//! before left it, so signers are removed first: an account of twenty has
//! no room for another until then (`TOO_MANY_SIGNERS`), and each added one
//! needs a base reserve that a removed one frees (`LOW_RESERVE`).
//!
//! An envelope read from elsewhere is decoded and encoded again as written
//! here: one that does not come out byte for byte the same carries
//! something no review here shows, and is refused.

use ed25519_dalek::{SigningKey, Verifier, VerifyingKey};

use crate::api::horizon::{MAX_SIGNERS, StellarSigners};
use crate::derivation::primitives::ByteReader;
use crate::derivation::stellar::{address_from_public_key, decode_stellar_address};
use crate::registry::stellar_asset::StellarAsset;
use crate::send::error::SendError;
use crate::send::payment_memo::StellarMemo;
use crate::send::stellar::{
    StellarOperation, StellarSetOptions, StellarSignature, StellarTransaction, envelope_xdr,
    transaction_hash,
};

/// A session's transaction, every field but the signatures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StellarProposal {
    pub source: [u8; 32],
    pub fee: u32,
    pub sequence: i64,
    pub max_time: u64,
    /// The payment's; a change of signers has none.
    pub memo: Option<OwnedMemo>,
    pub action: StellarAction,
}

/// What a session's transaction does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StellarAction {
    Payment(StellarPayment),
    /// The `SET_OPTIONS` operations of a change of signers, in order.
    SignerChange(Vec<StellarSetOptions>),
}

/// A payment of lumens, or of `asset` when there is one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StellarPayment {
    pub destination: [u8; 32],
    pub asset: Option<StellarAsset>,
    pub stroops: i64,
}

/// The most operations a change of signers takes: every signer replaced.
const MAX_CHANGE_OPERATIONS: usize = 2 * MAX_SIGNERS;

/// A memo a payment carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OwnedMemo {
    Text(String),
    Id(u64),
}

impl OwnedMemo {
    pub(crate) fn of(memo: Option<StellarMemo<'_>>) -> Option<Self> {
        memo.map(|memo| match memo {
            StellarMemo::Text(text) => Self::Text(text.to_string()),
            StellarMemo::Id(id) => Self::Id(id),
        })
    }

    /// The memo as the transaction encodes it.
    fn memo(&self) -> StellarMemo<'_> {
        match self {
            Self::Text(text) => StellarMemo::Text(text),
            Self::Id(id) => StellarMemo::Id(*id),
        }
    }

    pub(crate) fn text(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            Self::Id(id) => id.to_string(),
        }
    }
}

impl StellarProposal {
    /// How many operations the fee pays for.
    pub(crate) fn operations(&self) -> usize {
        match &self.action {
            StellarAction::Payment(_) => 1,
            StellarAction::SignerChange(operations) => operations.len(),
        }
    }

    /// The `Transaction` XDR.
    pub(crate) fn tx(&self) -> Result<Vec<u8>, SendError> {
        let operations: Vec<StellarOperation<'_>> = match &self.action {
            StellarAction::Payment(payment) => vec![StellarOperation::Payment {
                to: &payment.destination,
                asset: payment.asset.as_ref(),
                stroops: payment.stroops,
            }],
            StellarAction::SignerChange(operations) => operations
                .iter()
                .copied()
                .map(StellarOperation::SetOptions)
                .collect(),
        };
        StellarTransaction {
            source: &self.source,
            fee: self.fee,
            sequence: self.sequence,
            max_time: self.max_time,
            memo: self.memo.as_ref().map(OwnedMemo::memo),
            operations: &operations,
        }
        .xdr()
    }

    /// The hash each signer signs, which is the transaction's id, on the
    /// network `passphrase` names.
    pub(crate) fn hash(&self, passphrase: &str) -> Result<[u8; 32], SendError> {
        Ok(transaction_hash(passphrase.as_bytes(), &self.tx()?))
    }

    /// The envelope with `signatures`, as the network takes it.
    pub(crate) fn envelope(&self, signatures: &[StellarSignature]) -> Result<Vec<u8>, SendError> {
        if signatures.len() > MAX_SIGNERS {
            return Err(SendError::invalid(
                "An envelope carries at most 20 signatures.",
            ));
        }
        Ok(envelope_xdr(&self.tx()?, signatures))
    }
}

impl<'a> ByteReader<'a, SendError> {
    fn key(&mut self) -> Result<[u8; 32], SendError> {
        if self.u32_be()? != 0 {
            return Err(unread());
        }
        Ok(self.take(32)?.try_into().expect("32 bytes"))
    }

    fn opaque(&mut self, limit: usize) -> Result<&'a [u8], SendError> {
        let length = self.u32_be()? as usize;
        if length > limit {
            return Err(unread());
        }
        let data = self.take(length)?;
        self.take((4 - length % 4) % 4)?;
        Ok(data)
    }

    /// An `Asset`, `None` for lumens.
    fn asset(&mut self) -> Result<Option<StellarAsset>, SendError> {
        let width = match self.u32_be()? {
            0 => return Ok(None),
            1 => 4,
            2 => 12,
            _ => return Err(unread()),
        };
        let code = self.take(width)?;
        let end = code.iter().position(|byte| *byte == 0).unwrap_or(width);
        let code = std::str::from_utf8(&code[..end]).map_err(|_| unread())?;
        let issuer = address_from_public_key(&self.key()?);
        StellarAsset::new(code, &issuer)
            .map(Some)
            .map_err(|_| unread())
    }

    /// An optional weight or threshold, which the network holds to a byte.
    fn weight(&mut self) -> Result<Option<u8>, SendError> {
        match self.u32_be()? {
            0 => Ok(None),
            1 => Ok(Some(u8::try_from(self.u32_be()?).map_err(|_| unread())?)),
            _ => Err(unread()),
        }
    }

    /// A `SetOptionsOp` that writes signers and thresholds alone.
    fn set_options(&mut self) -> Result<StellarSetOptions, SendError> {
        for _ in 0..3 {
            if self.u32_be()? != 0 {
                return Err(unread());
            }
        }
        let master_weight = self.weight()?;
        let low = self.weight()?;
        let medium = self.weight()?;
        let high = self.weight()?;
        // The home domain.
        if self.u32_be()? != 0 {
            return Err(unread());
        }
        let signer = match self.u32_be()? {
            0 => None,
            1 => Some((
                self.key()?,
                u8::try_from(self.u32_be()?).map_err(|_| unread())?,
            )),
            _ => return Err(unread()),
        };
        Ok(StellarSetOptions {
            master_weight,
            low,
            medium,
            high,
            signer,
        })
    }

    /// What the transaction's operations do: one payment, or a change of
    /// signers.
    fn action(&mut self) -> Result<StellarAction, SendError> {
        let count = self.u32_be()? as usize;
        if count == 0 || count > MAX_CHANGE_OPERATIONS {
            return Err(unread());
        }
        let mut change = Vec::with_capacity(count);
        for _ in 0..count {
            // An operation's own source, which no review shows.
            if self.u32_be()? != 0 {
                return Err(unread());
            }
            match self.u32_be()? {
                1 if count == 1 => {
                    return Ok(StellarAction::Payment(StellarPayment {
                        destination: self.key()?,
                        asset: self.asset()?,
                        stroops: self.u64_be()? as i64,
                    }));
                }
                5 => change.push(self.set_options()?),
                _ => return Err(unread()),
            }
        }
        Ok(StellarAction::SignerChange(change))
    }
}

fn unread() -> SendError {
    SendError::invalid(
        "The envelope is not a payment or a change of signers as Spectra writes one.",
    )
}

/// `envelope` as a transaction and its signatures, refused unless encoding them
/// again gives `envelope` byte for byte.
pub(crate) fn decode(
    envelope: &[u8],
) -> Result<(StellarProposal, Vec<StellarSignature>), SendError> {
    let mut reader = ByteReader::new(envelope, |_| unread());
    if reader.u32_be()? != 2 {
        return Err(unread());
    }
    let source = reader.key()?;
    let fee = reader.u32_be()?;
    let sequence = reader.u64_be()? as i64;
    // Time bounds, with no earliest time.
    if reader.u32_be()? != 1 || reader.u64_be()? != 0 {
        return Err(unread());
    }
    let max_time = reader.u64_be()?;
    let memo = match reader.u32_be()? {
        0 => None,
        1 => Some(OwnedMemo::Text(
            String::from_utf8(reader.opaque(28)?.to_vec()).map_err(|_| unread())?,
        )),
        2 => Some(OwnedMemo::Id(reader.u64_be()?)),
        _ => return Err(unread()),
    };
    let action = reader.action()?;
    // A change of signers pays no one its memo could be for.
    if memo.is_some() && matches!(action, StellarAction::SignerChange(_)) {
        return Err(unread());
    }
    if reader.u32_be()? != 0 {
        return Err(unread());
    }
    let count = reader.u32_be()? as usize;
    if count > MAX_SIGNERS {
        return Err(unread());
    }
    let mut signatures = Vec::with_capacity(count);
    for _ in 0..count {
        let hint = reader.take(4)?.try_into().expect("4 bytes");
        let signature = reader.opaque(64)?.to_vec();
        signatures.push(StellarSignature { hint, signature });
    }
    if !reader.is_empty() {
        return Err(unread());
    }
    let proposal = StellarProposal {
        source,
        fee,
        sequence,
        max_time,
        memo,
        action,
    };
    if proposal.envelope(&signatures)? != envelope {
        return Err(unread());
    }
    Ok((proposal, signatures))
}

/// The fewest operations that make `account`'s signers `after` of `before`,
/// both read as sets: none where they are the same. Signers are removed,
/// then given other weights, then added; the first operation carries the
/// account's own key's weight and the thresholds, where those change.
pub(crate) fn signer_operations(
    account: &str,
    before: &StellarSigners,
    after: &StellarSigners,
) -> Result<Vec<StellarSetOptions>, SendError> {
    let byte = |weight: u64| {
        u8::try_from(weight)
            .map_err(|_| SendError::refused("A signer's weight is from 1 to %@ here.", [u8::MAX]))
    };
    let write = |key: &str, weight: u64| {
        Ok::<_, SendError>(StellarSetOptions {
            signer: Some((decode_stellar_address(key)?, byte(weight)?)),
            ..Default::default()
        })
    };
    let others = |signers: &StellarSigners| -> Vec<(String, u64)> {
        signers
            .keys
            .iter()
            .filter(|(key, _)| key != account)
            .cloned()
            .collect()
    };
    let held = others(before);
    let mut operations = Vec::new();
    for (key, _) in &held {
        if after.weight_of(key) == 0 {
            operations.push(write(key, 0)?);
        }
    }
    for (key, weight) in &held {
        let now = after.weight_of(key);
        if now != 0 && now != *weight {
            operations.push(write(key, now)?);
        }
    }
    for (key, weight) in &others(after) {
        if before.weight_of(key) == 0 {
            operations.push(write(key, *weight)?);
        }
    }
    let changed = |from: u64, to: u64| (from != to).then(|| byte(to)).transpose();
    let account_options = StellarSetOptions {
        master_weight: changed(before.weight_of(account), after.weight_of(account))?,
        low: changed(before.low, after.low)?,
        medium: changed(before.medium, after.medium)?,
        high: changed(before.high, after.high)?,
        signer: None,
    };
    if account_options != StellarSetOptions::default() {
        match operations.first_mut() {
            Some(first) => {
                *first = StellarSetOptions {
                    signer: first.signer,
                    ..account_options
                };
            }
            None => operations.push(account_options),
        }
    }
    Ok(operations)
}

/// What `operations` make of `account`'s signers `before`, as the network
/// applies them. Nothing is judged here: the caller holds the result to its
/// rules, and to the operations [`signer_operations`] writes for it.
pub(crate) fn signers_after(
    account: &str,
    before: &StellarSigners,
    operations: &[StellarSetOptions],
) -> StellarSigners {
    let mut after = before.clone();
    for operation in operations {
        let written = operation
            .master_weight
            .map(|weight| (account.to_string(), weight))
            .into_iter()
            .chain(
                operation
                    .signer
                    .map(|(key, weight)| (address_of(&key), weight)),
            );
        for (key, weight) in written {
            let weight = u64::from(weight);
            match after.keys.iter_mut().find(|(known, _)| *known == key) {
                Some(known) => known.1 = weight,
                None => after.keys.push((key, weight)),
            }
        }
        after.keys.retain(|(_, weight)| *weight > 0);
        for (threshold, written) in [
            (&mut after.low, operation.low),
            (&mut after.medium, operation.medium),
            (&mut after.high, operation.high),
        ] {
            if let Some(written) = written {
                *threshold = u64::from(written);
            }
        }
    }
    after
}

/// Sign `proposal` with a signer's ed25519 seed.
pub(crate) fn sign(
    proposal: &StellarProposal,
    passphrase: &str,
    seed: &[u8; 32],
) -> Result<StellarSignature, SendError> {
    Ok(StellarSignature::sign(
        &proposal.hash(passphrase)?,
        &SigningKey::from_bytes(seed),
    ))
}

/// The signer key whose signature `signature` is: one of `signers`' keys
/// whose last four bytes are its hint and which it verifies under.
fn signer_of(
    hash: &[u8; 32],
    signers: &StellarSigners,
    signature: &StellarSignature,
) -> Option<String> {
    let bytes: [u8; 64] = signature.signature.as_slice().try_into().ok()?;
    let signed = ed25519_dalek::Signature::from_bytes(&bytes);
    signers.keys.iter().find_map(|(address, _)| {
        let public = decode_stellar_address(address).ok()?;
        (public[28..] == signature.hint
            && VerifyingKey::from_bytes(&public)
                .ok()?
                .verify(hash, &signed)
                .is_ok())
        .then(|| address.clone())
    })
}

/// `signatures` judged against `signers`: each a valid signature by one of
/// its keys, no key twice. The signers, and their summed weight.
pub(crate) fn signed_weight(
    proposal: &StellarProposal,
    passphrase: &str,
    signers: &StellarSigners,
    signatures: &[StellarSignature],
) -> Result<(Vec<String>, u64), SendError> {
    let hash = proposal.hash(passphrase)?;
    let mut addresses: Vec<String> = Vec::new();
    for signature in signatures {
        let address = signer_of(&hash, signers, signature).ok_or_else(|| {
            SendError::invalid(
                "A signature in the envelope is not a valid one by any of the account's signers.",
            )
        })?;
        if addresses.contains(&address) {
            return Err(SendError::refused("%@ signed twice.", [address.as_str()]));
        }
        addresses.push(address);
    }
    let weight = addresses
        .iter()
        .map(|address| signers.weight_of(address))
        .sum();
    Ok((addresses, weight))
}

/// The shortest run of `signatures`, from the first, whose weight meets
/// `threshold`; all of them where none does. stellar-core stops checking
/// once the weight is met and refuses a transaction with a signature it did
/// not come to (`txBAD_AUTH_EXTRA`), so one more than needed voids it.
pub(crate) fn needed_signatures<'a>(
    addresses: &[String],
    signers: &StellarSigners,
    signatures: &'a [StellarSignature],
    threshold: u64,
) -> &'a [StellarSignature] {
    let mut weight = 0;
    for (index, address) in addresses.iter().enumerate() {
        weight += signers.weight_of(address);
        if weight >= threshold {
            return signatures.get(..=index).unwrap_or(signatures);
        }
    }
    signatures
}

pub(crate) fn address_of(key: &[u8; 32]) -> String {
    address_from_public_key(key)
}

#[cfg(test)]
#[path = "tests/stellar_multisig.rs"]
mod tests;
