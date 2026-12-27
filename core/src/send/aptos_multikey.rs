//! An Aptos MultiKey account's transactions: a transfer of APT, or of
//! another coin or fungible asset, from the account, each member's signature
//! over its signing message gathered as data and verified against the
//! member's key, then one `MultiKey` authenticator carrying the required
//! signatures with a bitmap of who signed.
//!
//! A transaction read from elsewhere is decoded and encoded again as
//! `send::aptos` writes a transfer: one that does not come out byte for
//! byte the same carries something no review here shows, and is refused.

use sha2::Digest as _;
use sha3::Sha3_256;

use crate::derivation::aptos_multikey::{AptosKey, AptosMultiKey};
use crate::derivation::primitives::ByteReader;
use crate::send::error::SendError;

/// The APT coin type.
pub(crate) const APT: &str = "0x1::aptos_coin::AptosCoin";

/// A transfer, decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AptosTransfer {
    pub sender: [u8; 32],
    pub sequence: u64,
    pub recipient: [u8; 32],
    pub amount: u64,
    /// The coin type or the fungible asset's metadata object paid; `None`
    /// for APT.
    pub token: Option<String>,
    pub max_gas: u64,
    pub gas_price: u64,
    pub expiration: u64,
    pub chain_id: u8,
}

impl AptosTransfer {
    /// The signing message: SHA3-256 of `APTOS::RawTransaction`, then the
    /// raw transaction.
    pub(crate) fn message(&self) -> Result<Vec<u8>, SendError> {
        Ok(crate::send::aptos::prepare_token_transfer(
            &format!("0x{}", hex::encode(self.sender)),
            &format!("0x{}", hex::encode(self.recipient)),
            self.amount,
            self.sequence,
            self.gas_price,
            self.max_gas,
            self.expiration,
            self.chain_id,
            self.token.as_deref().unwrap_or(APT),
        )?
        .message)
    }

    /// The `RawTransaction` in BCS.
    pub(crate) fn raw(&self) -> Result<Vec<u8>, SendError> {
        Ok(self.message()?[32..].to_vec())
    }
}

fn unread() -> SendError {
    SendError::invalid("The transaction is not a transfer as Spectra writes one.")
}

/// `raw` as a transfer, refused unless encoding it again gives `raw` byte for
/// byte: what is skipped here is compared whole there.
pub(crate) fn decode(raw: &[u8]) -> Result<AptosTransfer, SendError> {
    fn text(reader: &mut ByteReader<'_, SendError>) -> Result<String, SendError> {
        let length = reader.uleb()?;
        String::from_utf8(reader.take(length)?.to_vec()).map_err(|_| unread())
    }
    /// An argument of `N` bytes, after its length.
    fn argument<const N: usize>(
        reader: &mut ByteReader<'_, SendError>,
    ) -> Result<[u8; N], SendError> {
        if reader.uleb()? != N {
            return Err(unread());
        }
        reader.array()
    }
    let mut reader = ByteReader::new(raw, |_| unread());
    let sender = reader.array()?;
    let sequence = reader.u64_le()?;
    // The payload's variant and the function's account, module and name, then
    // one type argument, a struct's account, module and name, with none of
    // its own.
    reader.take(1 + 32)?;
    let module = text(&mut reader)?;
    text(&mut reader)?;
    reader.take(2)?;
    let account: [u8; 32] = reader.array()?;
    let (holder, name) = (text(&mut reader)?, text(&mut reader)?);
    reader.take(1)?;
    // A coin is named by its type, a fungible asset by the first argument.
    let arguments = reader.uleb()?;
    let token = match (module.as_str(), arguments) {
        ("coin", 2) => {
            let coin_type = format!("0x{}::{holder}::{name}", hex::encode(account));
            Some(crate::catalog::tokens::normalize_move_identifier(
                &coin_type,
            ))
            .filter(|coin_type| coin_type != APT)
        }
        ("primary_fungible_store", 3) => {
            let metadata = format!("0x{}", hex::encode(argument::<32>(&mut reader)?));
            Some(crate::catalog::tokens::normalize_move_identifier(&metadata))
        }
        _ => return Err(unread()),
    };
    let transfer = AptosTransfer {
        sender,
        sequence,
        recipient: argument(&mut reader)?,
        amount: u64::from_le_bytes(argument(&mut reader)?),
        token,
        max_gas: reader.u64_le()?,
        gas_price: reader.u64_le()?,
        expiration: reader.u64_le()?,
        chain_id: reader.u8()?,
    };
    if transfer.raw()? != raw {
        return Err(unread());
    }
    Ok(transfer)
}

/// One member's signature, by its place among the keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MemberSignature {
    pub member: usize,
    pub signature: [u8; 64],
}

/// Whether `signature` is `key`'s over `message`: Ed25519 over the message,
/// ECDSA (low-S) over its SHA3-256 for secp256k1.
pub(crate) fn verify(key: &AptosKey, message: &[u8], signature: &[u8; 64]) -> bool {
    match key {
        AptosKey::Ed25519(key) => ed25519_dalek::VerifyingKey::from_bytes(key).is_ok_and(|key| {
            key.verify_strict(message, &ed25519_dalek::Signature::from_bytes(signature))
                .is_ok()
        }),
        AptosKey::Secp256k1(key) => {
            let digest: [u8; 32] = Sha3_256::digest(message).into();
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
                    .verify_ecdsa(&secp256k1::Message::from_digest(digest), &signature, &key)
                    .is_ok()
        }
    }
}

