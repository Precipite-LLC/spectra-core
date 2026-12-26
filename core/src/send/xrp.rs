//! XRP send: build + sign Payment (XRP or an issued currency), TrustSet
//! and AccountDelete transactions, and the fields of a SignerListSet, which
//! `send::xrp_multisig` signs (binary codec).

use crate::send::error::SendError;

use crate::derivation::xrp::decode_xrp_address;

/// XRP's native amount encoding reserves its high bits for asset/sign flags.
/// The protocol also caps XRP amounts to the original supply, 10^17 drops.
pub(crate) fn validate_drops(drops: u128) -> Result<(), SendError> {
    if !(1..=100_000_000_000_000_000).contains(&drops) {
        return Err(SendError::Invalid(
            "XRP amount and fee must be positive and at most 100000000000 XRP".into(),
        ));
    }
    Ok(())
}

/// A classic address's account id.
pub(crate) fn account_id(address: &str) -> Result<[u8; 20], SendError> {
    decode_xrp_address(address)?
        .try_into()
        .map_err(|_| SendError::invalid("Not an XRP address."))
}

// ── XRP binary codec (Payment, TrustSet, AccountDelete and SignerListSet)

/// An issued-currency amount: a value of one issuer's currency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IssuedAmount {
    pub issue: crate::registry::xrpl_amount::XrplIssue,
    pub value: crate::registry::xrpl_amount::IouValue,
}

impl IssuedAmount {
    /// The 48 bytes of an `Amount` field: value, currency, issuer.
    fn encode(&self, out: &mut Vec<u8>) -> Result<(), SendError> {
        out.extend_from_slice(&self.value.to_bytes());
        out.extend_from_slice(&self.issue.currency.0);
        out.extend_from_slice(&account_id(&self.issue.issuer)?);
        Ok(())
    }
}

/// What a Payment delivers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PaymentAmount {
    Drops(u64),
    Issued(IssuedAmount),
}

/// The transaction types Spectra signs, by their `TransactionType` code.
pub(super) enum XrpTransaction<'a> {
    /// Delivers `amount` to `Destination`, spending at most `send_max` of
    /// the sender's issued currency when an issuer's transfer rate takes a
    /// share on the way.
    Payment {
        amount: &'a PaymentAmount,
        send_max: Option<&'a IssuedAmount>,
    },
    /// Deletes the account and sends everything it holds, less the fee, to
    /// `Destination`.
    AccountDelete,
    /// Sets the account's trust line to `limit`'s issuer and currency, with
    /// rippling through the account switched off. A limit of zero on an
    /// empty line removes it.
    TrustSet { limit: &'a IssuedAmount },
    /// Replaces the account's signer list with one that needs `quorum`, or
    /// removes it with a quorum of zero. Its `SignerEntries` go after a
    /// multi-signed transaction's `Signers`, so whoever encodes one appends
    /// them.
    SignerListSet { quorum: u32 },
}

/// `tfSetNoRipple`: an account that is not an issuer does not let others'
/// payments pass through its trust lines.
const TF_SET_NO_RIPPLE: u32 = 0x0002_0000;

/// How many ledgers past the current one a transaction may still be
/// included in: xrpl.js's `LEDGER_OFFSET`, about a minute. A transaction
/// without a `LastLedgerSequence` stays valid for as long as its sequence
/// is unused, so one the network did not take could be delivered later by
/// whoever kept it.
pub(crate) const LAST_LEDGER_OFFSET: u32 = 20;

/// The `LastLedgerSequence` of a transaction this module signed, from its
/// blob: the fields before it are the ones [`XrpFields::encode`] writes.
pub(crate) fn last_ledger_sequence(signed_hex: &str) -> Result<u32, SendError> {
    let malformed = || SendError::invalid("XRP: the signed transaction is not one Spectra wrote");
    let blob = hex::decode(signed_hex).map_err(|_| malformed())?;
    // TransactionType, Flags and Sequence, then an optional DestinationTag.
    let mut at = 0;
    for (tag, width) in [(0x12u8, 2usize), (0x22, 4), (0x24, 4)] {
        if blob.get(at) != Some(&tag) {
            return Err(malformed());
        }
        at += 1 + width;
    }
    if blob.get(at) == Some(&0x2e) {
        at += 5;
    }
    match blob.get(at..at + 6) {
        Some([0x20, 0x1b, ledger @ ..]) => Ok(u32::from_be_bytes(
            ledger.try_into().map_err(|_| malformed())?,
        )),
        _ => Err(malformed()),
    }
}

