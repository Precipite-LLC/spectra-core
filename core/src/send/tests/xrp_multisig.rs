//! Multi-signed and master-signed XRP Ledger transactions against xrpl.js's
//! (`xrp-multisig.json`, from tests/vectors/generate-xrp-multisig-vectors.cjs).

use super::*;
use crate::send::xrp::account_id;
use serde_json::Value;

fn fixture() -> Value {
    serde_json::from_str(include_str!("../../../tests/fixtures/xrp-multisig.json")).unwrap()
}

fn issued(value: &Value) -> IssuedAmount {
    IssuedAmount {
        issue: XrplIssue {
            currency: XrplCurrency::parse(value["currency"].as_str().unwrap()).unwrap(),
            issuer: value["issuer"].as_str().unwrap().into(),
        },
        value: IouValue::parse(value["value"].as_str().unwrap()).unwrap(),
    }
}

/// xrpl.js's JSON of a transaction as a session's.
fn transaction(tx: &Value) -> XrpSessionTransaction {
    let account = |field: &str| account_id(tx[field].as_str().unwrap()).unwrap();
    let action = match tx["TransactionType"].as_str().unwrap() {
        "Payment" => XrpAction::Payment {
            destination: account("Destination"),
            destination_tag: tx["DestinationTag"].as_u64().map(|tag| tag as u32),
            amount: match tx["Amount"].as_str() {
                Some(drops) => PaymentAmount::Drops(drops.parse().unwrap()),
                None => PaymentAmount::Issued(issued(&tx["Amount"])),
            },
            send_max: tx.get("SendMax").map(issued),
        },
        "SignerListSet" => XrpAction::SignerList {
            quorum: tx["SignerQuorum"].as_u64().unwrap() as u32,
            entries: tx["SignerEntries"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|entry| {
                    let entry = &entry["SignerEntry"];
                    (
                        account_id(entry["Account"].as_str().unwrap()).unwrap(),
                        entry["SignerWeight"].as_u64().unwrap() as u16,
                    )
                })
                .collect(),
        },
        other => panic!("{other}"),
    };
    XrpSessionTransaction {
        account: account("Account"),
        action,
        fee_drops: tx["Fee"].as_str().unwrap().parse().unwrap(),
        sequence: tx["Sequence"].as_u64().unwrap() as u32,
        last_ledger_sequence: tx["LastLedgerSequence"].as_u64().unwrap() as u32,
    }
}

fn list(fixture: &Value) -> XrpSignerList {
    XrpSignerList {
        quorum: fixture["signer_list"]["quorum"].as_u64().unwrap(),
        entries: fixture["signer_list"]["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| {
                (
                    entry["account"].as_str().unwrap().to_string(),
                    entry["weight"].as_u64().unwrap(),
                )
            })
            .collect(),
    }
}

fn private_key(fixture: &Value, name: &str) -> Vec<u8> {
    hex::decode(fixture["keys"][name]["private_key"].as_str().unwrap()).unwrap()
}

fn upper(bytes: &[u8]) -> String {
    hex::encode_upper(bytes)
}

fn unsigned() -> XrpSignatures {
    XrpSignatures::List(Vec::new())
}

/// Each signer's signing data and signature are ripple-keypairs', its
/// single-signer blob xrpl.js's, and the two combine into `multisign()`'s
/// blob and `hashSignedTx`'s hash, whichever order they are added in: for a
/// payment of XRP and of an issued currency, with and without a SendMax,
/// and for a signer list set and removed.
#[test]
fn signing_data_signatures_and_blobs_are_xrpl_jss() {
    let fixture = fixture();
    let vectors = fixture["transactions"].as_array().unwrap();
    assert_eq!(vectors.len(), 6);
    for vector in vectors {
        let name = &vector["name"];
        let transaction = transaction(&vector["tx"]);
        let mut signers = Vec::new();
        for signed in vector["signatures"].as_array().unwrap() {
            let account = account_id(signed["account"].as_str().unwrap()).unwrap();
            assert_eq!(
                upper(&transaction.multisigning_data(&account).unwrap()),
                signed["multisigning_hex"].as_str().unwrap(),
                "{name}"
            );
            let key = private_key(&fixture, signed["signer"].as_str().unwrap());
            let signer = sign(&transaction, &key).unwrap();
            assert_eq!(
                upper(&signer.signature),
                signed["txn_signature"].as_str().unwrap()
            );
            assert_eq!(
                upper(&signer.public_key),
                signed["signing_pub_key"].as_str().unwrap()
            );
            assert!(verify(&transaction, &signer));
            let alone = XrpSignatures::List(vec![signer.clone()]);
            let single = transaction.blob(&alone).unwrap();
            assert_eq!(
                upper(&single),
                signed["single_signer_blob"].as_str().unwrap(),
                "{name}"
            );
            assert_eq!(decode(&single).unwrap(), (transaction.clone(), alone));
            signers.push(signer);
        }
        let blob = transaction
            .blob(&XrpSignatures::List(signers.clone()))
            .unwrap();
        assert_eq!(
            upper(&blob),
            vector["multisigned"]["blob"].as_str().unwrap()
        );
        signers.reverse();
        assert_eq!(
            transaction.blob(&XrpSignatures::List(signers)).unwrap(),
            blob
        );
        assert_eq!(
            upper(&crate::send::xrp::transaction_hash(&blob)),
            vector["multisigned"]["hash"].as_str().unwrap()
        );
        let (decoded, read) = decode(&blob).unwrap();
        assert_eq!(decoded, transaction);
        let (addresses, weight) = signed_weight(&decoded, Some(&list(&fixture)), &read).unwrap();
        assert_eq!(weight, 2);
        assert_eq!(addresses.len(), 2);
    }
}

