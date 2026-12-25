//! One resource is one key, however it was spelled, and a second signed
//! artifact claiming it is refused when it is stored.

use super::*;
use crate::api::utxo::UtxoInput;
use crate::send::account_utxo::{AccountProtocol, PreparedAccountTransfer};
use crate::send::payload::PreparedSubmission;
use crate::send::stages::{
    PreparedAccountUtxoTransaction, SendArtifact, SendArtifactReview, SendStage, UtxoSendSource,
};
use crate::wallet_db::{
    WalletDatabase, history_fetch_all, send_begin_submission, send_discard,
    send_discard_unreadable, send_exists, send_held_sequences, send_list, send_load,
    send_reservation_holders, send_save, sends_prune, sends_unreadable,
};

const TXID: &str = "00ab11cd22ef33aa44bb55cc66dd77ee88ff99aabbccddeeff00112233445566";

/// The one reviewed input, its txid spelled as an indexer might.
fn spending(txid: &str) -> Vec<UtxoPreparedInput> {
    let script = vec![0x76, 0xa9, 0x14];
    vec![UtxoPreparedInput {
        source: UtxoSendSource {
            address: "source".into(),
            derivation_path: None,
            script_pubkey: script.clone(),
        },
        utxo: UtxoInput::fixture(txid, 3, 50_000, script),
        height: None,
    }]
}

/// The address on `chain` each fixture sends from and pays.
fn address(chain: Chain) -> &'static str {
    match chain {
        Chain::Bitcoin => "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq",
        Chain::Dogecoin => "DG1KhhBKpsyWXTakHNezaDQ34focsXjN1i",
        Chain::Litecoin => "ltc1qw508d6qejxtdg4y5r3zarvary0c5xw7kgmn4n9",
        Chain::Peercoin => "PDFtxCFhnxaZk8JBYxazZvRdLr2GdVrLzm",
        _ => unreachable!("no fixture address on {chain}"),
    }
}

/// The script paying [`address`] on `chain`.
fn script(chain: Chain) -> Vec<u8> {
    crate::derivation::utxo_address::parse_utxo_address(chain, address(chain))
        .unwrap()
        .script_pubkey()
}

/// A signed artifact of `prepared`, which pays 40,000 units to
/// [`address`] for a fee of 10,000.
fn signed(id: &str, chain: Chain, prepared: PreparedPayload) -> StoredSend {
    let payload = format!("signed {id}");
    let sender = address(chain);
    let amount = crate::amount::decimal::from_units(40_000, u32::from(chain.native_decimals()));
    let mut stored = StoredSend {
        view: SendArtifact {
            id: id.into(),
            revision: 0,
            stage: SendStage::Signed,
            wallet_id: "wallet".into(),
            chain_id: chain,
            sender: sender.into(),
            recipient: sender.into(),
            amount: amount.clone(),
            asset: chain.coin_symbol().into(),
            symbol: chain.coin_symbol().into(),
            staking: None,
            operation: None,
            created_at: 1.0,
            review_digest: String::new(),
            review: SendArtifactReview {
                network_fee: Some(crate::send::stages::NetworkFee::of_units(
                    chain,
                    10_000,
                    crate::send::stages::FeeBound::Exact,
                )),
                ..SendArtifactReview::default()
            },
            prepared_fields: crate::send::prepared_fields::prepared_fields(&prepared).unwrap(),
            signing_payload_hex: String::new(),
            signed_payload: Some(payload.clone()),
            transaction_hash: None,
            attempts: vec![],
            selected_endpoints: vec![],
            memo: None,
            additional_payments: Vec::new(),
        },
        request: crate::send::SendExecutionRequest {
            chain_id: chain,
            wallet_id: "wallet".into(),
            to_address: sender.into(),
            amount_str: amount,
            contract_address: None,
            token_standard: None,
            token_decimals: None,
            fee_rate_svb: None,
            fee_sat: None,
            gas_budget: None,
            fee_amount: None,
            evm_overrides: None,
            memo: None,
            coins: Vec::new(),
            additional_payments: Vec::new(),
            fee_priority: None,
            expires_at: None,
        },
        prepared,
        submission: Some(PreparedSubmission {
            payload: crate::send::payload::SignedPayload::Hex(payload),
            transaction_hash: None,
            nonce: None,
        }),
        substrate_verified_through: None,
        icp_staking_receipts: vec![],
    };
    stored.view.review_digest = stored.digest().unwrap();
    stored
}

