//! A Sui multisig account's transactions: a transfer of SUI, or of another
//! coin the account holds in objects, from the account's address, each
//! member's signature over its intent digest gathered as data, verified
//! against the member's key, and combined into one `MultiSig` signature once
//! the members' weights meet the threshold.
//!
//! A transfer of another coin names the objects it spends and not their
//! type: which coin it pays, only the network says.
//!
//! A transaction read from elsewhere is decoded and encoded again as
//! `send::sui` writes a transfer: one that does not come out byte for byte
//! the same carries something no review here shows, and is refused.

use base64::Engine;
use sha2::{Digest, Sha256};

use crate::derivation::primitives::ByteReader;
use crate::derivation::primitives::blake2b;
use crate::derivation::sui_multisig::{MULTISIG_FLAG, SuiMultisig, SuiScheme};
use crate::send::error::SendError;
use crate::send::sui::{GasCoin, encode_transfer, encode_transfer_kind};

/// An object by id, version and digest.
pub(crate) type ObjectRef = ([u8; 32], u64, [u8; 32]);

/// A transfer, decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SuiTransfer {
    pub sender: [u8; 32],
    pub recipient: [u8; 32],
    pub amount: u64,
    /// The objects of the coin paid, none for SUI, which the gas objects
    /// pay. No object's balance is part of the transaction.
    pub tokens: Vec<ObjectRef>,
    /// The gas objects.
    pub gas: Vec<ObjectRef>,
    pub gas_price: u64,
    pub gas_budget: u64,
    /// The last epoch that can include it; `None` where none is the last.
    pub last_epoch: Option<u64>,
}

fn coins(objects: &[ObjectRef]) -> Vec<GasCoin> {
    objects
        .iter()
        .map(|(id, version, digest)| GasCoin {
            id: *id,
            version: *version,
            digest: *digest,
            balance: 0,
        })
        .collect()
}

impl SuiTransfer {
    pub(crate) fn bytes(&self) -> Vec<u8> {
        encode_transfer(
            &self.sender,
            &self.recipient,
            self.amount,
            &coins(&self.tokens),
            &coins(&self.gas),
            self.gas_price,
            self.gas_budget,
            self.last_epoch,
        )
    }
}

/// What each member signs: BLAKE2b-256 of the transaction intent and the
/// transaction.
pub(crate) fn intent_digest(bytes: &[u8]) -> [u8; 32] {
    blake2b::<32>(&[&[0, 0, 0], bytes])
}

/// The transaction's digest, as Sui names it.
pub(crate) fn transaction_digest(bytes: &[u8]) -> String {
    bs58::encode(blake2b::<32>(&[b"TransactionData::", bytes])).into_string()
}

fn unread() -> SendError {
    SendError::invalid("The transaction is not a transfer as Spectra writes one.")
}

/// The most objects one transaction uses.
const MAX_OBJECTS: usize = 256;

fn object_ref(reader: &mut ByteReader<'_, SendError>) -> Result<ObjectRef, SendError> {
    let (id, version) = (reader.array()?, reader.u64_le()?);
    if reader.u8()? != 32 {
        return Err(unread());
    }
    Ok((id, version, reader.array()?))
}

/// `bytes` as a transfer, refused unless encoding it again gives `bytes`
/// byte for byte.
pub(crate) fn decode(bytes: &[u8]) -> Result<SuiTransfer, SendError> {
    let mut reader = ByteReader::new(bytes, |_| unread());
    if reader.take(2)? != [0, 0] {
        return Err(unread());
    }
    // The amount and the recipient, then the objects of the coin paid.
    let inputs = reader.uleb()?;
    if !(2..=2 + MAX_OBJECTS).contains(&inputs) || reader.take(2)? != [0, 8] {
        return Err(unread());
    }
    let amount = reader.u64_le()?;
    if reader.take(2)? != [0, 32] {
        return Err(unread());
    }
    let recipient = reader.array()?;
    let mut tokens = Vec::with_capacity(inputs - 2);
    for _ in 2..inputs {
        if reader.take(2)? != [1, 0] {
            return Err(unread());
        }
        tokens.push(object_ref(&mut reader)?);
    }
    // The commands follow from the inputs, and are compared whole below.
    let read = bytes.len() - reader.rest().len();
    let commands = encode_transfer_kind(&recipient, amount, &coins(&tokens))
        .len()
        .checked_sub(read)
        .ok_or_else(unread)?;
    reader.take(commands)?;
    let sender = reader.array()?;
    let count = reader.uleb()?;
    if count == 0 || count > MAX_OBJECTS {
        return Err(unread());
    }
    let mut gas = Vec::with_capacity(count);
    for _ in 0..count {
        gas.push(object_ref(&mut reader)?);
    }
    let _owner: [u8; 32] = reader.array()?;
    let gas_price = reader.u64_le()?;
    let gas_budget = reader.u64_le()?;
    let last_epoch = match reader.take(1)? {
        [0] => None,
        [1] => Some(reader.u64_le()?),
        _ => return Err(unread()),
    };
    let transfer = SuiTransfer {
        sender,
        recipient,
        amount,
        tokens,
        gas,
        gas_price,
        gas_budget,
        last_epoch,
    };
    if transfer.bytes() != bytes {
        return Err(unread());
    }
    Ok(transfer)
}

