//! XRP Ledger multi-signing: a Payment, or a change of the signer list
//! (`SignerListSet`), an account's signer list authorizes, or its master key
//! alone where it has no list.
//!
//! Every field is fixed before the first signature, so what a signer
//! reviews is the transaction itself. Each signer signs the transaction's
//! signing fields under the `SMT\0` prefix followed by its own account id,
//! with its account's master key; the signatures go in `Signers`, sorted by
//! account id, and the transaction carries an empty `SigningPubKey`. The fee
//! is the base fee times one more than the signatures it may carry, and
//! `LastLedgerSequence` bounds how long signatures can be gathered. The
//! account's own master key signs as it signs any transaction: over the
//! fields under `STX\0`, its key the `SigningPubKey` and its signature the
//! `TxnSignature`.
//!
//! A blob read from elsewhere is decoded and encoded again as written here:
//! one that does not come out byte for byte the same carries something no
//! review here shows, and is refused. A signature made with a signer's
//! regular key cannot be checked without reading that account, so only a
//! signer's master key is accepted.

use secp256k1::{Message, PublicKey, Secp256k1, SecretKey, ecdsa::Signature};

use crate::api::xrpl_json_rpc::{MAX_SIGNERS, XrpSignerList};
use crate::derivation::primitives::ByteReader;
use crate::derivation::xrp::{account_id_of_key, address_of_account_id};
use crate::registry::xrpl_amount::{IouValue, XrplCurrency, XrplIssue};
use crate::send::error::SendError;
use crate::send::xrp::{
    IssuedAmount, PaymentAmount, XrpFields, XrpTransaction, push_vl, sha512_half,
};

/// A session's transaction, every field but the signatures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct XrpSessionTransaction {
    pub account: [u8; 20],
    pub action: XrpAction,
    pub fee_drops: u64,
    pub sequence: u32,
    pub last_ledger_sequence: u32,
}

/// What a session's transaction does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum XrpAction {
    /// Delivers `amount`, spending at most `send_max` of the same issued
    /// currency where its issuer's transfer rate takes a share.
    Payment {
        destination: [u8; 20],
        destination_tag: Option<u32>,
        amount: PaymentAmount,
        send_max: Option<IssuedAmount>,
    },
    /// Replaces the account's signer list; with a quorum of zero and no
    /// entries, removes it.
    SignerList {
        quorum: u32,
        entries: Vec<([u8; 20], u16)>,
    },
}

/// One signer's entry in `Signers`, or the account's own signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct XrpSigner {
    pub account: [u8; 20],
    pub public_key: Vec<u8>,
    pub signature: Vec<u8>,
}

/// The signatures a transaction carries. One nobody signed has an empty
/// `List`, whoever is to sign it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum XrpSignatures {
    /// `Signers`: accounts on the signer list.
    List(Vec<XrpSigner>),
    /// `SigningPubKey` and `TxnSignature`: the account's own master key.
    Master(XrpSigner),
}

impl XrpAction {
    /// Refused unless the ledger would take it from `account`: a payment
    /// spends the currency it delivers and enough of it, and a list names 1
    /// to 32 other accounts once each, their weights meeting its quorum
    /// (rippled's `SignerListSet::validateQuorumAndSignerEntries`).
    fn check(&self, account: &[u8; 20]) -> Result<(), SendError> {
        match self {
            Self::Payment { send_max: None, .. } => Ok(()),
            Self::Payment {
                amount,
                send_max: Some(send_max),
                ..
            } => match amount {
                PaymentAmount::Issued(amount)
                    if amount.issue == send_max.issue && send_max.value >= amount.value =>
                {
                    Ok(())
                }
                _ => Err(SendError::invalid(
                    "XRP: the most a payment spends must cover what it delivers",
                )),
            },
            Self::SignerList { quorum: 0, entries } if entries.is_empty() => Ok(()),
            Self::SignerList { quorum, entries } => {
                if entries.iter().any(|(signer, _)| signer == account) {
                    return Err(SendError::invalid(
                        "An account cannot be a signer on its own signer list.",
                    ));
                }
                let distinct: std::collections::BTreeSet<_> =
                    entries.iter().map(|(signer, _)| signer).collect();
                let total: u64 = entries.iter().map(|(_, weight)| u64::from(*weight)).sum();
                if entries.len() > MAX_SIGNERS
                    || distinct.len() != entries.len()
                    || entries.iter().any(|(_, weight)| *weight == 0)
                    || !(1..=total).contains(&u64::from(*quorum))
                {
                    return Err(SendError::invalid(
                        "The ledger takes no such signer list: it names 1 to 32 other accounts once each, their weights meeting its quorum.",
                    ));
                }
                Ok(())
            }
        }
    }
}

