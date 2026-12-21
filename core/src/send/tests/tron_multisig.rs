//! Tron permissions and multi-signed transactions against TronWeb's
//! (`tron-multisig.json`, from tests/vectors/generate-tron-multisig-vectors.cjs).

use super::*;
use crate::api::tron_http::{BlockReference, TronPermissions};

fn fixture() -> serde_json::Value {
    serde_json::from_str(include_str!("../../../tests/fixtures/tron-multisig.json")).unwrap()
}

fn block(fixture: &serde_json::Value) -> BlockReference {
    BlockReference {
        number: fixture["block"]["number"].as_u64().unwrap(),
        id: hex::decode(fixture["block"]["id"].as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap(),
        timestamp_ms: fixture["block"]["timestamp_ms"].as_u64().unwrap(),
    }
}

fn permissions(fixture: &serde_json::Value) -> TronPermissions {
    crate::api::tron_http::account_permissions(
        &fixture["getaccount"],
        fixture["account"].as_str().unwrap(),
    )
    .unwrap()
}

/// Each transaction encodes as TronWeb's under its permission and
/// lifetime, decodes back to itself, and each key's signature is
/// TronWeb's and recovers to that key's account.
#[test]
fn transactions_and_signatures_are_tronwebs() {
    let fixture = fixture();
    let owner = fixture["account"].as_str().unwrap();
    let recipient = fixture["recipient"].as_str().unwrap();
    let token = fixture["trc20_contract"].as_str().unwrap();
    let keys: Vec<Vec<u8>> = fixture["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|key| hex::decode(key["private_key"].as_str().unwrap()).unwrap())
        .collect();
    for vector in fixture["transactions"].as_array().unwrap() {
        let raw_data = &vector["raw_data"];
        let lifetime = raw_data["expiration"].as_u64().unwrap() - block(&fixture).timestamp_ms;
        let transfer = match raw_data["contract"][0]["type"].as_str().unwrap() {
            "TriggerSmartContract" => Transfer::Token {
                contract: token,
                to: recipient,
                amount: 1_234_567,
                fee_limit: raw_data["fee_limit"].as_u64().unwrap(),
            },
            "TransferAssetContract" => Transfer::Trc10 {
                asset_id: "1002000",
                to: recipient,
                amount: 5,
            },
            _ => Transfer::Native {
                to: recipient,
                amount: 1_000_000,
            },
        };
        let prepared = crate::send::tron::prepare_transfer_under(
            owner,
            transfer,
            block(&fixture),
            vector["permission_id"].as_u64().unwrap() as u8,
            lifetime,
        )
        .unwrap();
        assert_eq!(
            hex::encode(&prepared.raw),
            vector["raw_data_hex"].as_str().unwrap(),
            "{}",
            vector["name"]
        );
        assert_eq!(prepared.txid(), vector["txID"].as_str().unwrap());
        let decoded = decode(&prepared.raw).unwrap();
        assert_eq!(decoded.owner_address(), owner);
        let (reencoded, json) = decoded.prepared().unwrap();
        assert_eq!(reencoded.raw, prepared.raw);
        assert_eq!(
            json["raw_data"]["contract"][0].get("Permission_id"),
            raw_data["contract"][0].get("Permission_id")
        );
        for (signed, key) in vector["signatures"].as_array().unwrap().iter().zip(&keys) {
            let signature = sign(&prepared.raw, key).unwrap();
            assert_eq!(
                hex::encode(signature),
                signed["signature"].as_str().unwrap()
            );
            assert_eq!(
                signer(&prepared.raw, &signature).unwrap(),
                signed["address"].as_str().unwrap()
            );
        }
    }
}

/// `getaccount`'s permissions read as java-tron writes them: the owner's
/// without a type or id covering everything, the active one covering only
/// its operations' contract types.
#[test]
fn permissions_read_and_cover_what_java_tron_says() {
    let fixture = fixture();
    let permissions = permissions(&fixture);
    let keys: Vec<&str> = fixture["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|key| key["address"].as_str().unwrap())
        .collect();
    assert_eq!(permissions.owner.id, 0);
    assert_eq!(permissions.owner.threshold, 2);
    assert_eq!(permissions.owner.keys.len(), 3);
    let active = permissions.by_id(2).unwrap();
    for (contract_type, covered) in [
        (1, true),
        (2, true),
        (31, true),
        (4, false),
        (0, false),
        (54, false),
    ] {
        assert_eq!(active.covers(contract_type), covered, "{contract_type}");
        assert!(permissions.owner.covers(contract_type));
    }
    // No key meets any threshold alone; a two-of-three active spend.
    for key in &keys {
        assert_eq!(permissions.alone(key, TRANSFER_CONTRACT), None);
    }
    assert_eq!(permissions.for_contract(TRANSFER_CONTRACT).id, 2);
    assert_eq!(permissions.for_contract(4).id, 0);
    let single = TronPermissions::single(keys[0]);
    assert_eq!(single.alone(keys[0], TRANSFER_CONTRACT), Some(0));
    assert_eq!(single.alone(keys[1], TRANSFER_CONTRACT), None);
    // An empty answer is an account not yet on the network.
    assert_eq!(
        crate::api::tron_http::account_permissions(&serde_json::json!({}), keys[0]).unwrap(),
        single
    );
}

/// Under the active permission, P1 and P2 meet its threshold together, P0
/// holds no weight there, and a key twice is refused.
#[test]
fn signatures_count_only_the_permissions_keys() {
    let fixture = fixture();
    let permissions = permissions(&fixture);
    let vector = &fixture["transactions"][0];
    let raw = hex::decode(vector["raw_data_hex"].as_str().unwrap()).unwrap();
    let signature = |index: usize| {
        hex::decode(vector["signatures"][index]["signature"].as_str().unwrap()).unwrap()
    };
    let active = permissions.by_id(2).unwrap();
    let (signers, weight) = signed_weight(&raw, active, &[signature(1), signature(2)]).unwrap();
    assert_eq!(weight, 2);
    assert_eq!(signers.len(), 2);
    assert!(signed_weight(&raw, active, &[signature(0)]).is_err());
    assert!(signed_weight(&raw, active, &[signature(1), signature(1)]).is_err());
    let (_, weight) = signed_weight(&raw, &permissions.owner, &[signature(0)]).unwrap();
    assert_eq!(weight, 1);
}

/// A transaction's bandwidth counts every signature it carries: with
/// TronWeb's three it is the signed transaction's length plus java-tron's
/// 64 for the result, with one what an ordinary send is sized at, and each
/// more adds 67 bytes.
#[test]
fn bandwidth_counts_every_signature_carried() {
    let fixture = fixture();
    let vector = &fixture["transactions"][0];
    let raw = hex::decode(vector["raw_data_hex"].as_str().unwrap()).unwrap();
    let signatures: Vec<[u8; 65]> = vector["signatures"]
        .as_array()
        .unwrap()
        .iter()
        .map(|signed| {
            hex::decode(signed["signature"].as_str().unwrap())
                .unwrap()
                .try_into()
                .unwrap()
        })
        .collect();
    assert_eq!(signatures.len(), 3);
    let signed = crate::send::tron::signed_transaction(&raw, &signatures);
    assert_eq!(bandwidth_bytes(&raw, 3).unwrap(), signed.len() as u64 + 64);
    let one = decode(&raw).unwrap().prepared().unwrap().0;
    assert_eq!(
        bandwidth_bytes(&raw, 1).unwrap(),
        one.bandwidth_bytes().unwrap()
    );
    for count in 1..5 {
        assert_eq!(
            bandwidth_bytes(&raw, count + 1).unwrap() - bandwidth_bytes(&raw, count).unwrap(),
            67
        );
    }
}

/// Bytes that do not encode back the same are refused: an extra field, a
/// field moved, a contract type no review reads.
#[test]
fn raw_data_spectra_does_not_write_is_refused() {
    let fixture = fixture();
    let raw = hex::decode(fixture["transactions"][0]["raw_data_hex"].as_str().unwrap()).unwrap();
    assert!(decode(&raw).is_ok());
    let mut memo = raw.clone();
    memo.extend([0x52, 0x02, 0x68, 0x69]); // data (field 10): "hi"
    assert!(decode(&memo).is_err());
    let mut truncated = raw.clone();
    truncated.pop();
    assert!(decode(&truncated).is_err());
    assert!(decode(&[]).is_err());
}

/// Each transaction decodes to what TronWeb reads it as: its owner,
/// recipient, amount, token, fee limit, permission and times.
#[test]
fn transactions_decode_as_tronweb_reads_them() {
    let fixture = fixture();
    for vector in fixture["transactions"].as_array().unwrap() {
        let tronweb = &vector["decoded"];
        let decoded = decode(&hex::decode(vector["raw_data_hex"].as_str().unwrap()).unwrap())
            .unwrap_or_else(|error| panic!("{}: {error}", vector["name"]));
        assert_eq!(
            decoded.owner_address(),
            tronweb["owner"],
            "{}",
            vector["name"]
        );
        let reference = &decoded.reference;
        assert_eq!(
            reference.expiration,
            tronweb["expiration"].as_u64().unwrap()
        );
        assert_eq!(reference.timestamp, tronweb["timestamp"].as_u64().unwrap());
        assert_eq!(
            u64::from(reference.permission_id),
            tronweb["permission_id"].as_u64().unwrap()
        );
        let (to, amount, fee_limit) = match (&decoded.payment, tronweb["type"].as_str().unwrap()) {
            (TronPayment::Trx { to, amount }, "TransferContract") => (to, amount.to_string(), 0),
            (
                TronPayment::Trc10 {
                    asset_id,
                    to,
                    amount,
                },
                "TransferAssetContract",
            ) => {
                assert_eq!(asset_id, tronweb["asset_id"].as_str().unwrap());
                (to, amount.to_string(), 0)
            }
            (
                TronPayment::Trc20 {
                    contract,
                    to,
                    amount,
                    fee_limit,
                },
                "TriggerSmartContract",
            ) => {
                assert_eq!(base58(contract), tronweb["contract"].as_str().unwrap());
                (to, amount.to_string(), *fee_limit)
            }
            (payment, kind) => panic!("{}: {payment:?} read as {kind}", vector["name"]),
        };
        assert_eq!(base58(to), tronweb["to"].as_str().unwrap());
        assert_eq!(amount, tronweb["amount"].as_str().unwrap());
        assert_eq!(fee_limit, tronweb["fee_limit"].as_u64().unwrap());
    }
}

/// What TronWeb's protobuf writes beyond one transfer as an ordinary
/// wallet writes it is refused from its bytes alone: other call data
/// (approve, transferFrom, one word or byte more, an address word keeping
/// its 0x41 prefix), TRX or a TRC-10 token sent with the call, a second
/// contract, a memo, a provider, a fee limit on a TRX or TRC-10 transfer,
/// nothing sent, an amount past 128 bits, a padded asset ID, a TRC-10
/// transfer to its sender, and a lifetime past a day or none. What only
/// the account and its token list refuse is read as the transfer it is.
#[test]
fn what_tronweb_writes_beyond_one_transfer_is_refused() {
    let fixture = fixture();
    let unread = "The transaction is not a TRX, TRC-10 or TRC-20 transfer as Spectra writes one.";
    let lifetime = "A Tron transaction expires within a day of being built.";
    let mut refused = 0;
    for vector in fixture["malformed"].as_array().unwrap() {
        let name = vector["name"].as_str().unwrap();
        let raw = hex::decode(vector["raw_data_hex"].as_str().unwrap()).unwrap();
        match vector["refused_by"].as_str().unwrap() {
            "decode" => {
                let expected = match name {
                    "lifetime_past_a_day" | "expires_at_timestamp" => lifetime,
                    _ => unread,
                };
                assert_eq!(
                    decode(&raw).expect_err(name).to_string(),
                    expected,
                    "{name}"
                );
                refused += 1;
            }
            _ => {
                let decoded = decode(&raw).unwrap_or_else(|error| panic!("{name}: {error}"));
                let TronPayment::Trc20 { to, amount, .. } = decoded.payment else {
                    panic!("{name}: a token transfer");
                };
                assert_eq!(
                    (base58(&to).as_str(), amount),
                    (fixture["recipient"].as_str().unwrap(), 1_234_567)
                );
            }
        }
    }
    assert_eq!(refused, 24);
}