fn keys(stored: &StoredSend) -> Vec<String> {
    stored
        .reservations()
        .unwrap()
        .iter()
        .map(|reservation| reservation.key(stored.view.chain_id))
        .collect()
}

/// An account transfer (the Bitcoin family's), a Litecoin and a Peercoin
/// transaction each spending one outpoint, spelled in lowercase by one
/// indexer and uppercase by another: the second is refused, not signed twice.
#[test]
fn one_outpoint_in_either_case_is_reserved_once_on_every_utxo_protocol() {
    let account = |chain, inputs| {
        PreparedPayload::AccountTransfer(PreparedAccountTransfer {
            inputs,
            outputs: vec![(script(chain), 40_000)],
            fee: 10_000,
            protocol: AccountProtocol::Bitcoin,
            silent_payments: Vec::new(),
        })
    };
    let utxo = |chain, inputs| PreparedAccountUtxoTransaction {
        inputs,
        amount: 40_000,
        fee: 10_000,
        recipient_script: script(chain),
    };
    let protocols: [(
        Chain,
        &dyn Fn(Chain, Vec<UtxoPreparedInput>) -> PreparedPayload,
    ); 4] = [
        (Chain::Bitcoin, &account),
        (Chain::Dogecoin, &account),
        (Chain::Litecoin, &|chain, inputs| {
            PreparedPayload::Litecoin(utxo(chain, inputs))
        }),
        (Chain::Peercoin, &|chain, inputs| {
            PreparedPayload::Peercoin(utxo(chain, inputs))
        }),
    ];
    for (chain, payload) in protocols {
        let db = WalletDatabase::new(":memory:");
        let first = signed("first", chain, payload(chain, spending(TXID)));
        let second = signed(
            "second",
            chain,
            payload(chain, spending(&TXID.to_ascii_uppercase())),
        );
        assert_eq!(keys(&first), keys(&second), "{chain}");
        assert_eq!(
            keys(&first),
            vec![format!("{}:outpoint:{TXID}:3", chain.str_id())]
        );
        send_save(&db, &first, &first.reservations().unwrap()).unwrap();
        assert!(
            send_save(&db, &second, &second.reservations().unwrap()).is_err(),
            "{chain}"
        );
        assert!(!send_exists(&db, "second").unwrap(), "{chain}");
    }

    // A Litecoin peg-in spends transparent outputs too: the same outpoint
    // as a payment's is the same key.
    let pegin = signed(
        "pegin",
        Chain::Litecoin,
        PreparedPayload::LitecoinPegIn(crate::send::litecoin_mweb::prepared::PreparedPegIn {
            inputs: spending(&TXID.to_ascii_uppercase()),
            recipient: address(Chain::Litecoin).into(),
            amount: 40_000,
            mweb_fee: 2_100,
            canonical_fee: 500,
        }),
    );
    let payment = signed(
        "payment",
        Chain::Litecoin,
        PreparedPayload::Litecoin(utxo(Chain::Litecoin, spending(TXID))),
    );
    assert_eq!(keys(&pegin), keys(&payment));

    // One txid on two networks is two outputs.
    let bitcoin = signed(
        "bitcoin",
        Chain::Bitcoin,
        account(Chain::Bitcoin, spending(TXID)),
    );
    assert_ne!(keys(&bitcoin), keys(&payment));
}