impl XrpSessionTransaction {
    /// The transaction's fields in canonical order, with `signing_key` as
    /// its `SigningPubKey`, its signature once there is one, and the
    /// `Signers` array, which signing leaves out.
    fn fields(
        &self,
        signing_key: &[u8],
        signature: Option<&[u8]>,
        signers: &[XrpSigner],
    ) -> Result<Vec<u8>, SendError> {
        self.action.check(&self.account)?;
        let (transaction, destination) = match &self.action {
            XrpAction::Payment {
                destination,
                destination_tag,
                amount,
                send_max,
            } => (
                XrpTransaction::Payment {
                    amount,
                    send_max: send_max.as_ref(),
                },
                Some((*destination, *destination_tag)),
            ),
            XrpAction::SignerList { quorum, .. } => {
                (XrpTransaction::SignerListSet { quorum: *quorum }, None)
            }
        };
        let mut out = XrpFields {
            transaction,
            account: self.account,
            destination,
            fee_drops: self.fee_drops,
            sequence: self.sequence,
            last_ledger_sequence: self.last_ledger_sequence,
        }
        .encode(signing_key, signature)?;
        if !signers.is_empty() {
            out.push(0xf3); // Signers
            for signer in signers {
                out.extend([0xe0, 0x10]); // Signer
                out.push(0x73);
                push_vl(&mut out, &signer.public_key);
                out.push(0x74);
                push_vl(&mut out, &signer.signature);
                out.push(0x81);
                push_vl(&mut out, &signer.account);
                out.push(0xe1);
            }
            out.push(0xf1);
        }
        if let XrpAction::SignerList { entries, .. } = &self.action
            && !entries.is_empty()
        {
            out.push(0xf4); // SignerEntries
            for (account, weight) in entries {
                out.push(0xeb); // SignerEntry
                out.push(0x13);
                out.extend(weight.to_be_bytes());
                out.push(0x81);
                push_vl(&mut out, account);
                out.push(0xe1);
            }
            out.push(0xf1);
        }
        Ok(out)
    }

    /// What `signer` signs as an account on the list: `SMT\0`, the signing
    /// fields, its account id.
    pub(crate) fn multisigning_data(&self, signer: &[u8; 20]) -> Result<Vec<u8>, SendError> {
        let mut data = b"SMT\0".to_vec();
        data.extend(self.fields(&[], None, &[])?);
        data.extend(signer);
        Ok(data)
    }

    /// What the account's own `public_key` signs: `STX\0` and the signing
    /// fields, which hold the key.
    pub(crate) fn signing_data(&self, public_key: &[u8]) -> Result<Vec<u8>, SendError> {
        let mut data = b"STX\0".to_vec();
        data.extend(self.fields(public_key, None, &[])?);
        Ok(data)
    }

    /// The transaction with `signatures` as the ledger takes it: a list's
    /// signers sorted by account id.
    pub(crate) fn blob(&self, signatures: &XrpSignatures) -> Result<Vec<u8>, SendError> {
        match signatures {
            XrpSignatures::List(signers) => {
                let mut signers = signers.clone();
                signers.sort_by_key(|signer| signer.account);
                self.fields(&[], None, &signers)
            }
            XrpSignatures::Master(own) => self.fields(&own.public_key, Some(&own.signature), &[]),
        }
    }