/// One member's signature, as Sui serializes it: flag, signature, key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MemberSignature {
    pub member: usize,
    pub signature: [u8; 64],
}

/// `serialized` (base64 flag ‖ signature ‖ key) as a valid signature of
/// `bytes` by one of `policy`'s members.
pub(crate) fn member_signature(
    policy: &SuiMultisig,
    bytes: &[u8],
    serialized: &str,
) -> Result<MemberSignature, SendError> {
    let refused =
        || SendError::invalid("A signature is not a valid one by any of the account's keys.");
    let raw = base64::engine::general_purpose::STANDARD
        .decode(serialized.trim())
        .map_err(|_| refused())?;
    let (&flag, rest) = raw.split_first().ok_or_else(refused)?;
    let scheme = SuiScheme::of_flag(flag).ok_or_else(refused)?;
    if rest.len() != 64 + scheme.key_length() {
        return Err(refused());
    }
    let (signature, key) = rest.split_at(64);
    let member = policy
        .members
        .iter()
        .position(|member| member.scheme == scheme && member.public_key == key)
        .ok_or_else(refused)?;
    let signature: [u8; 64] = signature.try_into().expect("64 bytes");
    if !verify(scheme, key, &intent_digest(bytes), &signature) {
        return Err(refused());
    }
    Ok(MemberSignature { member, signature })
}

/// Whether `signature` is `key`'s over `digest`: Ed25519 over the digest
/// itself, ECDSA (low-S) over its SHA-256 on either curve.
fn verify(scheme: SuiScheme, key: &[u8], digest: &[u8; 32], signature: &[u8; 64]) -> bool {
    match scheme {
        SuiScheme::Ed25519 => {
            let Ok(key) = <[u8; 32]>::try_from(key) else {
                return false;
            };
            ed25519_dalek::VerifyingKey::from_bytes(&key).is_ok_and(|key| {
                key.verify_strict(digest, &ed25519_dalek::Signature::from_bytes(signature))
                    .is_ok()
            })
        }
        SuiScheme::Secp256k1 => {
            let message = secp256k1::Message::from_digest(Sha256::digest(digest).into());
            let (Ok(key), Ok(signature)) = (
                secp256k1::PublicKey::from_slice(key),
                secp256k1::ecdsa::Signature::from_compact(signature),
            ) else {
                return false;
            };
            let mut normalized = signature;
            normalized.normalize_s();
            normalized == signature
                && secp256k1::Secp256k1::verification_only()
                    .verify_ecdsa(&message, &signature, &key)
                    .is_ok()
        }
        SuiScheme::Secp256r1 => {
            use p256::ecdsa::signature::Verifier;
            let (Ok(key), Ok(signature)) = (
                p256::ecdsa::VerifyingKey::from_sec1_bytes(key),
                p256::ecdsa::Signature::from_slice(signature),
            ) else {
                return false;
            };
            signature.normalize_s().is_none() && key.verify(digest, &signature).is_ok()
        }
    }
}

/// An Ed25519 member's signature of `bytes`, serialized as Sui writes one.
pub(crate) fn sign_ed25519(bytes: &[u8], seed: &crate::send::keys::Ed25519Seed) -> String {
    let mut serialized = vec![SuiScheme::Ed25519.flag()];
    serialized.extend(seed.sign(&intent_digest(bytes)));
    serialized.extend(seed.public_key());
    base64::engine::general_purpose::STANDARD.encode(serialized)
}

/// The members who signed and their summed weight, each member once.
pub(crate) fn signed_weight(
    policy: &SuiMultisig,
    signatures: &[MemberSignature],
) -> Result<(Vec<usize>, u64), SendError> {
    let mut members: Vec<usize> = signatures
        .iter()
        .map(|signature| signature.member)
        .collect();
    members.sort_unstable();
    if members.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(SendError::invalid("A member signed twice."));
    }
    let weight = members
        .iter()
        .map(|member| u64::from(policy.members[*member].weight))
        .sum();
    Ok((members, weight))
}

/// The one signature the network takes: the multisig flag, then in BCS the
/// members' signatures in member order, the bitmap of who signed, and the
/// multisig public key.
pub(crate) fn combine(
    policy: &SuiMultisig,
    signatures: &[MemberSignature],
) -> Result<Vec<u8>, SendError> {
    let (members, weight) = signed_weight(policy, signatures)?;
    if weight < u64::from(policy.threshold) {
        return Err(SendError::invalid(
            "The members' weights do not yet meet the threshold.",
        ));
    }
    let mut ordered = signatures.to_vec();
    ordered.sort_by_key(|signature| signature.member);
    let mut out = vec![MULTISIG_FLAG, ordered.len() as u8];
    for signature in &ordered {
        out.push(policy.members[signature.member].scheme.flag());
        out.extend(signature.signature);
    }
    let bitmap: u16 = members.iter().map(|member| 1u16 << member).sum();
    out.extend(bitmap.to_le_bytes());
    out.extend(policy.bcs());
    Ok(out)
}

#[cfg(test)]
#[path = "tests/sui_multisig.rs"]
mod tests;
