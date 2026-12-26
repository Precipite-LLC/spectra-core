//! Cardano native-script spends against the Cardano Serialization
//! Library's (`cardano-multisig.json`, from
//! tests/vectors/generate-cardano-multisig-vectors.cjs): scripts, spends,
//! every address type an output may name, and a spend returning native
//! assets in change.

use super::*;
use crate::registry::Chain;

fn fixture() -> serde_json::Value {
    serde_json::from_str(include_str!(
        "../../../tests/fixtures/cardano-multisig.json"
    ))
    .unwrap()
}

fn script(fixture: &serde_json::Value, name: &str) -> NativeScript {
    NativeScript::parse(&fixture["scripts"][name]["json"].to_string()).unwrap()
}

fn number(value: &serde_json::Value) -> u64 {
    value
        .as_u64()
        .unwrap_or_else(|| value.as_str().unwrap().parse().unwrap())
}

/// Every script's CBOR, hash and addresses are CSL's; each phrase's
/// CIP-1854 key is its cosigner's.
#[test]
fn scripts_and_cosigner_keys_are_csls() {
    let fixture = fixture();
    for name in ["s1", "s2", "s3"] {
        let script = script(&fixture, name);
        let vector = &fixture["scripts"][name];
        assert_eq!(
            hex::encode(script.cbor()),
            vector["cbor"].as_str().unwrap(),
            "{name}"
        );
        assert_eq!(hex::encode(script.hash()), vector["hash"].as_str().unwrap());
        for (chain, id) in [
            (Chain::Cardano, "cardano"),
            (Chain::CardanoPreprod, "cardano-preprod"),
        ] {
            assert_eq!(
                script.address(chain).unwrap(),
                vector["addresses"][id]["address"].as_str().unwrap()
            );
        }
        assert_eq!(NativeScript::parse(&script.canonical()).unwrap(), script);
    }
    for cosigner in fixture["cosigners"].as_array().unwrap() {
        let keys =
            crate::derivation::cardano::cosigner_keys(cosigner["phrase"].as_str().unwrap(), "", 1)
                .unwrap();
        assert_eq!(
            hex::encode(*keys[0].0),
            cosigner["private_key"].as_str().unwrap()
        );
        assert_eq!(
            hex::encode(keys[0].1),
            cosigner["public_key"].as_str().unwrap()
        );
        assert_eq!(
            hex::encode(keys[0].2),
            cosigner["key_hash"].as_str().unwrap()
        );
    }
    let s2 = script(&fixture, "s2");
    assert_eq!(s2.validity(), (None, Some(90_000_000)));
    for text in [
        r#"{"type": "sig", "keyHash": "00"}"#,
        r#"{"type": "atLeast", "required": 3, "scripts": [{"type": "sig", "keyHash": "32000809732f4d5b9a53e2eec996e7c79a24963068ffbf3565318e9a"}]}"#,
        r#"{"type": "after", "slot": 5}"#,
        r#"{"type": "mofn"}"#,
    ] {
        assert!(NativeScript::parse(text).is_err(), "{text}");
    }
}