    /// What signing commits to, the same for every signer: SHA-512Half of
    /// the signing fields.
    pub(crate) fn digest(&self) -> Result<[u8; 32], SendError> {
        let mut data = b"SMT\0".to_vec();
        data.extend(self.fields(&[], None, &[])?);
        Ok(sha512_half(&data))
    }
}

impl<'a> ByteReader<'a, SendError> {
    fn vl(&mut self) -> Result<&'a [u8], SendError> {
        let first = self.take(1)?[0] as usize;
        let length = match first {
            0..=192 => first,
            193..=240 => 193 + (first - 193) * 256 + self.take(1)?[0] as usize,
            _ => return Err(unread()),
        };
        self.take(length)
    }

    fn drops(&mut self) -> Result<u64, SendError> {
        let value = u64::from_be_bytes(self.take(8)?.try_into().expect("8 bytes"));
        if value & 0xc000_0000_0000_0000 != 0x4000_0000_0000_0000 {
            return Err(unread());
        }
        Ok(value & !0x4000_0000_0000_0000)
    }

    /// An issued-currency amount: a positive value in the ledger's own
    /// normal form, a currency code it takes, and the issuer.
    fn issued_amount(&mut self) -> Result<IssuedAmount, SendError> {
        let bits = self.u64_be()?;
        let currency = XrplCurrency(self.array()?);
        let issuer = address_of_account_id(&self.array()?)?;
        let value = IouValue {
            negative: bits & (1 << 62) == 0,
            mantissa: bits & ((1 << 54) - 1),
            exponent: ((bits >> 54) & 0xff) as i32 - 97,
        };
        if bits >> 63 != 1
            || value.is_zero()
            || value.negative
            || IouValue::parse(&value.to_decimal()) != Some(value)
        {
            return Err(unread());
        }
        XrplCurrency::parse(&hex::encode_upper(currency.0)).map_err(|_| unread())?;
        Ok(IssuedAmount {
            issue: XrplIssue { currency, issuer },
            value,
        })
    }

    fn account(&mut self) -> Result<[u8; 20], SendError> {
        self.vl()?.try_into().map_err(|_| unread())
    }

    fn expect(&mut self, bytes: &[u8]) -> Result<(), SendError> {
        (self.take(bytes.len())? == bytes)
            .then_some(())
            .ok_or_else(unread)
    }

    fn next_is(&self, bytes: &[u8]) -> bool {
        self.rest().starts_with(bytes)
    }

    /// Whether `bytes` come next, taking them when they do.
    fn skips(&mut self, bytes: &[u8]) -> Result<bool, SendError> {
        let next = self.next_is(bytes);
        if next {
            self.take(bytes.len())?;
        }
        Ok(next)
    }

    /// The rest of a `Signers` array, its opening byte read.
    fn signers(&mut self) -> Result<Vec<XrpSigner>, SendError> {
        let mut signers = Vec::new();
        while self.skips(&[0xe0, 0x10])? {
            self.expect(&[0x73])?;
            let public_key = self.vl()?.to_vec();
            self.expect(&[0x74])?;
            let signature = self.vl()?.to_vec();
            self.expect(&[0x81])?;
            let account = self.account()?;
            self.expect(&[0xe1])?;
            signers.push(XrpSigner {
                account,
                public_key,
                signature,
            });
        }
        self.expect(&[0xf1])?;
        Ok(signers)
    }

    /// The rest of a `SignerEntries` array, its opening byte read.
    fn signer_entries(&mut self) -> Result<Vec<([u8; 20], u16)>, SendError> {
        let mut entries = Vec::new();
        while self.skips(&[0xeb])? {
            self.expect(&[0x13])?;
            let weight = u16::from_be_bytes(self.array()?);
            self.expect(&[0x81])?;
            entries.push((self.account()?, weight));
            self.expect(&[0xe1])?;
        }
        self.expect(&[0xf1])?;
        Ok(entries)
    }
}

