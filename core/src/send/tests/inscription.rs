//! BRC-20 transfer inscriptions against an independent inscriber's
//! (`tests/vectors/generate-brc20-vectors.cjs`): the envelope, its leaf
//! hash and control block, the commit's address and id, and the reveal and
//! the transaction taking the commit back signed, byte for byte.

use super::*;
use crate::send::stages::UtxoPreparedInput;

struct Fixture {
    holder: UtxoSendSource,
    key: Zeroizing<Vec<u8>>,
    vectors: Vec<serde_json::Value>,
}

fn fixture() -> Fixture {
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/brc20-inscriptions.json"
    ))
    .unwrap();
    Fixture {
        holder: UtxoSendSource {
            address: fixture["holder"].as_str().unwrap().into(),
            derivation_path: Some(fixture["path"].as_str().unwrap().into()),
            script_pubkey: hex::decode(fixture["holder_script"].as_str().unwrap()).unwrap(),
        },
        key: Zeroizing::new(hex::decode(fixture["private_key"].as_str().unwrap()).unwrap()),
        vectors: fixture["vectors"].as_array().unwrap().clone(),
    }
}

/// `vector`'s two transactions as core prepares them.
fn prepared(fixture: &Fixture, vector: &serde_json::Value) -> PreparedInscription {
    let sats = |field: &str| vector[field].as_u64().unwrap();
    let content = transfer_content(
        vector["ticker"].as_str().unwrap(),
        vector["amount"].as_str().unwrap(),
    );
    let (script, _) = commit_output(&fixture.holder.script_pubkey, &content).unwrap();
    PreparedInscription {
        commit: PreparedAccountTransfer {
            inputs: vec![UtxoPreparedInput {
                source: fixture.holder.clone(),
                utxo: UtxoInput {
                    txid: vector["coin"]["txid"].as_str().unwrap().parse().unwrap(),
                    vout: u32::try_from(vector["coin"]["vout"].as_u64().unwrap()).unwrap(),
                    value: vector["coin"]["value"].as_u64().unwrap(),
                    script_pubkey: fixture.holder.script_pubkey.clone(),
                },
                height: None,
            }],
            outputs: vec![
                (script, POSTAGE + sats("reveal_fee")),
                (fixture.holder.script_pubkey.clone(), sats("change")),
            ],
            fee: sats("commit_fee"),
            protocol: AccountProtocol::Bitcoin,
            silent_payments: Vec::new(),
        },
        holder: fixture.holder.clone(),
        content,
        reveal_fee: sats("reveal_fee"),
    }
}

/// The text, the envelope script, its leaf hash and control block, the
/// commit's address and both ids are another inscriber's, for tickers of
/// four and five bytes, of one character, of ones JSON escapes and with a
/// space.
#[test]
fn an_inscription_is_the_one_another_inscriber_makes() {
    let fixture = fixture();
    assert!(fixture.vectors.len() >= 6);
    for vector in &fixture.vectors {
        let prepared = prepared(&fixture, vector);
        assert_eq!(prepared.content, vector["content"].as_str().unwrap());
        let output = CommitOutput::new(&fixture.holder.script_pubkey, &prepared.content).unwrap();
        assert_eq!(hex::encode(output.script.as_bytes()), vector["script"]);
        assert_eq!(
            hex::encode(
                TapLeafHash::from_script(&output.script, LeafVersion::TapScript).to_byte_array()
            ),
            vector["leaf_hash"]
        );
        assert_eq!(
            hex::encode(
                output
                    .info
                    .control_block(&(output.script.clone(), LeafVersion::TapScript))
                    .unwrap()
                    .serialize()
            ),
            vector["control_block"]
        );
        let (script, vsize) =
            commit_output(&fixture.holder.script_pubkey, &prepared.content).unwrap();
        assert_eq!(hex::encode(&script), vector["commit_script"]);
        assert_eq!(
            crate::send::account_utxo::source_script(
                Chain::Bitcoin,
                vector["commit_address"].as_str().unwrap()
            )
            .unwrap(),
            script
        );
        assert_eq!(vsize, vector["reveal_vsize"].as_u64().unwrap());
        prepared.validate(Chain::Bitcoin).unwrap();
        assert_eq!(prepared.commit_txid().to_string(), vector["commit_txid"]);
        assert_eq!(
            prepared.reveal_txid().unwrap().to_string(),
            vector["reveal_txid"]
        );
        assert_eq!(
            prepared.inscription_id().unwrap(),
            format!("{}i0", vector["reveal_txid"].as_str().unwrap())
        );
    }
}

