//! The dashboard's Babylon Genesis transactions, as babylon-proto-ts writes
//! them and CosmJS signs them
//! (`tests/vectors/generate-babylon-staking-vectors.cjs`).

use super::*;
use prost::Message as _;
use serde_json::Value;

const PHRASE: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

fn fixture() -> Value {
    serde_json::from_str(include_str!("../../../tests/fixtures/babylon-staking.json")).unwrap()
}

fn bytes(value: &Value) -> Vec<u8> {
    hex::decode(value.as_str().unwrap()).unwrap()
}

fn document(held: &Value) -> proto::SignDoc {
    proto::SignDoc {
        body_bytes: bytes(&held["body_bytes"]),
        auth_info_bytes: bytes(&held["auth_info_bytes"]),
        chain_id: "bbn-1".into(),
        account_number: held["account_number"].as_u64().unwrap(),
    }
}

/// The key the documents are signed with.
fn key() -> SecretKey {
    crate::derivation::bip32::phrase_key(PHRASE, None, "m/44'/118'/0'/0/0").unwrap()
}

#[test]
fn a_document_of_the_dapps_reads_and_signs_as_cosmjs_signs_it() {
    let vectors = &fixture()["dapp"];
    let address = vectors["address"].as_str().unwrap();
    let validator = vectors["validator"].as_str().unwrap().to_string();
    let amount: u128 = vectors["amount"].as_str().unwrap().parse().unwrap();
    let claims = GenesisMessage::ClaimDelegationRewards {
        validator: validator.clone(),
    };
    let expected = [
        vec![GenesisMessage::ClaimStakeRewards],
        vec![GenesisMessage::Delegate {
            validator: validator.clone(),
            amount,
        }],
        vec![GenesisMessage::Undelegate { validator, amount }],
        vec![claims.clone(), claims],
    ];
    let documents = vectors["documents"].as_array().unwrap();
    for (held, expected) in documents.iter().zip(expected) {
        let read = DappDocument::read(document(held), address).unwrap();
        assert_eq!(read.messages, expected, "{}", held["name"]);
        assert_eq!(read.fee.to_string(), vectors["fee"].as_str().unwrap());
        assert_eq!(read.memo, "");
        assert_eq!(hex::encode(read.sign(&key()).unwrap()), held["signature"]);
    }
    let other = SecretKey::from_slice(&[7; 32]).unwrap();
    let read = DappDocument::read(document(&documents[0]), address).unwrap();
    assert!(read.sign(&other).is_err());
}

#[test]
fn a_document_that_says_anything_else_is_refused() {
    let vectors = &fixture()["dapp"];
    let address = vectors["address"].as_str().unwrap();
    let documents = vectors["documents"].as_array().unwrap();
    let refused = |document: proto::SignDoc| {
        DappDocument::read(document, address)
            .unwrap_err()
            .to_string()
    };
    // Any other message, by its type.
    let why = refused(document(&documents[4]));
    assert!(why.contains("/cosmos.bank.v1beta1.MsgSend"), "{why}");

    let claim = || document(&documents[0]);
    let mut other = claim();
    other.chain_id = "bbn-test-6".into();
    assert!(refused(other).contains("another network"));
    // A field this reads nothing of: `TxBody`'s extension options.
    let mut unread = claim();
    unread.body_bytes.extend([0xfa, 0x7f, 0x00]);
    assert!(refused(unread).contains("does not read"));

    let rewritten = |change: fn(&mut proto::TxBody)| {
        let mut held = claim();
        let mut body = proto::TxBody::decode(held.body_bytes.as_slice()).unwrap();
        change(&mut body);
        held.body_bytes = body.encode_to_vec();
        refused(held)
    };
    assert!(rewritten(|body| body.messages.clear()).contains("does not read"));
    // The same claim of another account.
    let why = rewritten(|body| {
        body.messages[0].value = proto::MsgWithdrawReward {
            r#type: BTC_STAKER.into(),
            address: "bbn1tehv5km5e9y706rc2gzk9yyun9dljjjnm66qrk".into(),
        }
        .encode_to_vec();
    });
    assert!(why.contains("another address"), "{why}");

    let info = |change: fn(&mut proto::AuthInfo)| {
        let mut held = claim();
        let mut info = proto::AuthInfo::decode(held.auth_info_bytes.as_slice()).unwrap();
        change(&mut info);
        held.auth_info_bytes = info.encode_to_vec();
        refused(held)
    };
    for change in [
        (|info: &mut proto::AuthInfo| {
            let second = info.signer_infos[0].clone();
            info.signer_infos.push(second);
        }) as fn(&mut proto::AuthInfo),
        |info: &mut proto::AuthInfo| info.fee = None,
    ] {
        assert!(info(change).contains("does not read"));
    }
    let why = info(|info| {
        info.fee.as_mut().unwrap().amount[0].denom = "ibc/00".into();
    });
    assert!(why.contains("BABY"), "{why}");
    // Another key's document.
    let elsewhere = "bbn1tehv5km5e9y706rc2gzk9yyun9dljjjnm66qrk";
    let why = DappDocument::read(claim(), elsewhere)
        .unwrap_err()
        .to_string();
    assert!(why.contains("not signed by"), "{why}");
}