/// Each spend's body, hash, witnesses and signed transactions are CSL's,
/// built and signed here; the transactions decode back, and the script is
/// satisfied by its signers and only then.
#[test]
fn spends_sign_and_assemble_as_csl_does() {
    let fixture = fixture();
    let keys: Vec<_> = fixture["cosigners"]
        .as_array()
        .unwrap()
        .iter()
        .map(|cosigner| {
            crate::derivation::cardano::cosigner_keys(cosigner["phrase"].as_str().unwrap(), "", 1)
                .unwrap()
                .remove(0)
        })
        .collect();
    for vector in fixture["transactions"].as_array().unwrap() {
        let script = script(&fixture, vector["script"].as_str().unwrap());
        let prepared = PreparedCardanoTransaction {
            inputs: vector["inputs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|input| CardanoInput {
                    address: script.address(Chain::CardanoPreprod).unwrap(),
                    path: None,
                    tx_hash: input["tx_hash"].as_str().unwrap().into(),
                    tx_index: input["tx_index"].as_u64().unwrap() as u32,
                    lovelace: number(&input["lovelace"]),
                    assets: Vec::new(),
                    script_size: 0,
                })
                .collect(),
            outputs: vector["outputs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|output| CardanoOutput {
                    address: output["address"].as_str().unwrap().into(),
                    lovelace: number(&output["lovelace"]),
                    assets: Vec::new(),
                })
                .collect(),
            fee: number(&vector["fee"]),
            ttl: number(&vector["ttl"]),
            script: Some(spend(&script, None)),
            message: Vec::new(),
            staking: None,
        };
        assert_eq!(
            hex::encode(prepared.body().unwrap()),
            vector["body"].as_str().unwrap()
        );
        assert_eq!(
            hex::encode(prepared.transaction_hash().unwrap()),
            vector["hash"].as_str().unwrap()
        );
        let hash = prepared.transaction_hash().unwrap();
        for signed in vector["signed"].as_array().unwrap() {
            let witnesses: Vec<Witness> = signed["signers"]
                .as_array()
                .unwrap()
                .iter()
                .map(|name| {
                    let index = name.as_str().unwrap()[1..].parse::<usize>().unwrap();
                    let (private, public, _) = &keys[index];
                    let signature =
                        crate::derivation::ed25519_extended::sign(private, public, &hash).unwrap();
                    assert_eq!(
                        hex::encode(signature),
                        vector["witnesses"][name.as_str().unwrap()]["signature"]
                            .as_str()
                            .unwrap()
                    );
                    (*public, signature)
                })
                .collect();
            assert_eq!(
                hex::encode(prepared.witness_set(&witnesses).unwrap()),
                signed["witness_set"].as_str().unwrap()
            );
            let raw = prepared.encode_signed(&witnesses).unwrap();
            assert_eq!(hex::encode(&raw), signed["transaction"].as_str().unwrap());
            let decoded = decode(&raw, &script, Chain::Cardano).unwrap();
            assert_eq!(decoded.witnesses, witnesses);
            assert_eq!(
                decoded.prepared(&script, &prepared.inputs, &raw).unwrap(),
                prepared
            );
            let keys = signed_keys(&prepared, &script, &witnesses).unwrap();
            assert_eq!(
                script.satisfied(&keys, None, Some(prepared.ttl)),
                witnesses.len() >= 2,
                "{:?}",
                signed["signers"]
            );
        }
    }
}

/// Refused: another script's transaction, an input the account does not
/// hold, a witness over another body, a key twice; and a `before` script is
/// not satisfied past its slot.
#[test]
fn foreign_spends_and_witnesses_are_refused() {
    let fixture = fixture();
    let vector = &fixture["transactions"][0];
    let s1 = script(&fixture, "s1");
    let raw = hex::decode(vector["signed"][0]["transaction"].as_str().unwrap()).unwrap();
    assert!(decode(&raw, &script(&fixture, "s3"), Chain::Cardano).is_err());
    let decoded = decode(&raw, &s1, Chain::Cardano).unwrap();
    assert!(decoded.prepared(&s1, &[], &raw).is_err());
    let held = vec![CardanoInput {
        address: s1.address(Chain::CardanoPreprod).unwrap(),
        path: None,
        tx_hash: "aa".repeat(32),
        tx_index: 0,
        lovelace: 10_000_000,
        assets: Vec::new(),
        script_size: 0,
    }];
    let prepared = decoded.prepared(&s1, &held, &raw).unwrap();
    let mut other = prepared.clone();
    other.fee += 1;
    assert!(signed_keys(&other, &s1, &decoded.witnesses).is_err());
    let twice = vec![decoded.witnesses[0], decoded.witnesses[0]];
    assert!(signed_keys(&prepared, &s1, &twice).is_err());
    let mut tampered = raw.clone();
    *tampered.last_mut().unwrap() = 0xf5;
    assert!(decode(&tampered, &s1, Chain::Cardano).is_err());
    let s2 = script(&fixture, "s2");
    let both = s2.key_hashes();
    assert!(s2.satisfied(&both, None, Some(90_000_000)));
    assert!(!s2.satisfied(&both, None, Some(90_000_001)));
}

fn amounts(assets: &serde_json::Value) -> Vec<CardanoAssetAmount> {
    let mut amounts: Vec<CardanoAssetAmount> = assets
        .as_array()
        .unwrap()
        .iter()
        .map(|asset| CardanoAssetAmount {
            asset: CardanoAssetId {
                policy: hex::decode(asset["policy"].as_str().unwrap())
                    .unwrap()
                    .try_into()
                    .unwrap(),
                name: hex::decode(asset["name"].as_str().unwrap()).unwrap(),
            }
            .identifier(),
            quantity: number(&asset["quantity"]),
        })
        .collect();
    amounts.sort_by(|a, b| a.asset.cmp(&b.asset));
    amounts
}

