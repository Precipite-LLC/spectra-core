//! Multisig Stellar payments and changes of signers against stellar-base's
//! (`stellar-multisig.json`, from tests/vectors/generate-stellar-multisig-vectors.cjs).

use super::*;
use base64::Engine;

fn fixture() -> serde_json::Value {
    serde_json::from_str(include_str!(
        "../../../tests/fixtures/stellar-multisig.json"
    ))
    .unwrap()
}

fn b64(text: &str) -> Vec<u8> {
    base64::engine::general_purpose::STANDARD
        .decode(text)
        .unwrap()
}

/// `vector`'s transaction, its action aside.
fn proposal(
    fixture: &serde_json::Value,
    vector: &serde_json::Value,
    action: StellarAction,
) -> StellarProposal {
    StellarProposal {
        source: decode_stellar_address(fixture["keys"]["p0"]["address"].as_str().unwrap()).unwrap(),
        fee: vector["xdr_fee"].as_u64().unwrap() as u32,
        sequence: vector["seq_num"].as_str().unwrap().parse().unwrap(),
        max_time: vector["time_bounds"]["maxTime"].as_u64().unwrap(),
        memo: match vector["memo"]["type"].as_str() {
            None | Some("none") => None,
            Some("text") => Some(OwnedMemo::Text(
                vector["memo"]["value"].as_str().unwrap().into(),
            )),
            Some(other) => panic!("{other}"),
        },
        action,
    }
}

/// The payment `vector` describes, of lumens unless it names an asset.
fn paid(vector: &serde_json::Value) -> StellarPayment {
    StellarPayment {
        destination: decode_stellar_address(vector["destination"].as_str().unwrap()).unwrap(),
        asset: vector["asset"]
            .as_str()
            .filter(|asset| *asset != "native")
            .map(|asset| StellarAsset::parse(asset).unwrap()),
        stroops: vector["amount_stroops"].as_str().unwrap().parse().unwrap(),
    }
}

fn payment(fixture: &serde_json::Value, vector: &serde_json::Value) -> StellarProposal {
    let payment = paid(&vector["payment"]);
    proposal(fixture, vector, StellarAction::Payment(payment))
}

/// The signers a change's vector has before or after it.
fn signer_set(set: &serde_json::Value) -> StellarSigners {
    let threshold = |name: &str| set[name].as_u64().unwrap();
    StellarSigners {
        keys: set["keys"]
            .as_array()
            .unwrap()
            .iter()
            .map(|signer| {
                (
                    signer["key"].as_str().unwrap().to_string(),
                    signer["weight"].as_u64().unwrap(),
                )
            })
            .collect(),
        other: Vec::new(),
        low: threshold("low"),
        medium: threshold("medium"),
        high: threshold("high"),
    }
}

/// `proposal` is `vector`'s: its unsigned envelope, its hash, and the
/// envelope its signers sign, which decodes back to it.
fn is_stellar_bases(
    fixture: &serde_json::Value,
    vector: &serde_json::Value,
    proposal: &StellarProposal,
) {
    let passphrase = fixture["network_passphrase"].as_str().unwrap();
    assert_eq!(
        proposal.envelope(&[]).unwrap(),
        b64(vector["unsigned_envelope_xdr"].as_str().unwrap()),
        "{vector}"
    );
    assert_eq!(
        hex::encode(proposal.hash(passphrase).unwrap()),
        vector["hash"].as_str().unwrap()
    );
    let signed: Vec<StellarSignature> = vector["signers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|signer| {
            let seed = seed(fixture, signer.as_str().unwrap());
            sign(proposal, passphrase, &seed).unwrap()
        })
        .collect();
    let envelope = b64(vector["envelope_xdr"].as_str().unwrap());
    assert_eq!(proposal.envelope(&signed).unwrap(), envelope);
    assert_eq!(decode(&envelope).unwrap(), (proposal.clone(), signed));
}