fn unread() -> SendError {
    SendError::invalid(
        "The transaction is not an XRP Ledger payment or signer list change as Spectra writes one.",
    )
}

/// `blob` as a session's transaction and its signatures, refused unless
/// encoding them again gives `blob` byte for byte.
pub(crate) fn decode(blob: &[u8]) -> Result<(XrpSessionTransaction, XrpSignatures), SendError> {
    let mut reader = ByteReader::new(blob, |_| unread());
    reader.expect(&[0x12])?;
    let pays = match reader.array::<2>()? {
        [0x00, 0x00] => true,
        [0x00, 0x0c] => false,
        _ => return Err(unread()),
    };
    reader.expect(&[0x22, 0, 0, 0, 0, 0x24])?;
    let sequence = reader.u32_be()?;
    let destination_tag = if pays && reader.skips(&[0x2e])? {
        Some(reader.u32_be()?)
    } else {
        None
    };
    reader.expect(&[0x20, 0x1b])?;
    let last_ledger_sequence = reader.u32_be()?;
    let mut quorum = 0;
    let mut amount = PaymentAmount::Drops(0);
    if pays {
        reader.expect(&[0x61])?;
        // An issued currency's amount has its first bit set, XRP's not.
        amount = if reader.rest().first().is_some_and(|byte| byte >> 7 == 1) {
            PaymentAmount::Issued(reader.issued_amount()?)
        } else {
            PaymentAmount::Drops(reader.drops()?)
        };
    } else {
        reader.expect(&[0x20, 0x23])?;
        quorum = reader.u32_be()?;
    }
    reader.expect(&[0x68])?;
    let fee_drops = reader.drops()?;
    let send_max = if pays && reader.skips(&[0x69])? {
        Some(reader.issued_amount()?)
    } else {
        None
    };
    reader.expect(&[0x73])?;
    let own_key = reader.vl()?.to_vec();
    let own_signature = if own_key.is_empty() {
        None
    } else {
        reader.expect(&[0x74])?;
        Some(reader.vl()?.to_vec())
    };
    reader.expect(&[0x81])?;
    let account = reader.account()?;
    let action = if pays {
        reader.expect(&[0x83])?;
        Some(XrpAction::Payment {
            destination: reader.account()?,
            destination_tag,
            amount,
            send_max,
        })
    } else {
        None
    };
    let signers = if own_signature.is_none() && reader.skips(&[0xf3])? {
        reader.signers()?
    } else {
        Vec::new()
    };
    let action = match action {
        Some(payment) => payment,
        None => XrpAction::SignerList {
            quorum,
            entries: if reader.skips(&[0xf4])? {
                reader.signer_entries()?
            } else {
                Vec::new()
            },
        },
    };
    if !reader.is_empty() {
        return Err(unread());
    }
    let transaction = XrpSessionTransaction {
        account,
        action,
        fee_drops,
        sequence,
        last_ledger_sequence,
    };
    let signatures = match own_signature {
        Some(signature) => XrpSignatures::Master(XrpSigner {
            account,
            public_key: own_key,
            signature,
        }),
        None => XrpSignatures::List(signers),
    };
    if transaction.blob(&signatures)? != blob {
        return Err(unread());
    }
    Ok((transaction, signatures))
}

/// `data` signed by `private_key`, whose account `data` is written for.
fn signed(
    private_key: &[u8],
    data: impl FnOnce(&[u8; 20], &[u8]) -> Result<Vec<u8>, SendError>,
) -> Result<XrpSigner, SendError> {
    let secp = Secp256k1::new();
    let secret =
        SecretKey::from_slice(private_key).map_err(|_| SendError::invalid("invalid XRP key"))?;
    let public = PublicKey::from_secret_key(&secp, &secret);
    let account = account_id_of_key(&public);
    let public_key = public.serialize().to_vec();
    let digest = sha512_half(&data(&account, &public_key)?);
    let signature = secp.sign_ecdsa(&Message::from_digest(digest), &secret);
    Ok(XrpSigner {
        account,
        public_key,
        signature: signature.serialize_der().to_vec(),
    })
}