/// The account's own key signs what xrpl.js's `Wallet.sign` does, into the
/// same blob and hash, and counts only where the account has no list.
#[test]
fn a_master_signed_transaction_is_xrpl_jss() {
    let fixture = fixture();
    for vector in fixture["master_signed"].as_array().unwrap() {
        let transaction = transaction(&vector["tx"]);
        let own = sign_as_master(&transaction, &private_key(&fixture, "p0")).unwrap();
        assert_eq!(
            upper(&transaction.signing_data(&own.public_key).unwrap()),
            vector["signing_hex"].as_str().unwrap()
        );
        assert_eq!(
            upper(&own.signature),
            vector["txn_signature"].as_str().unwrap()
        );
        let signatures = XrpSignatures::Master(own.clone());
        let blob = transaction.blob(&signatures).unwrap();
        assert_eq!(upper(&blob), vector["blob"].as_str().unwrap());
        assert_eq!(
            upper(&crate::send::xrp::transaction_hash(&blob)),
            vector["hash"].as_str().unwrap()
        );
        assert_eq!(
            decode(&blob).unwrap(),
            (transaction.clone(), signatures.clone())
        );
        assert_eq!(
            signed_weight(&transaction, None, &signatures).unwrap(),
            (vec![vector["account"].as_str().unwrap().to_string()], 1)
        );
        let refused = signed_weight(&transaction, Some(&list(&fixture)), &signatures);
        assert!(
            refused
                .unwrap_err()
                .to_string()
                .contains("its signer list is to sign")
        );
        // Another account's key, a signature over another transaction, and a
        // list signature in the master key's place are none of the account's.
        let mut other = transaction.clone();
        other.sequence += 1;
        assert!(signed_weight(&other, None, &signatures).is_err());
        let key = private_key(&fixture, "p1");
        let foreign = sign_as_master(&transaction, &key).unwrap();
        assert!(!verify_as_master(&transaction, &foreign));
        let on_a_list = sign(&transaction, &private_key(&fixture, "p0")).unwrap();
        assert!(!verify_as_master(&transaction, &on_a_list));
        assert!(!verify(&transaction, &own));
        let listed = XrpSignatures::List(vec![foreign]);
        assert!(signed_weight(&transaction, None, &listed).is_err());
    }
    // What signing commits to is one digest, signed or not.
    let transaction = transaction(&fixture["master_signed"][0]["tx"]);
    assert_eq!(
        signed_weight(&transaction, None, &unsigned()).unwrap(),
        (Vec::new(), 0)
    );
}

/// Refused: a signer not on the list, a signature over another payment, a
/// signer twice, signers out of order, a field no review reads.
#[test]
fn foreign_signers_and_unread_blobs_are_refused() {
    let fixture = fixture();
    let payment = transaction(&fixture["transactions"][0]["tx"]);
    let signed_by = |name: &str| sign(&payment, &private_key(&fixture, name)).unwrap();
    let (p0, p1, p2) = (signed_by("p0"), signed_by("p1"), signed_by("p2"));
    let list = list(&fixture);
    let weight = |transaction: &XrpSessionTransaction, signers: Vec<XrpSigner>| {
        signed_weight(transaction, Some(&list), &XrpSignatures::List(signers))
    };
    assert!(weight(&payment, vec![p0]).is_err());
    let mut other = payment.clone();
    other.fee_drops += 1;
    assert!(weight(&other, vec![p1.clone()]).is_err());
    assert!(weight(&payment, vec![p1.clone(), p1.clone()]).is_err());
    let mut forged = p2.clone();
    forged.account = p1.account;
    assert!(weight(&payment, vec![forged]).is_err());
    // Signers out of account order are not canonical.
    let blob = payment
        .blob(&XrpSignatures::List(vec![p1.clone(), p2.clone()]))
        .unwrap();
    let unsorted = payment.fields(&[], None, &[p2, p1]).unwrap();
    assert_ne!(unsorted, blob);
    assert!(decode(&unsorted).is_err());
    let mut memo = blob.clone();
    memo.insert(memo.len() - 1, 0x00);
    assert!(decode(&memo).is_err());
    // Cut short anywhere, but where what is left is the payment unsigned.
    let unsigned = payment.blob(&XrpSignatures::List(Vec::new())).unwrap();
    for length in (0..blob.len()).filter(|length| *length != unsigned.len()) {
        assert!(decode(&blob[..length]).is_err(), "{length}");
    }
    assert_eq!(blob[..unsigned.len()], unsigned);
}