fn signers(fixture: &serde_json::Value) -> StellarSigners {
    let policy = &fixture["policy"];
    StellarSigners {
        keys: policy["signers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|signer| {
                (
                    signer["key"].as_str().unwrap().to_string(),
                    signer["weight"].as_u64().unwrap(),
                )
            })
            .collect(),
        other: Vec::new(),
        low: policy["thresholds"]["low"].as_u64().unwrap(),
        medium: policy["thresholds"]["medium"].as_u64().unwrap(),
        high: policy["thresholds"]["high"].as_u64().unwrap(),
    }
}

fn seed(fixture: &serde_json::Value, key: &str) -> [u8; 32] {
    hex::decode(fixture["keys"][key]["secret_seed"].as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap()
}

/// Each payment encodes as stellar-base's unsigned envelope and hashes to
/// its hash; P0's and P1's signatures are stellar-base's, and the
/// envelopes with them are its envelopes, which decode back.
#[test]
fn envelopes_hashes_and_signatures_are_stellar_bases() {
    let fixture = fixture();
    let passphrase = fixture["network_passphrase"].as_str().unwrap();
    for vector in fixture["transactions"].as_array().unwrap() {
        let payment = payment(&fixture, vector);
        assert_eq!(
            payment.envelope(&[]).unwrap(),
            b64(vector["unsigned_envelope_xdr"].as_str().unwrap()),
            "{}",
            vector["name"]
        );
        assert_eq!(
            hex::encode(payment.hash(passphrase).unwrap()),
            vector["hash"].as_str().unwrap()
        );
        let signed: Vec<StellarSignature> = vector["signatures"]
            .as_array()
            .unwrap()
            .iter()
            .map(|signature| {
                let ours = sign(
                    &payment,
                    passphrase,
                    &seed(&fixture, signature["signer"].as_str().unwrap()),
                )
                .unwrap();
                assert_eq!(hex::encode(ours.hint), signature["hint"].as_str().unwrap());
                assert_eq!(
                    hex::encode(&ours.signature),
                    signature["signature"].as_str().unwrap()
                );
                ours
            })
            .collect();
        let both = b64(vector["envelope_p0_p1_xdr"].as_str().unwrap());
        assert_eq!(payment.envelope(&signed).unwrap(), both);
        assert_eq!(
            payment.envelope(&signed[1..]).unwrap(),
            b64(vector["envelope_p1_only_xdr"].as_str().unwrap())
        );
        let (read, signatures) = decode(&both).unwrap();
        assert_eq!(read, payment);
        let (addresses, weight) =
            signed_weight(&read, passphrase, &signers(&fixture), &signatures).unwrap();
        assert_eq!(weight, 2);
        assert_eq!(addresses.len(), 2);
    }
}

/// Refused: a signature on another network, a signer twice, a key that is
/// no signer, an envelope with anything no review reads.
#[test]
fn foreign_signatures_and_unread_envelopes_are_refused() {
    let fixture = fixture();
    let passphrase = fixture["network_passphrase"].as_str().unwrap();
    let vector = &fixture["transactions"][0];
    let payment = payment(&fixture, vector);
    let signers = signers(&fixture);
    let p1 = sign(&payment, passphrase, &seed(&fixture, "p1")).unwrap();
    let mainnet = sign(
        &payment,
        "Public Global Stellar Network ; September 2015",
        &seed(&fixture, "p1"),
    )
    .unwrap();
    assert!(signed_weight(&payment, passphrase, &signers, &[mainnet]).is_err());
    assert!(signed_weight(&payment, passphrase, &signers, &[p1.clone(), p1.clone()]).is_err());
    let stranger = sign(&payment, passphrase, &[7; 32]).unwrap();
    assert!(signed_weight(&payment, passphrase, &signers, &[stranger]).is_err());
    let envelope = payment.envelope(&[p1]).unwrap();
    assert!(decode(&envelope[..envelope.len() - 4]).is_err());
    let mut extra = envelope.clone();
    extra.extend([0, 0, 0, 0]);
    assert!(decode(&extra).is_err());
    // An operation source, a field no review reads.
    let tx = payment.tx().unwrap();
    let mut sourced = 2u32.to_be_bytes().to_vec();
    let at = tx.len() - 4 - 8 - 4 - 32 - 4 - 4 - 4;
    sourced.extend(&tx[..at]);
    sourced.extend(1u32.to_be_bytes());
    assert!(decode(&sourced).is_err());
}

/// Refused, written or read: a payment that never expires or moves nothing.
/// Refused when read: one with an earliest time, which no review shows.
#[test]
fn envelopes_without_an_expiry_or_an_amount_are_refused() {
    let fixture = fixture();
    let payment = payment(&fixture, &fixture["transactions"][0]);
    let endless = StellarProposal {
        max_time: 0,
        ..payment.clone()
    };
    let empty = StellarProposal {
        action: StellarAction::Payment(StellarPayment {
            stroops: 0,
            ..paid(&fixture["transactions"][0]["payment"])
        }),
        ..payment.clone()
    };
    for refused in [endless, empty] {
        assert!(refused.tx().is_err(), "{refused:?}");
        assert!(refused.envelope(&[]).is_err(), "{refused:?}");
    }
    // The time bounds follow the envelope type, source, fee, sequence and
    // their own kind.
    let envelope = payment.envelope(&[]).unwrap();
    assert!(decode(&envelope).is_ok());
    let mut early = envelope.clone();
    early[63] = 1;
    assert!(decode(&early).is_err());
    let mut endless = envelope;
    endless[64..72].fill(0);
    assert!(decode(&endless).is_err());
}

/// A payment of an issued asset, its code of up to four characters or of up
/// to twelve, is stellar-base's.
#[test]
fn issued_payments_are_stellar_bases() {
    let fixture = fixture();
    let vectors = fixture["issued_payments"].as_array().unwrap();
    assert_eq!(vectors.len(), 2);
    for vector in vectors {
        let payment = StellarAction::Payment(paid(vector));
        is_stellar_bases(&fixture, vector, &proposal(&fixture, vector, payment));
    }
}

/// Each change of signers takes the operations stellar-base is given for
/// it, no more than one for each signer written, and what they leave of the
/// signers before is the signers after.
#[test]
fn changes_of_signers_are_stellar_bases() {
    let fixture = fixture();
    let account = fixture["keys"]["p0"]["address"].as_str().unwrap();
    let vectors = fixture["signer_changes"].as_array().unwrap();
    assert_eq!(vectors.len(), 4);
    for vector in vectors {
        let (before, after) = (signer_set(&vector["before"]), signer_set(&vector["after"]));
        let operations = signer_operations(account, &before, &after).unwrap();
        assert_eq!(
            operations.len(),
            vector["operations"].as_array().unwrap().len(),
            "{}",
            vector["name"]
        );
        assert_eq!(signers_after(account, &before, &operations), after);
        assert!(
            signer_operations(account, &after, &after)
                .unwrap()
                .is_empty()
        );
        let change = proposal(&fixture, vector, StellarAction::SignerChange(operations));
        is_stellar_bases(&fixture, vector, &change);
    }
}

/// An account with no room for another signer: the ones that go, go first.
#[test]
fn signers_are_removed_before_any_is_added() {
    let account = address_of(&[1; 32]);
    let set = |seeds: std::ops::Range<u8>| StellarSigners {
        keys: seeds.map(|seed| (address_of(&[seed; 32]), 1)).collect(),
        other: Vec::new(),
        low: 1,
        medium: 2,
        high: 2,
    };
    let operations = signer_operations(&account, &set(2..22), &set(12..32)).unwrap();
    let weights: Vec<u8> = operations
        .iter()
        .map(|operation| operation.signer.unwrap().1)
        .collect();
    assert_eq!(weights, [[0; 10], [1; 10]].concat());
    // A weight the network has no byte for is not cut to one.
    let mut heavy = set(2..3);
    heavy.keys[0].1 = 256;
    let refusal = signer_operations(&account, &set(2..3), &heavy).unwrap_err();
    assert!(refusal.to_string().contains("from 1 to 255"), "{refusal}");
}

/// Refused when read: a change of signers that carries anything a review of
/// one does not show.
#[test]
fn changes_of_signers_with_anything_more_are_refused() {
    let fixture = fixture();
    let vector = &fixture["signer_changes"][2];
    let account = fixture["keys"]["p0"]["address"].as_str().unwrap();
    let operations = signer_operations(
        account,
        &signer_set(&vector["before"]),
        &signer_set(&vector["after"]),
    )
    .unwrap();
    let change = proposal(
        &fixture,
        vector,
        StellarAction::SignerChange(operations.clone()),
    );
    let envelope = change.envelope(&[]).unwrap();
    assert!(decode(&envelope).is_ok());
    // One operation: its source, its type, then SetOptionsOp's inflation
    // destination, two flags, four weights (two written), home domain and
    // signer; the transaction's extension and the signatures' count follow.
    let operation = envelope.len() - 8 - (4 + 4 + 3 * 4 + (4 + 4 + 8 + 8) + 4 + 4);
    let [source, kind] = [operation, operation + 4];
    let (inflation, clear, set) = (kind + 4, kind + 8, kind + 12);
    let (low, domain) = (kind + 20, envelope.len() - 16);
    assert_eq!(envelope[kind..kind + 4], 5u32.to_be_bytes());
    for (at, inserted) in [
        (source, vec![0; 36]),
        (inflation, vec![0; 36]),
        (clear, vec![0, 0, 0, 1]),
        (set, vec![0, 0, 0, 1]),
        (domain, vec![0; 4]),
    ] {
        let mut more = envelope.clone();
        more[at + 3] = 1;
        more.splice(at + 4..at + 4, inserted);
        assert!(decode(&more).is_err(), "{at}");
    }
    // A threshold above the byte the network holds it to.
    let mut wide = envelope.clone();
    assert_eq!(wide[low..low + 8], [0, 0, 0, 1, 0, 0, 0, 2]);
    wide[low + 6] = 1;
    assert!(decode(&wide).is_err());

    // No operation, a payment beside a change, and more than replacing every
    // signer takes.
    let count = operation - 4;
    let mut none = envelope[..count].to_vec();
    none.extend([0; 12]);
    assert!(decode(&none).is_err());
    let paid = payment(&fixture, &fixture["transactions"][0]);
    let paid = paid.envelope(&[]).unwrap();
    let mut both = envelope[..envelope.len() - 8].to_vec();
    both[count + 3] = 2;
    both.extend(&paid[paid.len() - 8 - 56..]);
    assert!(decode(&both).is_err());
    let many = StellarProposal {
        action: StellarAction::SignerChange(vec![operations[0]; 41]),
        ..change.clone()
    };
    assert!(decode(&many.envelope(&[]).unwrap()).is_err());
    // A memo, which a change has no one to give to.
    let noted = StellarProposal {
        memo: Some(OwnedMemo::Id(7)),
        ..change
    };
    assert!(decode(&noted.envelope(&[]).unwrap()).is_err());
}

/// What is submitted carries no signature past the one that meets the
/// threshold: the network refuses a transaction with one it did not need.
#[test]
fn signatures_past_the_threshold_are_left_out() {
    let fixture = fixture();
    let passphrase = fixture["network_passphrase"].as_str().unwrap();
    let payment = payment(&fixture, &fixture["transactions"][0]);
    let signers = signers(&fixture);
    let signatures: Vec<StellarSignature> = ["p0", "p1", "p2"]
        .iter()
        .map(|key| sign(&payment, passphrase, &seed(&fixture, key)).unwrap())
        .collect();
    let (addresses, _) = signed_weight(&payment, passphrase, &signers, &signatures).unwrap();
    for (threshold, needed) in [(1, 1), (2, 2), (3, 3), (4, 3)] {
        assert_eq!(
            needed_signatures(&addresses, &signers, &signatures, threshold),
            &signatures[..needed]
        );
    }
}