/// Sign `transaction` as an account on the list, with its master key.
pub(crate) fn sign(
    transaction: &XrpSessionTransaction,
    private_key: &[u8],
) -> Result<XrpSigner, SendError> {
    signed(private_key, |account, _| {
        transaction.multisigning_data(account)
    })
}

/// Sign `transaction` as the account it spends from, with its master key.
pub(crate) fn sign_as_master(
    transaction: &XrpSessionTransaction,
    private_key: &[u8],
) -> Result<XrpSigner, SendError> {
    signed(private_key, |_, public_key| {
        transaction.signing_data(public_key)
    })
}

/// Whether `signer`'s signature of `data` is valid by its account's master
/// key: the key is the account's own, and the signature verifies, low-S.
fn verifies(signer: &XrpSigner, data: &[u8]) -> bool {
    let Ok(key) = PublicKey::from_slice(&signer.public_key) else {
        return false;
    };
    if account_id_of_key(&key) != signer.account {
        return false;
    }
    let Ok(signature) = Signature::from_der(&signer.signature) else {
        return false;
    };
    let mut normalized = signature;
    normalized.normalize_s();
    if normalized != signature {
        return false;
    }
    Secp256k1::verification_only()
        .verify_ecdsa(&Message::from_digest(sha512_half(data)), &signature, &key)
        .is_ok()
}

/// Whether `signer` is a valid signature of `transaction` as an account on
/// the list.
pub(crate) fn verify(transaction: &XrpSessionTransaction, signer: &XrpSigner) -> bool {
    transaction
        .multisigning_data(&signer.account)
        .is_ok_and(|data| verifies(signer, &data))
}

/// Whether `own` is a valid signature of `transaction` by the master key of
/// the account it spends from.
pub(crate) fn verify_as_master(transaction: &XrpSessionTransaction, own: &XrpSigner) -> bool {
    own.account == transaction.account
        && transaction
            .signing_data(&own.public_key)
            .is_ok_and(|data| verifies(own, &data))
}

/// `signatures` judged against who signs for the account: `list` where it
/// has one, each a valid master-key signature by a listed account, none
/// twice; else its own master key. The signers' addresses and summed
/// weight, the master key's 1.
pub(crate) fn signed_weight(
    transaction: &XrpSessionTransaction,
    list: Option<&XrpSignerList>,
    signatures: &XrpSignatures,
) -> Result<(Vec<String>, u64), SendError> {
    let invalid = |address: &str| {
        SendError::refused(
            "%@'s signature is not a valid one by its master key.",
            [address],
        )
    };
    let signers = match signatures {
        XrpSignatures::List(signers) => signers,
        XrpSignatures::Master(own) => {
            if list.is_some() {
                return Err(SendError::invalid(
                    "The account's own key signed, but its signer list is to sign this session.",
                ));
            }
            let address = address_of_account_id(&own.account)?;
            if !verify_as_master(transaction, own) {
                return Err(invalid(&address));
            }
            return Ok((vec![address], 1));
        }
    };
    let weight_of = |address: &str| list.map_or(0, |list| list.weight_of(address));
    let mut addresses: Vec<String> = Vec::new();
    for signer in signers {
        let address = address_of_account_id(&signer.account)?;
        if weight_of(&address) == 0 {
            return Err(SendError::refused(
                "%@ signed, but is not on the account's signer list.",
                [address.as_str()],
            ));
        }
        if !verify(transaction, signer) {
            return Err(invalid(&address));
        }
        if addresses.contains(&address) {
            return Err(SendError::refused("%@ signed twice.", [address.as_str()]));
        }
        addresses.push(address);
    }
    let weight = addresses.iter().map(|address| weight_of(address)).sum();
    Ok((addresses, weight))
}

#[cfg(test)]
#[path = "tests/xrp_multisig.rs"]
mod tests;