/// CSL's spend `name` of an input holding native assets, with its signed
/// transaction, and what it holds.
fn asset_spend(fixture: &serde_json::Value, name: &str) -> (PreparedCardanoTransaction, Vec<u8>) {
    let vector = &fixture[name];
    let s1 = script(fixture, "s1");
    let prepared = PreparedCardanoTransaction {
        inputs: vector["inputs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|input| CardanoInput {
                address: s1.address(Chain::Cardano).unwrap(),
                path: None,
                tx_hash: input["tx_hash"].as_str().unwrap().into(),
                tx_index: input["tx_index"].as_u64().unwrap() as u32,
                lovelace: number(&input["lovelace"]),
                assets: amounts(&input["assets"]),
                script_size: 0,
            })
            .collect(),
        outputs: vector["outputs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|output| CardanoOutput {
                address: output["address"].as_str().unwrap().into(),
                lovelace: number(&output["lovelace"]),
                assets: amounts(&output["assets"]),
            })
            .collect(),
        fee: number(&vector["fee"]),
        ttl: number(&vector["ttl"]),
        script: Some(spend(&s1, None)),
        message: Vec::new(),
        staking: None,
    };
    let raw = hex::decode(vector["transaction"].as_str().unwrap()).unwrap();
    (prepared, raw)
}

/// CSL's spends of an input holding native assets of two policies, one
/// returning every asset to the script and one paying part of an asset out,
/// are written, signed and read back here byte for byte, each output holding
/// assets with at least the minimum ADA CSL finds for it; the planner builds
/// the payment from the same input.
#[test]
fn a_spend_pays_or_returns_every_native_asset() {
    let fixture = fixture();
    let s1 = script(&fixture, "s1");
    let own = s1.address(Chain::Cardano).unwrap();
    let hash_witnesses = |prepared: &PreparedCardanoTransaction| -> Vec<Witness> {
        let hash = prepared.transaction_hash().unwrap();
        [0, 2]
            .iter()
            .map(|index| {
                let (private, public, _) = crate::derivation::cardano::cosigner_keys(
                    fixture["cosigners"][*index]["phrase"].as_str().unwrap(),
                    "",
                    1,
                )
                .unwrap()
                .remove(0);
                (
                    public,
                    crate::derivation::ed25519_extended::sign(&private, &public, &hash).unwrap(),
                )
            })
            .collect()
    };
    for name in ["asset_spend", "asset_payment"] {
        let vector = &fixture[name];
        let (prepared, raw) = asset_spend(&fixture, name);
        assert_eq!(hex::encode(prepared.body().unwrap()), vector["body"]);
        assert_eq!(
            hex::encode(prepared.transaction_hash().unwrap()),
            vector["hash"]
        );
        let witnesses = hash_witnesses(&prepared);
        assert_eq!(
            hex::encode(prepared.witness_set(&witnesses).unwrap()),
            vector["witness_set"]
        );
        assert_eq!(prepared.encode_signed(&witnesses).unwrap(), raw);
        let decoded = decode(&raw, &s1, Chain::Cardano).unwrap();
        assert_eq!(
            decoded.prepared(&s1, &prepared.inputs, &raw).unwrap(),
            prepared
        );
        let params = crate::api::koios::CardanoProtocolParams {
            fee_per_byte: 44,
            fee_fixed: 155_381,
            fee_per_script_byte: 15,
            coins_per_utxo_byte: number(&vector["coins_per_utxo_byte"]),
            max_tx_size: 16_384,
            max_value_size: 5_000,
            stake_key_deposit: 2_000_000,
        };
        for (output, minimum) in prepared
            .outputs
            .iter()
            .zip(["payment_minimum_ada", "change_minimum_ada"])
            .filter(|(output, _)| !output.assets.is_empty())
        {
            assert_eq!(
                crate::send::cardano::minimum_ada(&output.address, &output.assets, &params)
                    .unwrap(),
                number(&vector[minimum]),
                "{name} {minimum}"
            );
        }
        let [paid] = prepared.outputs[0].assets.as_slice() else {
            continue;
        };
        let planned = PreparedCardanoTransaction::plan(
            &prepared.inputs,
            &params,
            &own,
            &prepared.outputs[0].address,
            &crate::send::cardano::CardanoTransfer::Asset {
                asset: CardanoAssetId::parse(&paid.asset).unwrap(),
                quantity: paid.quantity,
            },
            prepared.ttl,
            prepared.script.as_ref(),
            &[],
        )
        .unwrap();
        assert_eq!(planned.outputs[0], prepared.outputs[0]);
        assert_eq!(planned.outputs[1].assets, prepared.outputs[1].assets);
        planned.conserves().unwrap();
    }
}

