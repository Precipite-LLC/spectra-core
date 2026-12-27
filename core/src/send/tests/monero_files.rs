//! monero-wallet-cli's offline files: read as the official wallet writes
//! them, written so that it reads them, and refused when they are another
//! kind, another wallet's or changed.

use super::*;
use crate::send::monero_proof::{Signature, key_image_signed};

fn official() -> serde_json::Value {
    serde_json::from_str(include_str!("../../../tests/fixtures/monero-proofs.json")).unwrap()
}

fn text(value: &serde_json::Value) -> &str {
    value.as_str().unwrap()
}

fn key(value: &serde_json::Value) -> Key {
    hex::decode(text(value)).unwrap().try_into().unwrap()
}

fn view(wallet: &serde_json::Value) -> Scalar {
    Scalar::from_canonical_bytes(key(&wallet["private_view_key"])).unwrap()
}

fn account(wallet: &serde_json::Value) -> Account {
    Account::of(
        &monero_wallet::address::MoneroAddress::from_str_with_unchecked_network(text(
            &wallet["address"],
        ))
        .unwrap(),
    )
}

#[test]
fn the_official_key_image_file_opens_with_the_view_key() {
    let fixture = official();
    let images = &fixture["key_images"];
    let file = hex::decode(text(&images["file"])).unwrap();
    let view = view(&fixture["b"]);
    let read = read_key_images(&file, &view).unwrap();
    assert_eq!(read.account, account(&fixture["b"]));
    assert_eq!(u64::from(read.offset), images["offset"].as_u64().unwrap());
    let signed = images["signed"].as_array().unwrap();
    assert_eq!(read.images.len(), signed.len());
    for ((image, sig), (official, output)) in read
        .images
        .iter()
        .zip(signed.iter().zip(images["output_keys"].as_array().unwrap()))
    {
        assert_eq!(hex::encode(image), text(&official["key_image"]));
        // Each export signs afresh: the file's signature and wallet-rpc's
        // both hold for the output.
        let rpc: Signature = hex::decode(text(&official["signature"]))
            .unwrap()
            .try_into()
            .unwrap();
        assert!(key_image_signed(&key(output), image, sig));
        assert!(key_image_signed(&key(output), image, &rpc));
    }
    // Written again it reads the same.
    let again = read_key_images(&write_key_images(&read, &view), &view).unwrap();
    assert_eq!(again.account, read.account);
    assert_eq!(again.offset, read.offset);
    assert_eq!(again.images, read.images);
}

#[test]
fn a_file_is_refused_unless_whole_and_for_this_wallet() {
    let fixture = official();
    let file = hex::decode(text(&fixture["key_images"]["file"])).unwrap();
    let view = view(&fixture["b"]);
    let refused = |file: &[u8], view: &Scalar| read_key_images(file, view).err().unwrap();
    assert!(
        refused(&file, &(view + Scalar::ONE))
            .to_string()
            .contains("not written for this wallet")
    );
    let mut changed = file.clone();
    let last = changed.len() - 70;
    changed[last] ^= 1;
    refused(&changed, &view);
    for cut in [
        0,
        10,
        MoneroFile::KeyImages.magic().len() + 8,
        file.len() - 1,
    ] {
        refused(&file[..cut], &view);
    }
    // A key image file is not any of the others.
    assert!(read_outputs(&file, &view).is_err());
    assert!(UnsignedSet::read(&file, &view).is_err());
    assert!(SignedSet::read(&file, &view).is_err());
}

/// Everything the official wallet writes is read, and written back byte for
/// byte under a new IV; a signed file leaves out the transaction key the
/// view-only wallet has no use for.
#[test]
fn the_official_offline_files_are_read_and_written_whole() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/monero-offline.json")).unwrap();
    let view = view(&fixture);
    let account = account(&fixture);
    let bytes = |value: &serde_json::Value| hex::decode(text(value)).unwrap();
    let same = |kind: MoneroFile, official: &[u8], ours: &[u8]| {
        assert_ne!(official, ours, "each file has an IV of its own");
        assert_eq!(
            kind.open(official, &view).unwrap(),
            kind.open(ours, &view).unwrap()
        );
    };

    let official = bytes(&fixture["official"]["outputs"]);
    let (wrote, outputs) = read_outputs(&official, &view).unwrap();
    assert_eq!(wrote, account);
    assert_eq!(
        (outputs.offset, outputs.total, outputs.outputs.len()),
        (0, 2, 2)
    );
    let ours = write_outputs(account, &outputs, &view);
    same(MoneroFile::Outputs, &official, &ours);

    for transaction in fixture["official"]["transactions"].as_array().unwrap() {
        let official = bytes(&transaction["unsigned"]);
        let set = UnsignedSet::read(&official, &view).unwrap();
        same(MoneroFile::Unsigned, &official, &set.write(&view));
        // The outputs come with the transaction as `export_outputs` lists
        // them.
        assert_eq!(set.outputs.outputs.len(), outputs.outputs.len());

        let signed = SignedSet::read(&bytes(&transaction["signed"]), &view).unwrap();
        assert_eq!(
            hex::encode(signed.transactions[0].transaction.serialize()),
            text(&transaction["raw"])
        );
        assert_eq!(
            signed.transactions[0].fee,
            transaction["fee"].as_u64().unwrap()
        );
        assert_eq!(
            signed.transactions[0].construction.payments,
            set.transactions[0].payments
        );
        assert_eq!(
            SignedSet::read(&signed.write(&view), &view).unwrap(),
            signed
        );
    }

    // A byte too many, and one too few, inside a file that is otherwise the
    // wallet's own.
    let plain = MoneroFile::Unsigned
        .open(&bytes(&fixture["spectra"]["unsigned"]), &view)
        .unwrap();
    let longer = [plain.as_slice(), &[0]].concat();
    for damaged in [&longer[..], &plain[..plain.len() - 1], &[]] {
        assert!(UnsignedSet::read(&MoneroFile::Unsigned.seal(damaged, &view), &view).is_err());
    }
}