/// An account's sequence is keyed on its sender as the chain normalizes it,
/// on EVM as on every other chain: a checksummed and a lowercase spelling of
/// one sender hold one nonce.
#[test]
fn an_account_sequence_is_keyed_on_the_normalized_sender() {
    let sender = "0x52908400098527886E0F7030069857D2E4169EE7";
    let reservation = |sender: &str| Reservation::AccountSequence {
        sender: sender.into(),
        sequence: 7,
    };
    assert_eq!(
        reservation(sender).key(Chain::Ethereum),
        reservation(&sender.to_ascii_lowercase()).key(Chain::Ethereum)
    );
    assert_eq!(
        reservation(sender).key(Chain::Ethereum),
        format!("ethereum:sequence:{}:7", sender.to_ascii_lowercase())
    );
    // Stellar's account ids are uppercase; a lowercase spelling is the same.
    let stellar = "GBRPYHIL2CI3FNQ4BXLFMNDLFJUNPU2HY3ZMFSHONUCEOASW7QC7OX2H";
    assert_eq!(
        reservation(stellar).key(Chain::Stellar),
        reservation(&stellar.to_ascii_lowercase()).key(Chain::Stellar)
    );
}

/// A signed Bitcoin send of the outpoint `TXID:3`.
fn bitcoin(id: &str) -> StoredSend {
    signed(
        id,
        Chain::Bitcoin,
        PreparedPayload::AccountTransfer(PreparedAccountTransfer {
            inputs: spending(TXID),
            outputs: vec![(script(Chain::Bitcoin), 40_000)],
            fee: 10_000,
            protocol: AccountProtocol::Bitcoin,
            silent_payments: Vec::new(),
        }),
    )
}

fn execute(db: &WalletDatabase, sql: &str) {
    db.with_connection(|conn| {
        conn.execute_batch(sql).unwrap();
        Ok::<_, crate::wallet_db::error::DbError>(())
    })
    .unwrap();
}

/// The row of the wallet every fixture is of.
const WALLET: &str = "INSERT INTO wallets(id, name, sort_index, payload, updated_at)
    VALUES ('wallet', 'W', 0, '{}', 0)";

/// `stored` as its first submission saves it, at one second past the epoch,
/// and the pending record saved with it.
fn submission(
    stored: &StoredSend,
) -> (
    StoredSend,
    crate::store::persistence_models::TransactionRecord,
) {
    let mut submitting = stored.clone();
    submitting.view.revision += 1;
    submitting
        .view
        .attempts
        .push(crate::send::stages::BroadcastAttempt {
            endpoint: "https://node".into(),
            attempted_at: 1.0,
            outcome: crate::send::stages::SubmissionOutcome::Uncertain,
            transaction_hash: None,
            detail: String::new(),
        });
    let record = serde_json::from_value(serde_json::json!({
        "id": stored.view.id, "walletId": "wallet", "walletName": "W", "kind": "send",
        "chainId": "bitcoin", "symbol": "BTC", "assetDisplayName": "Bitcoin",
        "status": "pending", "amount": "1", "address": "recipient", "createdAtUnix": 1.0,
    }))
    .unwrap();
    (submitting, record)
}

/// A broadcast stores its attempts over the revision it read before it sends
/// anything, and a discard deletes only the revision it read: whichever
/// commits first, the other is refused, in another process too. A send that
/// was submitted is deleted only on proof that it cannot land.
#[test]
fn a_discard_and_a_submission_of_one_send_exclude_each_other() {
    let db = WalletDatabase::new(":memory:");
    execute(&db, WALLET);
    let first = bitcoin("first");
    let reservations = first.reservations().unwrap();
    let held = keys(&first);
    let holders = || send_reservation_holders(&db, &held).unwrap();
    let (submitting, record) = submission(&first);

    send_save(&db, &first, &reservations).unwrap();
    send_discard(&db, "first", 0, false).unwrap();
    assert!(!send_exists(&db, "first").unwrap());
    assert!(holders().is_empty());
    let refused = send_begin_submission(&db, &submitting, &record).unwrap_err();
    assert!(
        refused.to_string().contains("changed concurrently"),
        "{refused}"
    );
    assert!(history_fetch_all(&db).unwrap().is_empty());

    send_save(&db, &first, &reservations).unwrap();
    send_begin_submission(&db, &submitting, &record).unwrap();
    for revision in [0, 1] {
        assert!(send_discard(&db, "first", revision, false).is_err());
    }
    assert_eq!(holders().get(&held[0]).unwrap(), "first");
    assert_eq!(history_fetch_all(&db).unwrap().len(), 1);
    send_discard(&db, "first", 1, true).unwrap();
    assert!(!send_exists(&db, "first").unwrap());
    assert!(holders().is_empty());
}

