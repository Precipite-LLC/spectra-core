//! The token prefix against the CHIP's own vectors (`cash-tokens.json`).

use super::*;

pub(crate) fn chip() -> serde_json::Value {
    serde_json::from_str(include_str!("../../../tests/fixtures/cash-tokens.json")).unwrap()
}

fn prefixes(vectors: &serde_json::Value, kind: &str) -> Vec<(String, Vec<u8>)> {
    vectors[kind]
        .as_array()
        .unwrap()
        .iter()
        .map(|vector| {
            (
                vector["name"].as_str().unwrap().to_string(),
                hex::decode(vector["prefix"].as_str().unwrap()).unwrap(),
            )
        })
        .collect()
}

/// Every prefix the CHIP calls valid is read whole, says what its name
/// does, and is written back byte for byte before the script.
#[test]
fn the_chips_valid_prefixes_are_read_and_written() {
    let script = [0x76, 0xa9];
    let vectors = prefixes(&chip(), "valid");
    assert_eq!(vectors.len(), 27);
    for (name, prefix) in vectors {
        let field = [&prefix[..], &script].concat();
        let (token, rest) = CashToken::read(&field).unwrap();
        let token = token.unwrap();
        assert_eq!(rest, script, "{name}");
        assert_eq!(token.identifier(), "bb".repeat(32));
        let amount: u64 = name
            .rsplit_once("; ")
            .and_then(|(_, amount)| amount.strip_suffix(" fungible"))
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(token.amount, amount, "{name}");
        assert_eq!(token.nft.is_none(), name.starts_with("no NFT"), "{name}");
        if let Some(nft) = &token.nft {
            let length: usize = name.split_once('-').unwrap().0.parse().unwrap();
            assert_eq!(nft.commitment, vec![0xcc; length], "{name}");
            let kind = ["immutable", "mutable", "minting"][usize::from(nft.capability)];
            assert!(name.contains(&format!(" {kind} NFT")), "{name}");
        }
        assert_eq!(token.before(&script), field, "{name}");
    }
}

/// Those it calls invalid, and those whose commitment is longer than
/// consensus takes, are refused; a script with no prefix carries no token.
#[test]
fn the_chips_invalid_prefixes_are_refused() {
    let vectors = chip();
    for (name, prefix) in prefixes(&vectors, "invalid")
        .into_iter()
        .chain(prefixes(&vectors, "reserved"))
    {
        assert!(CashToken::read(&prefix).is_err(), "{name}");
        assert!(locking_script(&prefix).is_none(), "{name}");
    }
    let plain = [0x76, 0xa9, 0x14];
    assert_eq!(CashToken::read(&plain).unwrap(), (None, &plain[..]));
    assert_eq!(CashToken::read(&[]).unwrap(), (None, &[][..]));
}

/// A category is written reversed, as the transaction id it is.
#[test]
fn a_category_reads_back_from_its_identifier() {
    let mut category = [0u8; 32];
    category[0] = 1;
    let identifier = category_identifier(&category);
    assert!(identifier.ends_with("01") && identifier.starts_with("00"));
    assert_eq!(parse_category(&identifier), Some(category));
    assert_eq!(parse_category("ab"), None);
}

/// Fungible tokens are summed by category; an NFT, a prefix that is not
/// valid and a sum no category can hold leave no totals.
#[test]
fn fungible_tokens_are_summed_by_category() {
    let field = |category: u8, amount: u64| {
        CashToken::fungible([category; 32], amount)
            .unwrap()
            .before(&[0x51])
    };
    let sum = |fields: &[Vec<u8>]| fungible_totals(fields.iter().map(Vec::as_slice));
    assert_eq!(
        sum(&[field(1, 5), field(2, 7), field(1, 6), vec![0x51]]).unwrap(),
        [([1; 32], 11), ([2; 32], 7)].into()
    );
    let nft = CashToken {
        category: [1; 32],
        nft: Some(CashNft {
            capability: 0,
            commitment: Vec::new(),
        }),
        amount: 3,
    };
    assert!(sum(&[field(1, 5), nft.before(&[0x51])]).is_none());
    assert!(sum(&[vec![PREFIX_TOKEN, 0]]).is_none());
    assert!(sum(&[field(1, i64::MAX as u64), field(1, 1)]).is_none());
    assert!(CashToken::fungible([1; 32], 0).is_none());
    assert!(CashToken::fungible([1; 32], 1 << 63).is_none());
}
