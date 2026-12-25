use super::*;

/// Every transfer's runestone is the bytes ord's encoding writes, which the
/// same library reads back as that edict and pointer.
#[test]
fn a_transfer_runestone_is_the_one_ords_encoding_writes() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/runestones.json")).unwrap();
    let transfers = fixture["transfers"].as_array().unwrap();
    assert!(transfers.len() >= 6);
    for case in transfers {
        let id = RuneId::parse(case["id"].as_str().unwrap()).unwrap();
        assert_eq!(id.to_string(), case["id"]);
        let script = transfer_runestone(
            id,
            case["amount"].as_str().unwrap().parse().unwrap(),
            case["output"].as_u64().unwrap() as u32,
            case["pointer"].as_u64().unwrap() as u32,
        );
        assert_eq!(hex::encode(script), case["script"], "{case}");
    }
}

/// A rune's places are those the same library decodes from the transaction
/// etching it, none where it names none, and no transaction that etches
/// nothing, by its runestone or for want of one, has any.
#[test]
fn an_etching_gives_the_places_ords_decoding_reads() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/runestones.json")).unwrap();
    let etchings = fixture["etchings"].as_array().unwrap();
    assert!(etchings.len() >= 9);
    let etched = |scripts: &[&str]| {
        etched_divisibility(&bitcoin::Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: Vec::new(),
            output: scripts
                .iter()
                .map(|script| bitcoin::TxOut {
                    value: bitcoin::Amount::ZERO,
                    script_pubkey: hex::decode(script).unwrap().into(),
                })
                .collect(),
        })
        .map(u64::from)
    };
    let payment = format!("0014{}", "11".repeat(20));
    for case in etchings {
        let script = case["script"].as_str().unwrap();
        assert_eq!(
            etched(&[&payment, script]),
            case["divisibility"].as_u64(),
            "{case}"
        );
    }
    let script = etchings[0]["script"].as_str().unwrap();
    // Its payload over two pushes is one, an opcode or a short push after it
    // makes a cenotaph of it, and the first runestone is the transaction's.
    let (head, tail) = script[6..].split_at(8);
    let split = format!("6a5d04{head}{:02x}{tail}", tail.len() / 2);
    assert_eq!(etched(&[&split]), Some(2));
    assert_eq!(etched(&[&format!("{script}51")]), None);
    assert_eq!(etched(&[&format!("{script}05")]), None);
    let five = etchings[1]["script"].as_str().unwrap();
    assert_eq!(etched(&[five, script]), Some(5));
    assert_eq!(etched(&[&payment]), None);
}

#[test]
fn a_rune_id_is_two_canonical_decimals_past_the_genesis_block() {
    for valid in [
        "1:0",
        "840000:3",
        "18446744073709551615:4294967295",
        " 840000:3 ",
    ] {
        assert!(RuneId::parse(valid).is_some(), "{valid}");
    }
    for invalid in [
        "0:0",
        "0:1",
        "840000",
        "840000:",
        ":3",
        "840000:03",
        "0840000:3",
        "840000:3:1",
        "840000:-3",
        "840000:4294967296",
        "18446744073709551616:0",
        "UNCOMMON•GOODS",
    ] {
        assert!(RuneId::parse(invalid).is_none(), "{invalid}");
    }
}
