//! Offline signing against the official wallet's own files: what each side
//! reads, signs and takes back, and what each refuses.

use super::*;
use crate::derivation::monero::view_keys;
use crate::send::monero_files::write_outputs;
use crate::send::monero_local::MoneroPayment;

fn fixture() -> serde_json::Value {
    serde_json::from_str(include_str!("../../../tests/fixtures/monero-offline.json")).unwrap()
}

fn text(value: &serde_json::Value) -> &str {
    value.as_str().unwrap()
}

fn bytes(value: &serde_json::Value) -> Vec<u8> {
    hex::decode(text(value)).unwrap()
}

/// The fixture wallet's view keys and private spend key.
fn keys(fixture: &serde_json::Value) -> (ViewKeys, DalekScalar) {
    let view = view_keys(
        Chain::Monero,
        text(&fixture["address"]),
        text(&fixture["private_view_key"]),
    )
    .unwrap();
    let spend = key(text(&fixture["private_spend_key"])).unwrap();
    (view, DalekScalar::from_canonical_bytes(spend).unwrap())
}

/// Another wallet's, which none of these files are for.
fn other_keys() -> ViewKeys {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/monero-proofs.json")).unwrap();
    view_keys(
        Chain::Monero,
        text(&fixture["b"]["address"]),
        text(&fixture["b"]["private_view_key"]),
    )
    .unwrap()
}

fn refusal<T>(result: Result<T, SendError>) -> String {
    match result {
        Ok(_) => panic!("accepted"),
        Err(error) => error.to_string(),
    }
}

/// The transaction Spectra's view-only wallet built, the wallet it was built
/// from and the key both are stored under.
fn built(
    fixture: &serde_json::Value,
    keys: &ViewKeys,
) -> (PreparedMoneroTransaction, LocalWallet, Vec<u8>) {
    let stored = &fixture["spectra"];
    let view = keys.scalar().unwrap();
    let cache_key =
        crate::service::monero_cache_key(text(&stored["wallet_id"]), view.as_bytes()).to_vec();
    let cache =
        crate::secrets::seed_envelope::decrypt(text(&stored["cache"]).as_bytes(), &cache_key)
            .unwrap();
    (
        serde_json::from_value(stored["prepared"].clone()).unwrap(),
        serde_json::from_str(&cache).unwrap(),
        cache_key,
    )
}

#[test]
fn key_images_are_the_official_wallet_s() {
    let fixture = fixture();
    let (view, spend) = keys(&fixture);
    let signer = Signer {
        view: &view,
        spend: &spend,
    };
    let file = bytes(&fixture["official"]["outputs"]);
    let images = signer.key_images(&file).unwrap();
    assert_eq!(images.account, Account::of(&view.address));
    let official: Vec<_> = fixture["official"]["key_images"]
        .as_array()
        .unwrap()
        .iter()
        .map(|image| key(text(image)).unwrap())
        .collect();
    let ours: Vec<_> = images.images.iter().map(|(image, _)| *image).collect();
    assert_eq!(ours, official);
    // Each is signed for the output it belongs to.
    let scan = view.scalar().unwrap();
    let (account, exported) = read_outputs(&file, &scan).unwrap();
    for (output, (image, signature)) in std::iter::zip(&exported.outputs, &images.images) {
        assert!(proof::key_image_signed(&output.key, image, signature));
    }
    // An output of another wallet's, or a file that names another account.
    let mut foreign = exported.clone();
    foreign.outputs[1].address += 1;
    let file = write_outputs(account, &foreign, &scan);
    assert!(refusal(signer.key_images(&file)).contains("an output of another wallet"));
    let file = write_outputs(Account::of(&other_keys().address), &exported, &scan);
    assert!(refusal(signer.key_images(&file)).contains("belong to another wallet"));
}

