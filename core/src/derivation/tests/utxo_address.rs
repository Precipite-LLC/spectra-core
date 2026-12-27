use super::*;
use crate::derivation::types::BitcoinScriptType::{P2pkh, P2shP2wpkh, P2tr, P2wpkh};

/// Each output a key owns, on every network with Bitcoin-format addresses,
/// is one script whichever way it is reached: rust-bitcoin's for the key,
/// and the one its address is read back as, which names that address again.
#[test]
fn an_address_and_its_script_name_each_other_on_every_network() {
    let key = secp256k1::PublicKey::from_secret_key(
        secp256k1::SECP256K1,
        &secp256k1::SecretKey::from_slice(&[1; 32]).unwrap(),
    );
    let networks = Chain::all().filter(|chain| {
        chain.fixed_utxo_address_versions().is_ok() || chain.cashaddr_prefix().is_some()
    });
    let mut refused = Vec::new();
    for chain in networks {
        for kind in [P2pkh, P2shP2wpkh, P2wpkh, P2tr] {
            let Ok(address) = chain.encode_discovery_address(&key, kind) else {
                refused.push((chain, kind));
                continue;
            };
            // A network without witness outputs has the key's P2PKH alone.
            let owned = if chain.account_spends_witness(0) {
                kind
            } else {
                P2pkh
            };
            let output = parse_utxo_address(chain, &address).unwrap();
            let script = output.script_pubkey();
            assert_eq!(
                script,
                owned.script(&bitcoin::CompressedPublicKey(key)).as_bytes(),
                "{chain} {kind:?}"
            );
            assert_eq!(ParsedUtxoAddress::from_script(&script), Some(output));
            assert_eq!(script_address(chain, &script), Some(address), "{chain}");
        }
    }
    assert_eq!(
        refused,
        [(Chain::Litecoin, P2tr), (Chain::LitecoinTestnet, P2tr)]
    );
}

/// A script no address names: a hash or a program of another length than its
/// push says, data, a bare key.
#[test]
fn a_script_no_address_names_has_none() {
    let short_hash = [&[0x76, 0xa9, 0x14][..], &[7; 19], &[0x88, 0xac]].concat();
    let long_hash = [&[0xa9, 0x14][..], &[7; 21], &[0x87]].concat();
    let short_program = [&[0x00, 0x14][..], &[7; 19]].concat();
    let data = [&[0x6a, 0x14][..], &[7; 20]].concat();
    let bare_key = [&[0x21][..], &[2; 33], &[0xac]].concat();
    for script in [short_hash, long_hash, short_program, data, bare_key, vec![]] {
        assert_eq!(
            ParsedUtxoAddress::from_script(&script),
            None,
            "{script:02x?}"
        );
        assert_eq!(script_address(Chain::Bitcoin, &script), None);
    }
}

/// The CHIP's CashAddresses, plain and token-aware, on both networks'
/// prefixes: each names its hash, says whether it takes CashTokens, and is
/// written back from the other form. One of a 32-byte hash is not read, and
/// eCash reads no token-aware version.
#[test]
fn token_aware_addresses_are_the_chips() {
    let fixture = crate::registry::cash_token::tests::chip();
    let mut read = 0;
    for row in fixture["addresses"].as_array().unwrap() {
        let address = row["address"].as_str().unwrap();
        let chain = match address.split(':').next().unwrap() {
            "bitcoincash" => Chain::BitcoinCash,
            "bchtest" => Chain::BitcoinCashTestnet,
            other => panic!("{other}"),
        };
        let kind = row["type"].as_u64().unwrap();
        let hash = hex::decode(row["hash"].as_str().unwrap()).unwrap();
        let Ok(hash) = <[u8; 20]>::try_from(hash) else {
            assert!(parse_utxo_address(chain, address).is_err(), "{address}");
            assert!(!takes_cash_tokens(chain, address), "{address}");
            continue;
        };
        let expected = match kind {
            0 | 2 => ParsedUtxoAddress::P2pkh(hash),
            _ => ParsedUtxoAddress::P2sh(hash),
        };
        assert_eq!(parse_utxo_address(chain, address).unwrap(), expected);
        assert_eq!(takes_cash_tokens(chain, address), kind >= 2, "{address}");
        let aware = cash_token_address(chain, address).unwrap();
        assert!(takes_cash_tokens(chain, &aware), "{aware}");
        if kind >= 2 {
            assert_eq!(aware, address);
        }
        read += 1;
    }
    assert_eq!(read, 20);
}