/// Build and sign an XRP Payment transaction.
/// Returns the signed tx blob as an uppercase hex string.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_signed_payment(
    from: &str,
    to: &str,
    destination_tag: Option<u32>,
    amount: &PaymentAmount,
    send_max: Option<&IssuedAmount>,
    fee_drops: u64,
    sequence: u32,
    last_ledger_sequence: u32,
    private_key_bytes: &[u8],
    public_key_hex: &str,
) -> Result<String, SendError> {
    if let (PaymentAmount::Issued(amount), Some(send_max)) = (amount, send_max)
        && (amount.issue != send_max.issue || send_max.value < amount.value)
    {
        return Err(SendError::invalid(
            "XRP: the most a payment spends must cover what it delivers",
        ));
    }
    build_signed(
        &XrpFields {
            transaction: XrpTransaction::Payment { amount, send_max },
            account: account_id(from)?,
            destination: Some((account_id(to)?, destination_tag)),
            fee_drops,
            sequence,
            last_ledger_sequence,
        },
        private_key_bytes,
        public_key_hex,
    )
}

/// Build and sign an XRP TrustSet: the account `from` trusts `limit`'s
/// issuer for up to its value of that currency.
pub(crate) fn build_signed_trust_set(
    from: &str,
    limit: &IssuedAmount,
    fee_drops: u64,
    sequence: u32,
    last_ledger_sequence: u32,
    private_key_bytes: &[u8],
    public_key_hex: &str,
) -> Result<String, SendError> {
    if limit.value.negative || limit.issue.issuer == from {
        return Err(SendError::invalid(
            "XRP: a trust line is to another account, for a limit of zero or more",
        ));
    }
    build_signed(
        &XrpFields {
            transaction: XrpTransaction::TrustSet { limit },
            account: account_id(from)?,
            destination: None,
            fee_drops,
            sequence,
            last_ledger_sequence,
        },
        private_key_bytes,
        public_key_hex,
    )
}

/// Build and sign an XRP AccountDelete transaction: the account `from` is
/// removed and its balance, less the fee, goes to `to`, with
/// `destination_tag` when the destination asks for one. The network charges
/// at least the owner reserve as its fee.
pub fn build_signed_account_delete(
    from: &str,
    to: &str,
    destination_tag: Option<u32>,
    fee_drops: u64,
    sequence: u32,
    last_ledger_sequence: u32,
    private_key_bytes: &[u8],
    public_key_hex: &str,
) -> Result<String, SendError> {
    if from == to {
        return Err(SendError::Invalid(
            "XRP: an account cannot be deleted into itself".into(),
        ));
    }
    build_signed(
        &XrpFields {
            transaction: XrpTransaction::AccountDelete,
            account: account_id(from)?,
            destination: Some((account_id(to)?, destination_tag)),
            fee_drops,
            sequence,
            last_ledger_sequence,
        },
        private_key_bytes,
        public_key_hex,
    )
}

/// `fields` signed by the one key `public_key_hex` names, in uppercase hex.
fn build_signed(
    fields: &XrpFields<'_>,
    private_key_bytes: &[u8],
    public_key_hex: &str,
) -> Result<String, SendError> {
    use secp256k1::{Message, Secp256k1, SecretKey};

    let public_key = hex::decode(public_key_hex)
        .map_err(|e| SendError::Invalid(format!("pubkey hex: {e}").into()))?;
    // Signing payload: "STX\0" and the canonical unsigned fields.
    let mut signing_payload = b"STX\0".to_vec();
    signing_payload.extend_from_slice(&fields.encode(&public_key, None)?);

    let msg_hash = sha512_half(&signing_payload);
    let secp = Secp256k1::new();
    let secret_key = SecretKey::from_slice(private_key_bytes)
        .map_err(|e| SendError::Invalid(format!("invalid key: {e}").into()))?;
    let msg = Message::from_digest_slice(&msg_hash)
        .map_err(|e| SendError::Internal(format!("msg: {e}")))?;
    let sig = secp.sign_ecdsa(&msg, &secret_key);
    let der_sig = sig.serialize_der();
    Ok(hex::encode_upper(
        fields.encode(&public_key, Some(der_sig.as_ref()))?,
    ))
}

/// A transaction, every field but the ones that authorize it: the signing
/// key and its signature, or a multi-signed transaction's `Signers`.
pub(super) struct XrpFields<'a> {
    pub transaction: XrpTransaction<'a>,
    pub account: [u8; 20],
    /// The destination and its tag, when the transaction has one.
    pub destination: Option<([u8; 20], Option<u32>)>,
    pub fee_drops: u64,
    pub sequence: u32,
    pub last_ledger_sequence: u32,
}