#[test]
fn an_official_transaction_is_reviewed_and_signed_as_the_official_wallet_does() {
    let fixture = fixture();
    let (view, spend) = keys(&fixture);
    let signer = Signer {
        view: &view,
        spend: &spend,
    };
    let scan = view.scalar().unwrap();
    for official in fixture["official"]["transactions"].as_array().unwrap() {
        let set = UnsignedSet::read(&bytes(&official["unsigned"]), &scan).unwrap();
        let review = OfflineTransaction::of(&view, &set.transactions[0]).unwrap();
        let mut paid: Vec<_> = review
            .payments
            .iter()
            .map(|(address, amount)| (address.to_string(), *amount))
            .collect();
        let mut described: Vec<_> = official["payments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|payment| (text(&payment[0]).to_string(), payment[1].as_u64().unwrap()))
            .collect();
        paid.sort_unstable();
        described.sort_unstable();
        assert_eq!(paid, described);
        assert_eq!(review.fee, official["fee"].as_u64().unwrap());
        assert_eq!(review.change, official["change"].as_u64().unwrap());
        assert_eq!(review.account, 0);

        let theirs = SignedSet::read(&bytes(&official["signed"]), &scan).unwrap();
        let (ours, secrets) = signer.sign(set).unwrap();
        let ([ours_tx], [theirs_tx], [secret]) = (
            ours.transactions.as_slice(),
            theirs.transactions.as_slice(),
            secrets.as_slice(),
        ) else {
            panic!("one transaction each");
        };
        assert_eq!(ours.key_images, theirs.key_images);
        assert_eq!(ours_tx.key_images, theirs_tx.key_images);
        assert_eq!(ours_tx.fee, theirs_tx.fee);
        assert_eq!(
            ours_tx.transaction.prefix().inputs,
            theirs_tx.transaction.prefix().inputs
        );
        assert_eq!(
            ours_tx.transaction.prefix().outputs.len(),
            theirs_tx.transaction.prefix().outputs.len()
        );
        assert_eq!(secret.hash, hex::encode(ours_tx.transaction.hash()));
        assert_eq!(secret.tx_key.len(), text(&official["tx_key"]).len());
        // The transaction key proves each payment, as the official one does.
        for (transaction, tx_key) in [
            (&ours_tx.transaction, secret.tx_key.as_str()),
            (&theirs_tx.transaction, text(&official["tx_key"])),
        ] {
            let tx_keys: Vec<Key> = tx_key
                .as_bytes()
                .chunks(64)
                .map(|part| key(std::str::from_utf8(part).unwrap()).unwrap())
                .collect();
            for (address, amount) in &review.payments {
                let received =
                    proof::received_with_tx_key(transaction, &tx_keys[0], &tx_keys[1..], address)
                        .unwrap();
                assert_eq!(received, [*amount], "{address}");
            }
        }
        // What comes back is named with its key image, by both. Where nothing
        // does, the second output a transaction needs holds nothing: ours is
        // the wallet's own, the official wallet's a random address's.
        assert_eq!(theirs.returned.len(), usize::from(review.change > 0));
        assert_eq!(ours.returned.len(), 1);
        for (set, transaction) in [(&ours, ours_tx), (&theirs, theirs_tx)] {
            for (key, image) in &set.returned {
                assert!(proof::valid_key_image(image));
                assert!(
                    transaction
                        .transaction
                        .prefix()
                        .outputs
                        .iter()
                        .any(|output| output.key.to_bytes() == *key)
                );
            }
        }
    }
}

/// A file with the view key's seal can still ask for something else than it
/// shows, or for what Spectra does not make.
#[test]
fn an_unsigned_transaction_is_refused_unless_it_says_what_it_does() {
    let fixture = fixture();
    let (view, _) = keys(&fixture);
    let scan = view.scalar().unwrap();
    let transactions = [0, 1].map(|number: usize| {
        let file = bytes(&fixture["official"]["transactions"][number]["unsigned"]);
        let transaction = UnsignedSet::read(&file, &scan)
            .unwrap()
            .transactions
            .remove(0);
        assert!(OfflineTransaction::of(&view, &transaction).is_ok());
        transaction
    });
    let refused = |number: usize, change: &dyn Fn(&mut Construction)| {
        let mut changed = transactions[number].clone();
        change(&mut changed);
        refusal(OfflineTransaction::of(&view, &changed))
    };
    let stranger = Account::of(&other_keys().address);

    for change in [
        (&|tx: &mut Construction| tx.unlock_time = 1) as &dyn Fn(&mut Construction),
        &|tx| tx.flags = 0b01,
        &|tx| tx.range_proof = 0,
        &|tx| tx.bulletproof = 3,
    ] {
        assert!(refused(0, change).contains("of a kind Spectra does not sign"));
    }
    // What it pays is not what it shows.
    for change in [
        (&|tx: &mut Construction| tx.payments[0].amount += 1) as &dyn Fn(&mut Construction),
        &|tx| tx.payments[0].account = stranger,
        &|tx| tx.outputs[0].account = stranger,
        &|tx| tx.payments.clear(),
        &|tx| {
            tx.payments.pop();
        },
        &|tx| tx.change.amount += 1,
        // More than it spends, and with nothing left for a fee.
        &|tx| {
            let more = 10u64.pow(13);
            let paid = tx.payments[0].clone();
            tx.payments[0].amount += more;
            let output = tx
                .outputs
                .iter_mut()
                .find(|output| output.account == paid.account && output.amount == paid.amount);
            output.unwrap().amount += more;
        },
        &|tx| {
            tx.sources.push(tx.sources[0].clone());
        },
        &|tx| tx.sources.clear(),
    ] {
        assert!(refused(0, change).contains("does not state its own amounts"));
    }
    // Its change goes elsewhere, the outputs agreeing.
    let change = |tx: &mut Construction| {
        let old = tx.change.clone();
        tx.change.account = stranger;
        let output = tx
            .outputs
            .iter_mut()
            .find(|output| output.account == old.account);
        output.unwrap().account = stranger;
    };
    assert!(refused(0, &change).contains("does not return its change to this wallet"));
    // What it spends is not the wallet's, or not in the ring it shows.
    assert!(refused(0, &|tx| tx.sources[0].tx_key = stranger.view).contains("another wallet"));
    assert!(refused(0, &|tx| tx.account = 1).contains("another wallet"));
    for change in [
        (&|tx: &mut Construction| tx.sources[0].amount += 1) as &dyn Fn(&mut Construction),
        &|tx| tx.sources[0].mask = [0; 32],
        &|tx| tx.sources[0].mask = [0xff; 32],
        &|tx| tx.sources[0].ringct = false,
        &|tx| tx.sources[0].real = 16,
        &|tx| tx.sources[0].ring.swap(0, 1),
        &|tx| {
            // A member the output is not hidden among.
            let source = &mut tx.sources[0];
            let decoy = usize::from(source.real == 0);
            source.ring.remove(decoy);
        },
        &|tx| {
            // One member twice, which hides the output among fewer.
            let source = &mut tx.sources[0];
            let decoy = if source.real > 1 { 0 } else { 14 };
            source.ring[decoy + 1].0 = source.ring[decoy].0;
        },
    ] {
        assert!(refused(0, change).contains("ring"));
    }
    // An integrated address's payment ID, and data no send carries.
    let unread = "names a recipient that cannot be read";
    assert!(refused(1, &|tx| tx.extra.clear()).contains(unread));
    assert!(refused(1, &|tx| tx.payments[0].integrated = false).contains(unread));
    let data = "carries data Spectra does not sign";
    // An unencrypted payment ID, a second nonce, and a field cut short.
    assert!(
        refused(0, &|tx| {
            tx.extra = [[2, 33, 0].as_slice(), &[7; 32]].concat();
        })
        .contains(data)
    );
    let nonce = [[2, 9, 1].as_slice(), &[7; 8]].concat();
    assert!(refused(1, &|tx| tx.extra = [nonce.clone(), nonce.clone()].concat()).contains(data));
    assert!(refused(1, &|tx| tx.extra = nonce[..6].to_vec()).contains(data));
    // The whole of it, under another wallet's view key.
    assert!(
        UnsignedSet::read(
            &bytes(&fixture["official"]["transactions"][0]["unsigned"]),
            &other_keys().scalar().unwrap()
        )
        .is_err()
    );
}

/// A view-only wallet that has none of its outputs' key images is given all
/// of them; one that says it knows those it spends needs none.
#[test]
fn a_set_that_starts_past_the_first_output_needs_known_key_images() {
    let fixture = fixture();
    let (view, spend) = keys(&fixture);
    let signer = Signer {
        view: &view,
        spend: &spend,
    };
    let scan = view.scalar().unwrap();
    let file = bytes(&fixture["official"]["transactions"][0]["unsigned"]);
    let mut set = UnsignedSet::read(&file, &scan).unwrap();
    assert_eq!(signer.known_images(&set).unwrap().len(), 2);
    let spent = set.transactions[0].selected[0];
    // It lists nothing from past all it spends: those are known.
    set.outputs.offset = spent + 1;
    set.outputs.outputs.clear();
    assert!(signer.known_images(&set).unwrap().is_empty());
    // It lists one it spends as unknown, or leaves it out.
    let mut set = UnsignedSet::read(&file, &scan).unwrap();
    set.outputs.offset = 1;
    set.outputs.outputs.remove(0);
    set.transactions[0].selected = vec![1];
    set.outputs.outputs[0].flags &= !ExportedOutput::KEY_IMAGE_KNOWN;
    assert!(refusal(signer.known_images(&set)).contains("key images first"));
    set.outputs.outputs[0].flags |= ExportedOutput::KEY_IMAGE_KNOWN;
    assert!(signer.known_images(&set).unwrap().is_empty());
    set.outputs.outputs.clear();
    assert!(refusal(signer.known_images(&set)).contains("key images first"));
}

/// The unsigned file is what the official wallet was given for this plan,
/// and its answer is taken back.
#[test]
fn a_view_only_send_goes_out_unsigned_and_comes_back_signed() {
    let fixture = fixture();
    let (view, _) = keys(&fixture);
    let scan = view.scalar().unwrap();
    let (prepared, wallet, cache_key) = built(&fixture, &view);
    let stored = &fixture["spectra"];
    let set = prepared.unsigned(&wallet, &view, &cache_key).unwrap();
    assert_eq!(
        set,
        UnsignedSet::read(&bytes(&stored["unsigned"]), &scan).unwrap()
    );
    let review = OfflineTransaction::of(&view, &set.transactions[0]).unwrap();
    assert_eq!(review.fee, prepared.fee);
    assert_eq!(review.payments.len(), prepared.payments.len());

    let signed = || SignedSet::read(&bytes(&stored["signed"]), &scan).unwrap();
    let accept = |set| prepared.accept(Chain::Monero, &view, &cache_key, set);
    let accepted = accept(signed()).unwrap();
    assert_eq!(accepted.raw, text(&stored["raw"]));
    assert_eq!(accepted.hash, text(&stored["txid"]));
    assert_eq!(accepted.returned.len(), 1, "the change");

    // Nothing to spend any more.
    let mut spent = wallet.clone();
    for output in &mut spent.outputs {
        output.spent = true;
    }
    assert!(prepared.unsigned(&spent, &view, &cache_key).is_err());

    // Another transaction: of these outputs with other rings, of another
    // fee, of other payments, none at all, or two.
    let another = "signs another transaction";
    let official = SignedSet::read(
        &bytes(&fixture["official"]["transactions"][0]["signed"]),
        &scan,
    )
    .unwrap();
    assert!(refusal(accept(official)).contains(another));
    let mut none = signed();
    none.transactions.clear();
    assert!(refusal(accept(none)).contains(another));
    let mut two = signed();
    two.transactions.push(two.transactions[0].clone());
    assert!(refusal(accept(two)).contains(another));
    for change in [
        (&|tx: &mut PreparedMoneroTransaction| tx.fee -= 1)
            as &dyn Fn(&mut PreparedMoneroTransaction),
        &|tx| tx.payments[0].amount += 1,
        &|tx| {
            tx.payments.push(MoneroPayment {
                address: tx.payments[0].address.clone(),
                amount: 1,
            });
        },
    ] {
        let mut changed = prepared.clone();
        change(&mut changed);
        assert!(
            changed
                .accept(Chain::Monero, &view, &cache_key, signed())
                .is_err()
        );
    }
    // Key images of outputs it does not have are left out.
    let mut more = signed();
    let image = more.returned[0].1;
    more.returned.push(([7; 32], image));
    more.returned.push((more.returned[0].0, [0; 32]));
    assert_eq!(accept(more).unwrap().returned, accepted.returned);
}

/// A signer that changes what was reviewed, as far as a view key shows it.
#[test]
fn a_signed_transaction_is_refused_unless_whole_and_with_its_change() {
    let fixture = fixture();
    let (view, spend) = keys(&fixture);
    let scan = view.scalar().unwrap();
    let signer = Signer {
        view: &view,
        spend: &spend,
    };
    let (prepared, wallet, cache_key) = built(&fixture, &view);
    let accept = |set| prepared.accept(Chain::Monero, &view, &cache_key, set);
    let unsigned = || prepared.unsigned(&wallet, &view, &cache_key).unwrap();
    accept(signer.sign(unsigned()).unwrap().0).unwrap();

    // More to a recipient, less change: the same outputs, rings and fee.
    let mut kept = unsigned();
    let transaction = &mut kept.transactions[0];
    let (paid, change) = (transaction.payments[0].clone(), transaction.change.clone());
    for output in &mut transaction.outputs {
        if output.account == paid.account && output.amount == paid.amount {
            output.amount += 1;
        } else if output.account == change.account {
            output.amount -= 1;
        }
    }
    transaction.payments[0].amount += 1;
    transaction.change.amount -= 1;
    let (kept, _) = signer.sign(kept).unwrap();
    assert!(refusal(accept(kept)).contains("does not return the change"));

    // A signature, a range proof, or a commitment changed on the way.
    let signed = || SignedSet::read(&bytes(&fixture["spectra"]["signed"]), &scan).unwrap();
    let raw = bytes(&fixture["spectra"]["raw"]);
    let prunable = {
        let Transaction::V2 {
            proofs: Some(proofs),
            ..
        } = &signed().transactions[0].transaction
        else {
            panic!("RingCT");
        };
        proofs
            .prunable
            .serialize(RctType::ClsagBulletproofPlus)
            .len()
    };
    // The range proof's first point, a CLSAG's scalar and the last
    // pseudo-output, each by the first bit that still leaves one.
    let start = raw.len() - prunable;
    for at in [start + 2, raw.len() - 200, raw.len() - 20] {
        let transaction = (0..8).find_map(|bit| {
            let mut raw = raw.clone();
            raw[at] ^= 1 << bit;
            Transaction::read(&mut raw.as_slice()).ok()
        });
        let mut set = signed();
        set.transactions[0].transaction = transaction.unwrap();
        assert!(refusal(accept(set)).contains("not validly signed"), "{at}");
    }
}