/// Signed, the reveal is another signer's byte for byte, its signature over
/// the hash a third library computes; the commit keeps the id it was
/// reviewed under; and the send is known by the reveal's.
#[test]
fn a_signed_reveal_is_the_one_another_signer_makes() {
    let fixture = fixture();
    for vector in &fixture.vectors {
        let prepared = prepared(&fixture, vector);
        let output = CommitOutput::new(&fixture.holder.script_pubkey, &prepared.content).unwrap();
        assert_eq!(
            hex::encode(
                output
                    .sighash(
                        &output.reveal(prepared.committed(), POSTAGE),
                        prepared.commit.outputs[0].1
                    )
                    .unwrap()
            ),
            vector["reveal_sighash"]
        );
        let signed = prepared
            .sign(
                Chain::Bitcoin,
                std::slice::from_ref(&fixture.key),
                &fixture.key,
            )
            .unwrap();
        let SignedPayload::Inscription { commit, reveal } = &signed.payload else {
            panic!("not an inscription");
        };
        assert_eq!(*reveal, vector["reveal"]);
        assert_eq!(
            signed.transaction_hash.as_deref(),
            vector["reveal_txid"].as_str()
        );
        assert_eq!(
            crate::send::payload::bitcoin_transaction_id(commit).as_deref(),
            vector["commit_txid"].as_str()
        );
        // Its whole signature is over the commit's own coin.
        let commit: Transaction = bitcoin::consensus::encode::deserialize_hex(commit).unwrap();
        assert_eq!(commit.input[0].witness.len(), 1);
    }
}

/// Nothing that would leave the reveal's coin somewhere the reveal cannot
/// spend it, or change an id after review, is signed: another output or
/// value, more outputs, a coin whose id covers a signature, another holder,
/// another key, another network.
#[test]
fn transactions_that_are_not_the_reviewed_inscription_are_refused() {
    let fixture = fixture();
    let vector = &fixture.vectors[0];
    let refused = |edit: fn(&mut PreparedInscription)| {
        let mut altered = prepared(&fixture, vector);
        edit(&mut altered);
        assert!(altered.validate(Chain::Bitcoin).is_err());
        assert!(
            altered
                .sign(
                    Chain::Bitcoin,
                    std::slice::from_ref(&fixture.key),
                    &fixture.key
                )
                .is_err()
        );
    };
    // Another text, whose output is another.
    refused(|p| p.content = transfer_content("ordi", "101"));
    refused(|p| p.reveal_fee += 1);
    refused(|p| p.commit.outputs.swap(0, 1));
    refused(|p| {
        let (script, value) = p.commit.outputs[1].clone();
        p.commit.outputs[1].1 = value - 1_000;
        p.commit.outputs.push((script, 1_000));
    });
    // A key hash coin's signature is part of the commit's id.
    refused(|p| {
        let mut script = vec![0x76, 0xa9, 0x14];
        script.extend([7; 20]);
        script.extend([0x88, 0xac]);
        p.commit.inputs[0].utxo.script_pubkey.clone_from(&script);
        p.commit.inputs[0].source.script_pubkey = script;
    });
    refused(|p| p.holder.script_pubkey = vec![0x00, 0x14, 7, 7]);
    refused(|p| p.holder.script_pubkey[2..].fill(0xff));
    let prepared = prepared(&fixture, vector);
    assert!(prepared.validate(Chain::Litecoin).is_err());
    assert!(
        prepared
            .sign(
                Chain::Bitcoin,
                std::slice::from_ref(&fixture.key),
                &[7u8; 32]
            )
            .is_err()
    );
}