/// `signature` (64 bytes) as member `member`'s valid signature of
/// `transfer`.
pub(crate) fn member_signature(
    policy: &AptosMultiKey,
    transfer: &AptosTransfer,
    member: usize,
    signature: &[u8],
) -> Result<MemberSignature, SendError> {
    let refused = || SendError::invalid("A signature is not a valid one by the key it names.");
    let key = policy.keys.get(member).ok_or_else(refused)?;
    let signature: [u8; 64] = signature.try_into().map_err(|_| refused())?;
    if !verify(key, &transfer.message()?, &signature) {
        return Err(refused());
    }
    Ok(MemberSignature { member, signature })
}

/// An Ed25519 member's signature of `transfer`.
pub(crate) fn sign_ed25519(
    transfer: &AptosTransfer,
    seed: &crate::send::keys::Ed25519Seed,
) -> Result<[u8; 64], SendError> {
    Ok(seed.sign(&transfer.message()?))
}

/// The members who signed, each once.
pub(crate) fn signers(signatures: &[MemberSignature]) -> Result<Vec<usize>, SendError> {
    let mut members: Vec<usize> = signatures
        .iter()
        .map(|signature| signature.member)
        .collect();
    members.sort_unstable();
    if members.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(SendError::invalid("A member signed twice."));
    }
    Ok(members)
}

/// The signed transaction the network takes: the raw transaction, then a
/// single-sender authenticator holding the MultiKey, its signatures in
/// member order and the bitmap of who signed (member 0 the highest bit of
/// the first of four bytes).
pub(crate) fn signed_transaction(
    policy: &AptosMultiKey,
    transfer: &AptosTransfer,
    signatures: &[MemberSignature],
) -> Result<Vec<u8>, SendError> {
    let members = signers(signatures)?;
    if members.len() < usize::from(policy.required) {
        return Err(SendError::invalid(
            "The account does not yet carry the signatures it requires.",
        ));
    }
    let mut ordered = signatures.to_vec();
    ordered.sort_by_key(|signature| signature.member);
    let mut out = transfer.raw()?;
    out.push(4); // TransactionAuthenticator::SingleSender
    out.extend(account_authenticator(
        policy,
        ordered.iter().map(|signature| {
            let scheme = match policy.keys[signature.member] {
                AptosKey::Ed25519(_) => 0,
                AptosKey::Secp256k1(_) => 1,
            };
            (signature.member, scheme, signature.signature)
        }),
    ));
    Ok(out)
}

/// An `AccountAuthenticator::MultiKey`: the MultiKey, then each signature in
/// member order as an `AnySignature` (its scheme, then its 64 bytes), then
/// the bitmap of who signed (member 0 the highest bit of the first of four
/// bytes).
fn account_authenticator(
    policy: &AptosMultiKey,
    signatures: impl ExactSizeIterator<Item = (usize, u8, [u8; 64])>,
) -> Vec<u8> {
    let mut out = vec![3]; // AccountAuthenticator::MultiKey
    out.extend(policy.bcs());
    super::bcs::uleb(signatures.len(), &mut out);
    let mut bitmap = [0u8; 4];
    for (member, scheme, signature) in signatures {
        out.extend([scheme, 64]);
        out.extend(signature);
        bitmap[member / 8] |= 0x80 >> (member % 8);
    }
    out.push(4);
    out.extend(bitmap);
    out
}

/// The account authenticator a simulation carries, as the Aptos TS SDK
/// writes it (`getAuthenticatorForSimulation`): every member signing, each
/// with an all-zero Ed25519 signature, whatever its key's scheme. A node
/// refuses to simulate a transaction whose signature verifies and executes
/// one without verifying it, but checks the MultiKey's authentication key
/// against the account's; and every member's signature makes the
/// transaction as long as it can be signed, which its gas is charged by.
fn simulation_authenticator(policy: &AptosMultiKey) -> Vec<u8> {
    account_authenticator(
        policy,
        (0..policy.keys.len()).map(|member| (member, 0, [0; 64])),
    )
}

/// `transfer` as a simulation takes it signed by the account, paying its
/// own gas: a `SingleSender` authenticator (4) holding the simulation's
/// MultiKey authenticator.
pub(crate) fn simulation(
    policy: &AptosMultiKey,
    transfer: &AptosTransfer,
) -> Result<Vec<u8>, SendError> {
    let mut out = transfer.raw()?;
    out.push(4);
    out.extend(simulation_authenticator(policy));
    Ok(out)
}

/// `transfer` as a simulation takes it with its gas paid by nobody: a
/// `FeePayer` authenticator (3) with the account's simulation authenticator,
/// no secondary signers, and fee payer `0x0` holding no account
/// authenticator (4). A node skips the gas payment of a simulation whose fee
/// payer is `0x0`, so what the account holds does not limit the gas it
/// measures.
pub(crate) fn sponsored_simulation(
    policy: &AptosMultiKey,
    transfer: &AptosTransfer,
) -> Result<Vec<u8>, SendError> {
    let mut out = transfer.raw()?;
    out.push(3);
    out.extend(simulation_authenticator(policy));
    out.extend([0, 0]);
    out.extend([0; 32]);
    out.push(4);
    Ok(out)
}

/// The committed transaction's hash: SHA3-256 of SHA3-256 of
/// `APTOS::Transaction`, the user-transaction variant and the signed
/// transaction.
pub(crate) fn transaction_hash(signed: &[u8]) -> String {
    let prefix = Sha3_256::digest(b"APTOS::Transaction");
    let digest = Sha3_256::new()
        .chain_update(prefix)
        .chain_update([0])
        .chain_update(signed)
        .finalize();
    format!("0x{}", hex::encode(digest))
}

#[cfg(test)]
#[path = "tests/aptos_multikey.rs"]
mod tests;
