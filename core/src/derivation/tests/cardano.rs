use super::*;
use bech32::{Bech32, Bech32m, ByteIterExt, Fe32, Fe32IterExt, Hrp};

/// An address cardano-serialization-lib writes: its text, its bytes and the
/// CIP-19 type of its header.
struct Vector {
    chain: Chain,
    text: String,
    bytes: Vec<u8>,
    kind: u8,
}

/// Every address type on mainnet and on Preprod.
fn vectors() -> Vec<Vector> {
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/cardano-multisig.json"
    ))
    .unwrap();
    fixture["addresses"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            let text = |field: &str| row[field].as_str().unwrap().to_string();
            Vector {
                chain: Chain::from_str_id(&text("chain")).unwrap(),
                text: text("text"),
                bytes: hex::decode(text("bytes")).unwrap(),
                kind: row["header"].as_u64().unwrap().try_into().unwrap(),
            }
        })
        .collect()
}

/// Each address reads as what its type names, on its own network alone, and
/// is written back as the SDK writes it; every one but a reward address is
/// one an output pays.
#[test]
fn every_address_type_reads_as_what_it_names() {
    for Vector {
        chain,
        text,
        bytes,
        kind,
    } in vectors()
    {
        let hash = |at: usize| -> [u8; 28] { bytes[at..at + 28].try_into().unwrap() };
        let credential = |script: bool, at: usize| {
            if script {
                Credential::Script(hash(at))
            } else {
                Credential::Key(hash(at))
            }
        };
        let mainnet = !chain.is_testnet();
        let expected = match kind {
            0..=7 => CardanoAddress::Payment {
                mainnet,
                payment: credential([1, 3, 5, 7].contains(&kind), 1),
                stake: (kind <= 3).then(|| credential(kind >= 2, 29)),
            },
            8 => CardanoAddress::Byron {
                magic: (!mainnet).then_some(1),
            },
            _ => CardanoAddress::Reward {
                mainnet,
                stake: credential(kind == 15, 1),
            },
        };
        let address = CardanoAddress::parse(&text).unwrap();
        assert_eq!(address, expected, "{text}");
        assert_eq!(address_text(&bytes).unwrap(), text);
        for other in [Chain::Cardano, Chain::CardanoPreprod] {
            assert_eq!(address.is_on(other), other == chain, "{text}");
        }
        assert_eq!(
            decode_cardano_addr_bytes(&text).ok(),
            (kind <= 8).then_some(bytes.clone()),
            "{text}"
        );
        if let CardanoAddress::Payment { payment, stake, .. } = address
            && ![4, 5].contains(&kind)
        {
            assert_eq!(payment_address(payment, stake, mainnet).unwrap(), text);
        }
    }
}

/// Bytes cut short, run on, or with a network no address names are no
/// address, and neither is a type CIP-19 leaves unused.
#[test]
fn bytes_that_are_not_one_whole_address_are_refused() {
    for Vector {
        text, bytes, kind, ..
    } in vectors()
    {
        let run_on = [&bytes[..], &[0]].concat();
        assert!(CardanoAddress::read(&run_on).is_err(), "{text}");
        for length in 0..bytes.len() {
            assert!(CardanoAddress::read(&bytes[..length]).is_err(), "{text}");
        }
        if kind != 8 {
            let mut header = bytes.clone();
            header[0] |= 0x02;
            assert!(CardanoAddress::read(&header).is_err(), "{text}");
        }
    }
    for kind in 9u8..=13 {
        for length in [29, 57] {
            let mut unused = vec![7; length];
            unused[0] = kind << 4 | 1;
            assert!(CardanoAddress::read(&unused).is_err(), "{kind} {length}");
        }
    }
}

/// An address has one spelling: the same bytes under another prefix, with
/// bech32m's checksum, in capitals or with bits set past their end are
/// refused.
#[test]
fn an_address_spelled_another_way_is_refused() {
    for Vector { text, bytes, .. } in vectors() {
        let Some((own, _)) = text.split_once('1').filter(|_| bytes[0] >> 4 != 8) else {
            continue;
        };
        for prefix in ["addr", "addr_test", "stake", "stake_test", "pool"] {
            let hrp = Hrp::parse(prefix).unwrap();
            let spelled = bech32::encode::<Bech32>(hrp, &bytes).unwrap();
            assert_eq!(
                CardanoAddress::parse(&spelled).is_ok(),
                prefix == own,
                "{spelled}"
            );
        }
        let hrp = Hrp::parse(own).unwrap();
        let bech32m = bech32::encode::<Bech32m>(hrp, &bytes).unwrap();
        assert!(CardanoAddress::parse(&bech32m).is_err(), "{bech32m}");
        assert!(CardanoAddress::parse(&text.to_uppercase()).is_err());
        let mut symbols: Vec<Fe32> = bytes.iter().copied().bytes_to_fes().collect();
        let last = symbols.last_mut().unwrap();
        if bytes.len() % 5 != 0 {
            *last = Fe32::try_from(last.to_u8() | 1).unwrap();
            let padded: String = symbols
                .into_iter()
                .with_checksum::<Bech32>(&hrp)
                .chars()
                .collect();
            assert!(CardanoAddress::parse(&padded).is_err(), "{padded}");
        }
    }
    assert!(CardanoAddress::parse("").is_err());
    assert!(CardanoAddress::parse("addr1").is_err());
}

/// CIP-105's DRep key at role 3, public from the account's public key and
/// private from its secret, and its stake key beside it, are the SDK's.
#[test]
fn the_drep_key_is_the_sdks() {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/cardano-dapp.json")).unwrap();
    let expected = &vectors["cip95"];
    let phrase = vectors["phrase"].as_str().unwrap();
    let account = account_signing_key(phrase, "", "m/1852'/1815'/0'/0/0").unwrap();
    let public = CardanoAccountKey::from_phrase(phrase, "", "m/1852'/1815'/0'/0/0").unwrap();
    assert_eq!(
        hex::encode(public.drep_public_key().unwrap()),
        expected["public_key"]
    );
    assert_eq!(
        hex::encode(public.stake_public_key().unwrap()),
        expected["stake_public_key"]
    );
    let (key, signing) = drep_signing_key(&account).unwrap();
    assert_eq!(signing, public.drep_public_key().unwrap());
    assert_eq!(
        crate::derivation::ed25519_extended::public_key(&key).unwrap(),
        signing
    );
    assert_eq!(
        hex::encode(verification_key_hash(&signing)),
        expected["key_hash"]
    );
}