/// `vector`'s commit output and another payment to its address, taken back
/// to the holder's own.
fn returning(fixture: &Fixture, vector: &serde_json::Value) -> PreparedCommitReturn {
    let prepared = prepared(fixture, vector);
    let (script_pubkey, value) = prepared.commit.outputs[0].clone();
    let other = &vector["other_payment"];
    let coins = vec![
        UtxoInput {
            txid: prepared.commit_txid().into(),
            vout: 0,
            value,
            script_pubkey: script_pubkey.clone(),
        },
        UtxoInput {
            txid: other["txid"].as_str().unwrap().parse().unwrap(),
            vout: u32::try_from(other["vout"].as_u64().unwrap()).unwrap(),
            value: other["value"].as_u64().unwrap(),
            script_pubkey,
        },
    ];
    let fee = vector["return_fee"].as_u64().unwrap();
    PreparedCommitReturn {
        recipient_script: fixture.holder.script_pubkey.clone(),
        amount: coins.iter().map(|coin| coin.value).sum::<u64>() - fee,
        holder: prepared.holder,
        content: prepared.content,
        coins,
        fee,
    }
}

/// What two commits of one text paid, taken back by the output's own key, is
/// another signer's transaction byte for byte, and no larger than the
/// estimate its fee is priced at.
#[test]
fn a_commit_taken_back_is_the_transaction_another_signer_makes() {
    let fixture = fixture();
    for vector in &fixture.vectors {
        let returning = returning(&fixture, vector);
        let signed = returning.sign(Chain::Bitcoin, &fixture.key).unwrap();
        let raw = signed.payload.raw_hex().unwrap();
        assert_eq!(raw, vector["returned"].as_str().unwrap());
        assert_eq!(
            signed.transaction_hash.as_deref(),
            vector["return_txid"].as_str()
        );
        let sent: Transaction = bitcoin::consensus::encode::deserialize_hex(raw).unwrap();
        let estimate = crate::send::bitcoin::estimate_vsize(
            returning
                .coins
                .iter()
                .map(|coin| coin.script_pubkey.as_slice()),
            [returning.recipient_script.len()],
        )
        .unwrap();
        assert!((sent.vsize() as u64..=sent.vsize() as u64 + 1).contains(&estimate));
    }
}

/// Coins of another text's commit, one spent twice, one too small to be a
/// commit's, amounts that do not add up, another key and another network are
/// not signed for.
#[test]
fn a_return_of_other_coins_is_refused() {
    let fixture = fixture();
    let refused = |edit: fn(&mut PreparedCommitReturn)| {
        let mut altered = returning(&fixture, &fixture.vectors[0]);
        edit(&mut altered);
        assert!(altered.validate(Chain::Bitcoin).is_err());
        assert!(altered.sign(Chain::Bitcoin, &fixture.key).is_err());
    };
    refused(|p| p.content = transfer_content("ordi", "101"));
    refused(|p| p.coins[1] = p.coins[0].clone());
    refused(|p| p.coins.clear());
    refused(|p| {
        p.amount -= p.coins[1].value - POSTAGE;
        p.coins[1].value = POSTAGE;
    });
    refused(|p| p.amount += 1);
    refused(|p| p.fee += 1);
    refused(|p| p.amount = u64::MAX);
    refused(|p| p.holder.script_pubkey[2..].fill(0xff));
    let returning = returning(&fixture, &fixture.vectors[0]);
    assert!(returning.validate(Chain::Litecoin).is_err());
    assert!(returning.sign(Chain::Bitcoin, &[7u8; 32]).is_err());
}

/// The text is one push, which no longer one than the network's limit fits.
#[test]
fn a_text_longer_than_a_push_is_refused() {
    let fixture = fixture();
    let holder = &fixture.holder.script_pubkey;
    assert!(commit_output(holder, &"a".repeat(520)).is_ok());
    assert!(commit_output(holder, &"a".repeat(521)).is_err());
}

/// Only a native witness coin keeps the commit's id free of its signature.
#[test]
fn a_commit_spends_native_witness_coins_only() {
    let kinds = [
        ([vec![0x51, 0x20], vec![7; 32]].concat(), true),
        ([vec![0x00, 0x14], vec![7; 20]].concat(), true),
        ([vec![0xa9, 0x14], vec![7; 20], vec![0x87]].concat(), false),
        (
            [vec![0x76, 0xa9, 0x14], vec![7; 20], vec![0x88, 0xac]].concat(),
            false,
        ),
    ];
    for (script, funds) in kinds {
        assert_eq!(funds_a_commit(&script), funds, "{}", hex::encode(script));
    }
}