/// A row this build cannot read can never be sent from here. It keeps what
/// it reserves when it was submitted, or does not say, and gives it back
/// when it says it was not.
#[test]
fn an_unreadable_send_keeps_what_it_reserves_only_when_it_may_be_on_the_network() {
    let sender = "0x52908400098527886E0F7030069857D2E4169EE7";
    let nonce = Reservation::AccountSequence {
        sender: sender.into(),
        sequence: 7,
    }
    .key(Chain::Ethereum);
    for (attempts, holds) in [("[]", false), ("[{}]", true), ("null", true)] {
        let db = WalletDatabase::new(":memory:");
        let first = bitcoin("first");
        send_save(&db, &first, &first.reservations().unwrap()).unwrap();
        execute(
            &db,
            &format!(
                "UPDATE send_artifacts SET payload = json_set(payload,
                     '$.view.amount', '2', '$.view.attempts', json('{attempts}'));
                 INSERT INTO send_artifacts VALUES
                     ('unreadable', 0, '{{\"view\":{{\"attempts\":{attempts}}}}}');
                 INSERT INTO send_reservations VALUES ('{nonce}', 'unreadable');"
            ),
        );
        let held = |from| send_held_sequences(&db, Chain::Ethereum, sender, from).unwrap();
        assert_eq!(held(8), Vec::<u64>::new(), "{attempts}");
        assert_eq!(held(7), if holds { vec![7] } else { vec![] }, "{attempts}");

        let second = bitcoin("second");
        let saved = send_save(&db, &second, &second.reservations().unwrap());
        assert_eq!(saved.is_err(), holds, "{attempts}: {saved:?}");
        let holders = send_reservation_holders(&db, &keys(&second)).unwrap();
        assert_eq!(
            holders.get(&keys(&second)[0]).unwrap(),
            if holds { "first" } else { "second" },
            "{attempts}"
        );
    }
}

/// A row says what is signed and broadcast, and only this device's own rows
/// are believed: one rewritten whole, with a digest that matches, one copied
/// under another id, and every row under another device's key are refused.
#[test]
fn a_send_this_device_did_not_store_is_not_read() {
    use crate::secrets::{backends::InMemorySecretStore, store::SecretStore};
    use std::sync::{Arc, RwLock};
    let scratch = crate::test_support::temp_path("stored-send-macs.sqlite");
    let path = scratch.string();
    let device = || {
        let store: Arc<dyn SecretStore> = Arc::new(InMemorySecretStore::new());
        Arc::new(RwLock::new(Some(store)))
    };
    let slot = device();
    let db = WalletDatabase::with_secrets(&path, slot.clone());
    let first = bitcoin("first");
    send_save(&db, &first, &first.reservations().unwrap()).unwrap();

    let mut rewritten = first.clone();
    rewritten.view.created_at = 2.0;
    rewritten.view.review_digest = rewritten.digest().unwrap();
    rewritten.validate().unwrap();
    let write = |stored: &StoredSend| {
        execute(
            &db,
            &format!(
                "UPDATE send_artifacts SET payload = '{}' WHERE id = 'first'",
                serde_json::to_string(stored).unwrap()
            ),
        );
    };
    write(&rewritten);
    let refused = |id: &str| send_load(&db, id).err().map(|error| error.to_string());
    let altered = Some("Prepared transaction was altered; build and review again".to_string());
    assert_eq!(refused("first"), altered);
    assert!(send_list(&db).unwrap().is_empty());

    write(&first);
    execute(
        &db,
        "INSERT INTO send_artifacts SELECT 'copy', revision, payload FROM send_artifacts;
         INSERT INTO send_macs SELECT 'copy', mac FROM send_macs;",
    );
    assert_eq!(refused("first"), None);
    assert_eq!(refused("copy"), altered);

    let same = WalletDatabase::with_secrets(&path, slot);
    assert_eq!(send_list(&same).unwrap().len(), 1);
    let another = device();
    let minted = WalletDatabase::with_secrets(":memory:", another.clone());
    send_save(&minted, &first, &[]).unwrap();
    let elsewhere = WalletDatabase::with_secrets(&path, another);
    assert!(send_list(&elsewhere).unwrap().is_empty());
    assert_eq!(sends_unreadable(&elsewhere).unwrap().len(), 2);
}