/// What ripple-binary-codec writes beyond one plain payment or one whole
/// signer list is refused from its bytes alone: a partial payment, a
/// DeliverMin, a path, one currency spent for another, too small a SendMax,
/// an amount of nothing or less, an InvoiceID, a memo, a flag, a
/// WalletLocator, and each list the ledger refuses.
#[test]
fn what_no_session_writes_is_refused() {
    let fixture = fixture();
    let unread =
        "The transaction is not an XRP Ledger payment or signer list change as Spectra writes one.";
    let no_such_list = "The ledger takes no such signer list: it names 1 to 32 other accounts once each, their weights meeting its quorum.";
    let short = "XRP: the most a payment spends must cover what it delivers";
    let malformed = fixture["malformed"].as_array().unwrap();
    assert_eq!(malformed.len(), 21);
    for vector in malformed {
        let name = vector["name"].as_str().unwrap();
        let expected = match name {
            "account_signs" => "An account cannot be a signer on its own signer list.",
            "signer_twice"
            | "zero_weight"
            | "quorum_unmet"
            | "quorum_without_signers"
            | "removal_with_signers"
            | "too_many_signers" => no_such_list,
            "token_for_xrp" | "another_currency" | "send_max_short" => short,
            _ => unread,
        };
        let blob = hex::decode(vector["blob"].as_str().unwrap()).unwrap();
        assert_eq!(
            decode(&blob).expect_err(name).to_string(),
            expected,
            "{name}"
        );
    }
}

/// An issued amount is read only in the ledger's own normal form, and a
/// currency code only where the ledger has one: the same value or code
/// spelled otherwise is refused, never read as something near it.
#[test]
fn an_issued_amount_out_of_normal_form_is_refused() {
    let fixture = fixture();
    let transaction = transaction(&fixture["transactions"][2]["tx"]);
    let blob = transaction.blob(&unsigned()).unwrap();
    assert!(decode(&blob).is_ok());
    let normal = hex::decode("D488E1BC9BF04000").unwrap();
    let at = blob.windows(8).position(|bytes| bytes == normal).unwrap();
    let bits = u64::from_be_bytes(normal.try_into().unwrap());
    let mantissa = bits & ((1 << 54) - 1);
    let spelled = |value: u64| {
        let mut other = blob.clone();
        other[at..at + 8].copy_from_slice(&value.to_be_bytes());
        decode(&other)
    };
    // A tenth of the mantissa with the exponent one higher, a mantissa past
    // sixteen digits, an exponent past the ledger's, and no value.
    let exponent = 1u64 << 54;
    assert!(spelled(bits - mantissa + mantissa / 10 + exponent).is_err());
    assert!(spelled(bits - mantissa + 10_000_000_000_000_000).is_err());
    assert!(spelled(bits | (0xff << 54)).is_err());
    assert!(spelled(1 << 63).is_err());
    for code in [
        [0; 20],
        *b"\0\0\0\0\0\0\0\0\0\0\0\0XRP\0\0\0\0\0",
        *b"\0\x01\0\0\0\0\0\0\0\0\0\0USD\0\0\0\0\0",
    ] {
        let mut other = blob.clone();
        other[at + 8..at + 28].copy_from_slice(&code);
        assert!(decode(&other).is_err(), "{code:?}");
    }
}

/// A payment of nothing or with no fee, which the ledger takes from no
/// signer list, is neither signed nor read.
#[test]
fn a_payment_without_an_amount_or_a_fee_is_refused() {
    let fixture = fixture();
    let payment = transaction(&fixture["transactions"][0]["tx"]);
    let blob = payment.blob(&unsigned()).unwrap();
    assert!(decode(&blob).is_ok());
    let mut unpaid = payment.clone();
    let XrpAction::Payment { amount, .. } = &mut unpaid.action else {
        panic!("a payment");
    };
    let PaymentAmount::Drops(drops) = std::mem::replace(amount, PaymentAmount::Drops(0)) else {
        panic!("a payment of XRP");
    };
    let free = XrpSessionTransaction {
        fee_drops: 0,
        ..payment.clone()
    };
    for (header, drops, emptied) in [(0x61, drops, unpaid), (0x68, payment.fee_drops, free)] {
        assert!(emptied.multisigning_data(&payment.account).is_err());
        assert!(emptied.blob(&unsigned()).is_err());
        let mut field = vec![header];
        field.extend((0x4000_0000_0000_0000 | drops).to_be_bytes());
        let at = blob.windows(9).position(|bytes| bytes == field).unwrap();
        let mut zero = blob.clone();
        zero[at + 2..at + 9].fill(0);
        assert!(decode(&zero).is_err());
    }
}
