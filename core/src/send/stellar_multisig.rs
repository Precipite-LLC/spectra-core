//! Stellar multisig: a payment of lumens an account's signers authorize
//! together.
//!
//! An account names up to twenty signers with weights from 1 to 255, and
//! low, medium and high thresholds; a payment is a medium-threshold
//! operation. The envelope carries every signature, each an ed25519
//! signature of the transaction hash with the signer key's last four bytes
//! as its hint; time bounds set the deadline and the sequence number is
//! fixed when the payment is built.
//!
//! An envelope read from elsewhere is decoded and encoded again as written
//! here: one that does not come out byte for byte the same carries
//! something no review here shows, and is refused.

use ed25519_dalek::{SigningKey, Verifier, VerifyingKey};

use crate::api::horizon::{MAX_SIGNERS, StellarSigners};
use crate::derivation::primitives::ByteReader;
use crate::derivation::stellar::{address_from_public_key, decode_stellar_address};
use crate::send::error::SendError;
use crate::send::payment_memo::StellarMemo;
use crate::send::stellar::{
    StellarOperation, StellarSignature, StellarTransaction, envelope_xdr, transaction_hash,
};

/// A payment of lumens, every field but the signatures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StellarPayment {
    pub source: [u8; 32],
    pub fee: u32,
    pub sequence: i64,
    pub max_time: u64,
    pub memo: Option<OwnedMemo>,
    pub destination: [u8; 32],
    pub stroops: i64,
}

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

impl StellarPayment {
    /// The `Transaction` XDR.
    pub(crate) fn tx(&self) -> Result<Vec<u8>, SendError> {
        StellarTransaction {
            source: &self.source,
            fee: self.fee,
            sequence: self.sequence,
            max_time: self.max_time,
            memo: self.memo.as_ref().map(OwnedMemo::memo),
            operation: StellarOperation::Payment {
                to: &self.destination,
                asset: None,
                stroops: self.stroops,
            },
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
}

fn unread() -> SendError {
    SendError::invalid("The envelope is not a lumens payment as Spectra writes one.")
}

/// `envelope` as a payment and its signatures, refused unless encoding them
/// again gives `envelope` byte for byte.
pub(crate) fn decode(
    envelope: &[u8],
) -> Result<(StellarPayment, Vec<StellarSignature>), SendError> {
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
    if reader.u32_be()? != 1 || reader.u32_be()? != 0 || reader.u32_be()? != 1 {
        return Err(unread());
    }
    let destination = reader.key()?;
    if reader.u32_be()? != 0 {
        return Err(unread());
    }
    let stroops = reader.u64_be()? as i64;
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
    let payment = StellarPayment {
        source,
        fee,
        sequence,
        max_time,
        memo,
        destination,
        stroops,
    };
    if payment.envelope(&signatures)? != envelope {
        return Err(unread());
    }
    Ok((payment, signatures))
}

/// Sign `payment` with a signer's ed25519 seed.
pub(crate) fn sign(
    payment: &StellarPayment,
    passphrase: &str,
    seed: &[u8; 32],
) -> Result<StellarSignature, SendError> {
    Ok(StellarSignature::sign(
        &payment.hash(passphrase)?,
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
    payment: &StellarPayment,
    passphrase: &str,
    signers: &StellarSigners,
    signatures: &[StellarSignature],
) -> Result<(Vec<String>, u64), SendError> {
    let hash = payment.hash(passphrase)?;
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

pub(crate) fn address_of(key: &[u8; 32]) -> String {
    address_from_public_key(key)
}

#[cfg(test)]
#[path = "tests/stellar_multisig.rs"]
mod tests;