/// A finished send goes a week after it was last submitted, with what it
/// reserves, and its record stays. One that may still land stays, and so
/// does a finished one beside another whose fate it may settle.
#[test]
fn a_finished_send_is_deleted_once_nothing_needs_it() {
    const WEEK: f64 = 7.0 * 86_400.0;
    let failed = |reason: &str| {
        format!("'$.status', 'failed', '$.failureReason', json('{{\"kind\":\"{reason}\"}}')")
    };
    for (settled, finished) in [
        ("'$.status', 'pending'".to_string(), false),
        ("'$.status', 'confirmed'".to_string(), true),
        (failed("expired"), true),
        (failed("submissionOutcomeUnknown"), false),
    ] {
        let db = WalletDatabase::new(":memory:");
        execute(&db, WALLET);
        let first = bitcoin("first");
        let reservations = first.reservations().unwrap();
        send_save(&db, &first, &reservations).unwrap();
        let (submitting, record) = submission(&first);
        send_begin_submission(&db, &submitting, &record).unwrap();
        execute(
            &db,
            &format!("UPDATE history_records SET payload = json_set(payload, {settled})"),
        );
        sends_prune(&db, WEEK).unwrap();
        assert!(send_exists(&db, "first").unwrap(), "{settled}: too soon");

        // Another send of the wallet's, submitted and not settled.
        let mut other = bitcoin("second");
        other.view.attempts.clone_from(&submitting.view.attempts);
        send_save(&db, &other, &[]).unwrap();
        sends_prune(&db, WEEK + 2.0).unwrap();
        assert!(send_exists(&db, "first").unwrap(), "{settled}: one is open");
        execute(&db, "DELETE FROM send_artifacts WHERE id = 'second'");

        sends_prune(&db, WEEK + 2.0).unwrap();
        assert_eq!(send_exists(&db, "first").unwrap(), !finished, "{settled}");
        let holders = send_reservation_holders(&db, &keys(&first)).unwrap();
        assert_eq!(holders.is_empty(), finished, "{settled}");
        assert_eq!(history_fetch_all(&db).unwrap().len(), 1, "{settled}");
    }
}

/// A row this build cannot read is named, with whether it holds anything,
/// and is deleted by the rule every send is: never while what was submitted
/// of it has not settled.
#[test]
fn an_unreadable_send_is_named_and_discarded_unless_it_may_be_on_the_network() {
    let db = WalletDatabase::new(":memory:");
    execute(&db, WALLET);
    let first = bitcoin("first");
    send_save(&db, &first, &first.reservations().unwrap()).unwrap();
    assert!(send_discard_unreadable(&db, "first").is_err(), "it is read");
    assert!(sends_unreadable(&db).unwrap().is_empty());
    let (submitting, record) = submission(&first);
    send_begin_submission(&db, &submitting, &record).unwrap();
    execute(&db, "DELETE FROM send_macs");

    let listed = |discardable| {
        let unreadable = sends_unreadable(&db).unwrap();
        let [row] = unreadable.as_slice() else {
            panic!("{unreadable:?}")
        };
        assert_eq!(
            (row.id.as_str(), row.wallet_id.as_deref(), row.holds),
            ("first", Some("wallet"), true)
        );
        assert_eq!(row.chain_id.as_deref(), Some("bitcoin"));
        assert_eq!(row.discardable, discardable);
    };
    listed(false);
    assert!(!send_discard_unreadable(&db, "first").unwrap());
    assert!(send_exists(&db, "first").unwrap());

    execute(
        &db,
        "UPDATE history_records SET payload = json_set(payload, '$.status', 'confirmed')",
    );
    listed(true);
    assert!(send_discard_unreadable(&db, "first").unwrap());
    assert!(!send_exists(&db, "first").unwrap());
    let holders = send_reservation_holders(&db, &keys(&first)).unwrap();
    assert!(holders.is_empty());
}