/// Refused, as not returning every input's value: CSL's asset spends with
/// one asset left out of the change, which the fee cannot carry, and with
/// one unit more of an asset paid than the input holds.
#[test]
fn a_spend_that_drops_or_adds_a_native_asset_is_refused() {
    let fixture = fixture();
    let s1 = script(&fixture, "s1");
    for name in ["asset_spend", "asset_payment"] {
        let (prepared, _) = asset_spend(&fixture, name);
        let mut dropped = prepared.clone();
        dropped.outputs[1].assets.pop();
        let mut added = prepared.clone();
        added.outputs[1].assets[0].quantity += 1;
        for altered in [dropped, added] {
            let raw = altered.encode_signed(&[]).unwrap();
            let error = decode(&raw, &s1, Chain::Cardano)
                .unwrap()
                .prepared(&s1, &altered.inputs, &raw)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("does not return every input's value"),
                "{error}"
            );
        }
    }
}

/// CSL's asset spend with a mint or a burn beside is refused as minting or
/// burning native assets.
#[test]
fn a_spend_that_mints_or_burns_is_refused() {
    let fixture = fixture();
    let s1 = script(&fixture, "s1");
    let (_, raw) = asset_spend(&fixture, "asset_payment");
    for quantity in [5i64, -5] {
        let mut value: Value = ciborium::de::from_reader(raw.as_slice()).unwrap();
        let Value::Array(parts) = &mut value else {
            panic!("{value:?}")
        };
        let Value::Map(body) = &mut parts[0] else {
            panic!("{parts:?}")
        };
        body.push((
            Value::Integer(9.into()),
            Value::Map(vec![(
                Value::Bytes(vec![0xab; 28]),
                Value::Map(vec![(
                    Value::Bytes(b"token".to_vec()),
                    Value::Integer(quantity.into()),
                )]),
            )]),
        ));
        let mut minting = Vec::new();
        ciborium::ser::into_writer(&value, &mut minting).unwrap();
        let error = decode(&minting, &s1, Chain::Cardano)
            .unwrap_err()
            .to_string();
        assert!(error.contains("mints or burns native assets"), "{error}");
    }
}

/// CSL's spend with its payment's address replaced by `address`.
fn paying(raw: &[u8], address: Vec<u8>) -> Vec<u8> {
    let mut value: Value = ciborium::de::from_reader(raw).unwrap();
    let Value::Array(parts) = &mut value else {
        panic!("{value:?}")
    };
    let Value::Map(body) = &mut parts[0] else {
        panic!("{parts:?}")
    };
    let (_, Value::Array(outputs)) = body
        .iter_mut()
        .find(|(key, _)| *key == Value::Integer(1.into()))
        .unwrap()
    else {
        panic!("no outputs")
    };
    let Value::Array(payment) = &mut outputs[0] else {
        panic!("{outputs:?}")
    };
    payment[0] = Value::Bytes(address);
    let mut raw = Vec::new();
    ciborium::ser::into_writer(&value, &mut raw).unwrap();
    raw
}