impl XrpFields<'_> {
    /// The canonical STObject, its fields in type-code then field-code
    /// order, with `signing_key` as its `SigningPubKey` and `signature` once
    /// there is one. A multi-signed transaction's key is empty, and its
    /// `Signers` go after every field here.
    pub(super) fn encode(
        &self,
        signing_key: &[u8],
        signature: Option<&[u8]>,
    ) -> Result<Vec<u8>, SendError> {
        validate_drops(u128::from(self.fee_drops))?;
        let mut out = Vec::new();
        // TransactionType, field 2, type 1 (UInt16): Payment 0,
        // SignerListSet 12, TrustSet 20, AccountDelete 21.
        let (code, flags): (u16, u32) = match &self.transaction {
            XrpTransaction::Payment { .. } => (0, 0),
            XrpTransaction::SignerListSet { .. } => (12, 0),
            XrpTransaction::TrustSet { .. } => (20, TF_SET_NO_RIPPLE),
            XrpTransaction::AccountDelete => (21, 0),
        };
        out.push(0x12);
        out.extend_from_slice(&code.to_be_bytes());
        // Flags, field 2, type 2 (UInt32)
        out.push(0x22);
        out.extend_from_slice(&flags.to_be_bytes());
        // Sequence, field 4, type 2
        out.push(0x24);
        out.extend_from_slice(&self.sequence.to_be_bytes());
        if let Some((_, Some(tag))) = self.destination {
            // DestinationTag, field 14, type 2
            out.push(0x2e);
            out.extend_from_slice(&tag.to_be_bytes());
        }
        // LastLedgerSequence, field 27, type 2: a field code past 15 takes a
        // byte of its own.
        out.extend_from_slice(&[0x20, 0x1b]);
        out.extend_from_slice(&self.last_ledger_sequence.to_be_bytes());
        match &self.transaction {
            XrpTransaction::Payment { amount, .. } => {
                // Amount, field 1, type 6 (Amount); XRP is 0x4000000000000000 | drops.
                out.push(0x61);
                match amount {
                    PaymentAmount::Drops(drops) => {
                        validate_drops(u128::from(*drops))?;
                        out.extend_from_slice(&(0x4000_0000_0000_0000 | drops).to_be_bytes());
                    }
                    PaymentAmount::Issued(issued) => {
                        if issued.value.is_zero() || issued.value.negative {
                            return Err(SendError::invalid(
                                "XRP: a payment delivers a positive amount",
                            ));
                        }
                        issued.encode(&mut out)?;
                    }
                }
            }
            XrpTransaction::TrustSet { limit } => {
                // LimitAmount, field 3, type 6
                out.push(0x63);
                limit.encode(&mut out)?;
            }
            XrpTransaction::SignerListSet { quorum } => {
                // SignerQuorum, field 35, type 2
                out.extend_from_slice(&[0x20, 0x23]);
                out.extend_from_slice(&quorum.to_be_bytes());
            }
            XrpTransaction::AccountDelete => {}
        }
        // Fee, field 8, type 6
        out.push(0x68);
        out.extend_from_slice(&(0x4000_0000_0000_0000 | self.fee_drops).to_be_bytes());
        if let XrpTransaction::Payment {
            send_max: Some(send_max),
            ..
        } = &self.transaction
        {
            // SendMax, field 9, type 6
            out.push(0x69);
            send_max.encode(&mut out)?;
        }
        // SigningPubKey, field 3, type 7 (VL)
        out.push(0x73);
        push_vl(&mut out, signing_key);
        if let Some(signature) = signature {
            // TxnSignature, field 4, type 7 (VL)
            out.push(0x74);
            push_vl(&mut out, signature);
        }
        // Account, field 1, type 8 (AccountID)
        out.push(0x81);
        push_vl(&mut out, &self.account);
        if let Some((destination, _)) = &self.destination {
            // Destination, field 3, type 8
            out.push(0x83);
            push_vl(&mut out, destination);
        }
        Ok(out)
    }
}

/// A signed transaction's id, single- or multi-signed: SHA-512Half of the
/// `TXN\0` prefix and the whole serialization, as rippled's
/// `STTx::getTransactionID` hashes it.
pub(crate) fn transaction_hash(blob: &[u8]) -> [u8; 32] {
    let mut data = b"TXN\0".to_vec();
    data.extend_from_slice(blob);
    sha512_half(&data)
}

/// [`transaction_hash`] of a signed blob in hex, spelled as rippled names a
/// transaction: in uppercase hex.
pub(crate) fn transaction_id(signed_hex: &str) -> Result<String, SendError> {
    let blob = hex::decode(signed_hex)
        .map_err(|_| SendError::invalid("XRP: the signed transaction is not hex"))?;
    Ok(hex::encode_upper(transaction_hash(&blob)))
}

pub(super) fn push_vl(out: &mut Vec<u8>, data: &[u8]) {
    let len = data.len();
    if len < 193 {
        out.push(len as u8);
    } else {
        // Extended VL (simplified: only handles up to 12480 bytes)
        let adjusted = len - 193;
        out.push(193 + (adjusted / 256) as u8);
        out.push((adjusted % 256) as u8);
    }
    out.extend_from_slice(data);
}

pub(super) fn sha512_half(data: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha512};
    let hash = Sha512::digest(data);
    let mut out = [0u8; 32];
    out.copy_from_slice(&hash[..32]);
    out
}

#[cfg(test)]
#[path = "tests/xrp.rs"]
mod tests;