/// Each output address CSL writes is read by its header: a payment address
/// of the account's network, Shelley (types 0 to 7) or Byron (type 8), as
/// CSL writes its text; of the other network as another network's; a reward
/// address, a header with bits CIP-19 leaves unused, a payment address cut
/// short and a Byron address whose CRC fails as unread. A stored output is
/// held to the same.
#[test]
fn output_addresses_are_read_by_type_and_network() {
    let fixture = fixture();
    let s1 = script(&fixture, "s1");
    let raw = hex::decode(
        fixture["transactions"][0]["signed"][0]["transaction"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let other = "This transaction is for another network.";
    let unread = "The transaction is not a script spend as Spectra writes one.";
    for vector in fixture["addresses"].as_array().unwrap() {
        let bytes = hex::decode(vector["bytes"].as_str().unwrap()).unwrap();
        let (kind, header) = (
            vector["kind"].as_str().unwrap(),
            vector["header"].as_u64().unwrap(),
        );
        for (chain, id) in [
            (Chain::Cardano, "cardano"),
            (Chain::CardanoPreprod, "cardano-preprod"),
        ] {
            let context = format!("{kind} of {} on {id}", vector["chain"]);
            let read = address(&bytes, chain).map_err(|error| error.to_string());
            let read = read.as_ref().map(String::as_str).map_err(String::as_str);
            match (header, vector["chain"] == id) {
                (0..=8, true) => {
                    assert_eq!(read, Ok(vector["text"].as_str().unwrap()), "{context}");
                    // CSL's spend returns its change on mainnet.
                    if chain == Chain::Cardano {
                        let decoded = decode(&paying(&raw, bytes.clone()), &s1, chain).unwrap();
                        assert_eq!(decoded.outputs[0].address, vector["text"], "{context}");
                    }
                }
                (0..=8, false) => assert_eq!(read, Err(other), "{context}"),
                _ => assert_eq!(read, Err(unread), "{context}"),
            }
        }
    }
    let byron = fixture["addresses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|vector| vector["kind"] == "byron" && vector["chain"] == "cardano")
        .unwrap();
    let mut byron_crc = hex::decode(byron["bytes"].as_str().unwrap()).unwrap();
    *byron_crc.last_mut().unwrap() ^= 1;
    let base = hex::decode(fixture["recipient"]["bytes"].as_str().unwrap()).unwrap();
    let mut unused_bits = base.clone();
    unused_bits[0] |= 0x02;
    for malformed in [base[..56].to_vec(), unused_bits, byron_crc, Vec::new()] {
        assert_eq!(
            address(&malformed, Chain::Cardano).unwrap_err().to_string(),
            unread
        );
    }
    let mut stored = decode(&raw, &s1, Chain::Cardano)
        .unwrap()
        .prepared(
            &s1,
            &[CardanoInput {
                address: s1.address(Chain::Cardano).unwrap(),
                path: None,
                tx_hash: "aa".repeat(32),
                tx_index: 0,
                lovelace: 10_000_000,
                assets: Vec::new(),
                script_size: 0,
            }],
            &raw,
        )
        .unwrap();
    payable(&stored, Chain::Cardano).unwrap();
    assert_eq!(
        payable(&stored, Chain::CardanoPreprod)
            .unwrap_err()
            .to_string(),
        other
    );
    stored.outputs[0].address = byron["text"].as_str().unwrap().into();
    payable(&stored, Chain::Cardano).unwrap();
    assert_eq!(
        payable(&stored, Chain::CardanoPreprod)
            .unwrap_err()
            .to_string(),
        other
    );
}

/// A script spend's CIP-20 message reads back from a cosigner's copy as
/// written; other auxiliary data, or a line past 64 bytes, is refused.
#[test]
fn a_spend_carries_its_message_between_cosigners() {
    let fixture = fixture();
    let s1 = script(&fixture, "s1");
    let raw = hex::decode(
        fixture["transactions"][0]["signed"][0]["transaction"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let held = vec![CardanoInput {
        address: s1.address(Chain::CardanoPreprod).unwrap(),
        path: None,
        tx_hash: "aa".repeat(32),
        tx_index: 0,
        lovelace: 10_000_000,
        assets: Vec::new(),
        script_size: 0,
    }];
    let mut prepared = decode(&raw, &s1, Chain::Cardano)
        .unwrap()
        .prepared(&s1, &held, &raw)
        .unwrap();
    prepared.message = crate::send::cardano::message_lines("Payroll, December");
    let raw = prepared.encode_signed(&[]).unwrap();
    assert_eq!(
        decode(&raw, &s1, Chain::Cardano)
            .unwrap()
            .prepared(&s1, &held, &raw)
            .unwrap(),
        prepared
    );
    // Label 675 in place of 674.
    let label = raw
        .windows(3)
        .rposition(|bytes| bytes == [0x19, 0x02, 0xa2])
        .unwrap();
    let mut other = raw.clone();
    other[label + 2] = 0xa3;
    assert!(decode(&other, &s1, Chain::Cardano).is_err());
    prepared.message = vec!["x".repeat(65)];
    assert!(decode(&prepared.encode_signed(&[]).unwrap(), &s1, Chain::Cardano).is_err());
}
