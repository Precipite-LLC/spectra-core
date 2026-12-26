use super::*;
use serde_json::Value as Json;

fn vectors() -> Json {
    serde_json::from_str(include_str!("../../../tests/fixtures/cardano-dapp.json")).unwrap()
}

fn text(value: &Json) -> &str {
    value.as_str().unwrap()
}

fn address(bech32: &str) -> Vec<u8> {
    crate::derivation::cardano::decode_cardano_addr_bytes(bech32).unwrap()
}

fn asset(policy: &str, name: &str) -> CardanoAssetId {
    CardanoAssetId::new(policy, name).unwrap()
}

fn drep_key(vectors: &Json) -> [u8; 28] {
    hex::decode(text(&vectors["cip95"]["key_hash"]))
        .unwrap()
        .try_into()
        .unwrap()
}

/// The enterprise address of a key's hash.
fn key_address(hash: [u8; 28]) -> Vec<u8> {
    let named =
        crate::derivation::cardano::payment_address(Credential::Key(hash), None, true).unwrap();
    address(&named)
}

/// The ABANDON wallet: its own address, its change address at 1/0, its
/// stake key and its DRep key.
fn wallet(vectors: &Json) -> DappWallet {
    DappWallet {
        addresses: vec![
            (address(text(&vectors["own"])), None),
            (address(text(&vectors["second"])), Some((1, 0))),
        ],
        stake_key_hash: Some(
            hex::decode(text(&vectors["reward_hex"])).unwrap()[1..]
                .try_into()
                .unwrap(),
        ),
        signs_stake: true,
        drep_key_hash: Some(drep_key(vectors)),
        is_mainnet: true,
    }
}

/// Each output the vectors' transactions spend, as Koios reports it.
fn resolved(vectors: &Json) -> BTreeMap<OutputReference, DappOutput> {
    vectors["outputs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            let assets = row["asset_list"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| {
                    (
                        asset(text(&a["policy_id"]), text(&a["asset_name"])),
                        text(&a["quantity"]).parse().unwrap(),
                    )
                })
                .collect();
            (
                OutputReference {
                    tx_hash: hex::decode(text(&row["tx_hash"]))
                        .unwrap()
                        .try_into()
                        .unwrap(),
                    index: row["tx_index"].as_u64().unwrap() as u32,
                },
                DappOutput {
                    address: address(text(&row["address"])),
                    lovelace: text(&row["value"]).parse().unwrap(),
                    assets,
                },
            )
        })
        .collect()
}

/// The vkey witnesses of a witness set, as `(vkey, signature)` hex pairs,
/// sorted.
fn witness_pairs(set: &[u8]) -> Vec<(String, String)> {
    let set: Value = ciborium::from_reader(set).unwrap();
    let vkeys = &set.as_map().unwrap()[0].1;
    let mut pairs: Vec<_> = array(vkeys)
        .unwrap()
        .iter()
        .map(|pair| {
            let pair = pair.as_array().unwrap();
            (
                hex::encode(pair[0].as_bytes().unwrap()),
                hex::encode(pair[1].as_bytes().unwrap()),
            )
        })
        .collect();
    pairs.sort();
    pairs
}

/// A transaction is read where its body lies, and its id is the hash of
/// those bytes, as cardano-serialization-lib computes it.
#[test]
fn a_dapp_transaction_is_read_as_the_sdk_wrote_it() {
    let vectors = vectors();
    let transaction = DappTransaction::parse(text(&vectors["dapp"]["transaction"])).unwrap();
    assert_eq!(hex::encode(transaction.id), text(&vectors["dapp"]["id"]));
    assert_eq!(transaction.inputs.len(), 3);
    assert_eq!(transaction.collateral.len(), 1);
    assert_eq!(transaction.outputs.len(), 2);
    assert_eq!(transaction.fee, 200_000);
    assert_eq!(transaction.total_collateral, Some(300_000));
    assert_eq!(
        transaction.mint,
        BTreeMap::from([(
            asset(
                text(&vectors["mint"]["policy"]),
                text(&vectors["mint"]["name"])
            ),
            1
        )])
    );
    assert_eq!(transaction.withdrawals.len(), 1);
    assert_eq!(transaction.required_signers.len(), 1);
    assert_eq!(transaction.message.as_deref(), Some("Swap via a dApp"));
    assert!(transaction.runs_scripts);
    assert_eq!(
        transaction.certificates[0].changes,
        [StakeChange::DelegateVote {
            drep: CardanoDrep::AlwaysAbstain
        }]
    );
}

/// The review weighs the transaction against the wallet: what its own
/// inputs, withdrawals and outputs change, where else its value goes, the
/// collateral it risks, what it does to the stake key, and each key the
/// wallet signs with. A script's input needs no key; another key's input
/// does.
#[test]
fn the_plan_is_what_the_transaction_does_to_the_wallet() {
    let vectors = vectors();
    let wallet = wallet(&vectors);
    let resolved = resolved(&vectors);
    let transaction = DappTransaction::parse(text(&vectors["dapp"]["transaction"])).unwrap();
    let plan = transaction.plan(&wallet, &resolved).unwrap();
    let token = asset(
        text(&vectors["token"]["policy"]),
        text(&vectors["token"]["name"]),
    );
    // Its two inputs and the stake key's 1.5 ADA of rewards go in; 15.3 ADA
    // comes back.
    assert_eq!(
        plan.ada_change,
        15_300_000 - 10_000_000 - 5_000_000 - 1_500_000
    );
    let minted = asset(
        text(&vectors["mint"]["policy"]),
        text(&vectors["mint"]["name"]),
    );
    assert_eq!(
        plan.asset_changes,
        BTreeMap::from([(token.clone(), -40), (minted, 1)])
    );
    assert_eq!(
        plan.outputs,
        [DappOutput {
            address: address(text(&vectors["script"])),
            lovelace: 3_000_000,
            assets: BTreeMap::from([(token, 40)]),
        }]
    );
    assert_eq!(plan.collateral, Some(300_000));
    assert_eq!(plan.withdrawal, 1_500_000);
    assert_eq!(
        plan.stake_changes,
        [StakeChange::DelegateVote {
            drep: CardanoDrep::AlwaysAbstain
        }]
    );
    assert!(!plan.others_sign);
    assert_eq!(plan.signers.len(), 3);
    assert!(plan.signers.contains(&DappSigner::Stake));
    assert!(plan.signers.contains(&DappSigner::Payment {
        address: address(text(&vectors["second"])),
        path: Some((1, 0)),
    }));

    let stranger = DappTransaction::parse(text(&vectors["with_stranger"]["transaction"])).unwrap();
    let plan = stranger.plan(&wallet, &resolved).unwrap();
    assert!(plan.others_sign);
    assert_eq!(plan.signers.len(), 3);

    // Without its account's stake key the wallet cannot sign for it, and
    // the rewards it withdraws are not the wallet's to give up.
    let raw = DappWallet {
        signs_stake: false,
        ..self::wallet(&vectors)
    };
    let plan = transaction.plan(&raw, &resolved).unwrap();
    assert!(plan.others_sign);
    assert!(!plan.signers.contains(&DappSigner::Stake));
    assert_eq!(plan.ada_change, 15_300_000 - 10_000_000 - 5_000_000);

    let mut unknown = resolved.clone();
    unknown.pop_first();
    assert!(
        transaction
            .plan(&wallet, &unknown)
            .unwrap_err()
            .to_string()
            .contains("not on the chain")
    );
}

/// Everything the transaction takes from a script is listed with what it
/// holds, whether a script sits at the input's address or pays out rewards:
/// the wallet's signature can be what unlocks it, and no change of the
/// wallet's counts it. One the chain does not know refuses the whole.
#[test]
fn what_a_transaction_takes_from_scripts_is_listed() {
    let vectors = vectors();
    let wallet = wallet(&vectors);
    let mut resolved = resolved(&vectors);
    let mut transaction = DappTransaction::parse(text(&vectors["dapp"]["transaction"])).unwrap();
    let script = address(text(&vectors["script"]));
    let locked = *transaction
        .inputs
        .iter()
        .find(|input| resolved[input].address == script)
        .unwrap();
    let held = asset(
        text(&vectors["token"]["policy"]),
        text(&vectors["token"]["name"]),
    );
    resolved.get_mut(&locked).unwrap().assets = BTreeMap::from([(held.clone(), 9)]);
    *transaction.outputs[0].assets.get_mut(&held).unwrap() += 9;
    let before = transaction.plan(&wallet, &resolved).unwrap();
    assert_eq!(before.script_spends, [resolved[&locked].clone()]);
    assert_eq!(before.script_spends[0].assets[&held], 9);
    // Not the wallet's: neither change counts it.
    assert_eq!(before.asset_changes[&held], -40);

    // A script's reward account: its rewards are listed, a withdrawal of
    // nothing, which only runs the script, is not.
    let mut account = script[..29].to_vec();
    account[0] = 0xf1;
    transaction.withdrawals.push((account.clone(), 0));
    let plan = transaction.plan(&wallet, &resolved).unwrap();
    assert_eq!(plan.script_spends, before.script_spends);
    transaction.withdrawals.last_mut().unwrap().1 = 2_000_000;
    transaction.outputs[0].lovelace += 2_000_000;
    let plan = transaction.plan(&wallet, &resolved).unwrap();
    assert_eq!(
        plan.script_spends[1],
        DappOutput {
            address: account,
            lovelace: 2_000_000,
            assets: BTreeMap::new(),
        }
    );
    assert_eq!(plan.ada_change, before.ada_change);

    resolved.remove(&locked);
    assert!(transaction.plan(&wallet, &resolved).is_err());
}

/// Tokens on a collateral input of the wallet's must come back to it in the
/// collateral return. A failed script takes the collateral inputs whole, and
/// the review names only the ADA at risk, so tokens riding on one would be
/// lost to a transaction approved as risking a little ADA.
#[test]
fn collateral_that_would_take_the_wallets_tokens_is_refused() {
    let vectors = vectors();
    let wallet = wallet(&vectors);
    let mut resolved = resolved(&vectors);
    let transaction = DappTransaction::parse(text(&vectors["dapp"]["transaction"])).unwrap();
    let token = asset(
        text(&vectors["token"]["policy"]),
        text(&vectors["token"]["name"]),
    );
    let reference = transaction.collateral[0];
    let own = resolved[&reference].address.clone();
    assert!(wallet.holds(&own));
    resolved
        .get_mut(&reference)
        .unwrap()
        .assets
        .insert(token.clone(), 7);
    let lost = |transaction: &DappTransaction| {
        transaction
            .plan(&wallet, &resolved)
            .map(|plan| plan.collateral)
            .map_err(|refusal| refusal.to_string())
    };
    // No return, or the fixture's, which carries no token.
    let refusal = lost(&transaction).unwrap_err();
    assert!(refusal.contains("take tokens"), "{refusal}");
    // A return to another address, or of fewer tokens than the input holds.
    let returning = |address: Vec<u8>, quantity: u64| {
        let mut transaction = transaction.clone();
        transaction.collateral_return = Some(DappOutput {
            address,
            lovelace: 1_000_000,
            assets: BTreeMap::from([(token.clone(), quantity)]),
        });
        transaction.total_collateral = Some(resolved[&reference].lovelace - 1_000_000);
        transaction
    };
    assert!(lost(&returning(address(text(&vectors["script"])), 7)).is_err());
    assert!(lost(&returning(own.clone(), 6)).is_err());
    // All of them back to the wallet: signed, with the ADA difference at risk.
    let at_risk = lost(&returning(own, 7)).unwrap().unwrap();
    assert_eq!(at_risk, resolved[&reference].lovelace - 1_000_000);

    // Collateral at an address the wallet does not list, under its payment
    // key, is the wallet's all the same.
    let drain = DappTransaction::parse(text(&vectors["drain"]["transaction"])).unwrap();
    let reference = drain.collateral[0];
    assert_eq!(
        resolved[&reference].address,
        address(text(&vectors["own_enterprise"]))
    );
    resolved
        .get_mut(&reference)
        .unwrap()
        .assets
        .insert(token, 7);
    let refusal = drain.plan(&wallet, &resolved).unwrap_err().to_string();
    assert!(refusal.contains("take tokens"), "{refusal}");
}

/// A body that names its total collateral is held to it, as the ledger holds
/// it: a server that understates a collateral input understates what the
/// review says a failed script takes. One that names none is reviewed on the
/// inputs alone.
#[test]
fn collateral_other_than_the_total_the_body_names_is_refused() {
    let vectors = vectors();
    let wallet = wallet(&vectors);
    let mut resolved = resolved(&vectors);
    let mut transaction = DappTransaction::parse(text(&vectors["dapp"]["transaction"])).unwrap();
    resolved
        .get_mut(&transaction.collateral[0])
        .unwrap()
        .lovelace -= 100_000;
    let refusal = transaction
        .plan(&wallet, &resolved)
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("not the total it names"), "{refusal}");

    transaction.total_collateral = None;
    let plan = transaction.plan(&wallet, &resolved).unwrap();
    assert_eq!(plan.collateral, Some(200_000));
}

/// Every input, withdrawal and refund the wallet signs for is debited, at an
/// address it lists or not: the outputs of its payment key at its
/// enterprise address and under another stake key, its stake key's rewards
/// and its deposit, all paid to another key, are what it loses. The
/// collateral it signs for is at risk wherever it lies.
#[test]
fn everything_the_wallets_keys_give_up_is_debited() {
    let vectors = vectors();
    let wallet = wallet(&vectors);
    let resolved = resolved(&vectors);
    let token = asset(
        text(&vectors["token"]["policy"]),
        text(&vectors["token"]["name"]),
    );
    let drain = DappTransaction::parse(text(&vectors["drain"]["transaction"])).unwrap();
    assert_eq!(hex::encode(drain.id), text(&vectors["drain"]["id"]));
    let spent: Vec<_> = drain.inputs.iter().map(|input| &resolved[input]).collect();
    assert_eq!(spent[0].address, address(text(&vectors["own_enterprise"])));
    assert_eq!(spent[1].address, address(text(&vectors["own_elsewhere"])));
    assert!(spent.iter().all(|input| !wallet.holds(&input.address)));

    let plan = drain.plan(&wallet, &resolved).unwrap();
    assert_eq!(
        plan.ada_change,
        -(6_000_000 + 3_000_000 + 1_500_000 + 2_000_000)
    );
    assert_eq!(plan.asset_changes, BTreeMap::from([(token.clone(), -25)]));
    assert_eq!(
        plan.outputs,
        [DappOutput {
            address: address(text(&vectors["stranger"])),
            lovelace: 12_300_000,
            assets: BTreeMap::from([(token, 25)]),
        }]
    );
    assert_eq!(plan.collateral, Some(5_000_000));
    assert_eq!(
        plan.signers,
        [
            DappSigner::Payment {
                address: address(text(&vectors["own"])),
                path: None,
            },
            DappSigner::Stake,
        ]
    );
    assert!(!plan.others_sign);
    assert_eq!(
        plan.stake_changes,
        [StakeChange::Deregister {
            refund: Some(2_000_000)
        }]
    );
    assert_eq!(plan.withdrawal, 1_500_000);

    // Without the stake key, the rewards and the deposit are another
    // signer's, and only the inputs are the wallet's.
    let raw = DappWallet {
        signs_stake: false,
        ..self::wallet(&vectors)
    };
    let plan = drain.plan(&raw, &resolved).unwrap();
    assert!(plan.others_sign);
    assert_eq!(plan.ada_change, -(6_000_000 + 3_000_000));
}

/// Shelley's deregistration leaves its refund to the deposit the ledger
/// recorded, which the transaction does not state, so the wallet cannot
/// count what deregistering its own stake key pays out. One of another
/// key's is that key's to weigh.
#[test]
fn a_deregistration_of_the_wallets_key_without_its_refund_is_refused() {
    let vectors = vectors();
    let resolved = resolved(&vectors);
    let shelley = DappTransaction::parse(text(&vectors["drain_shelley"]["transaction"])).unwrap();
    assert_eq!(
        hex::encode(shelley.id),
        text(&vectors["drain_shelley"]["id"])
    );
    assert_eq!(
        shelley.certificates[0].changes,
        [StakeChange::Deregister { refund: None }]
    );
    let refusal = shelley
        .plan(&wallet(&vectors), &resolved)
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("without naming its refund"), "{refusal}");

    let raw = DappWallet {
        signs_stake: false,
        ..wallet(&vectors)
    };
    let plan = shelley.plan(&raw, &resolved).unwrap();
    assert!(plan.others_sign);
    assert_eq!(plan.ada_change, -(6_000_000 + 3_000_000));
}

/// The witnesses of the wallet's keys are the SDK's, key for key.
#[test]
fn the_wallets_witnesses_are_the_sdks() {
    let vectors = vectors();
    let transaction = DappTransaction::parse(text(&vectors["dapp"]["transaction"])).unwrap();
    let account = crate::derivation::cardano::account_signing_key(
        text(&vectors["phrase"]),
        "",
        "m/1852'/1815'/0'/0/0",
    )
    .unwrap();
    let keys = [
        crate::derivation::cardano::payment_signing_key(&account, (0, 0)).unwrap(),
        crate::derivation::cardano::payment_signing_key(&account, (1, 0)).unwrap(),
        crate::derivation::cardano::stake_signing_key(&account).unwrap(),
    ];
    let witnesses: Vec<_> = keys
        .iter()
        .map(|(key, public)| {
            (
                *public,
                crate::derivation::ed25519_extended::sign(key, public, &transaction.id).unwrap(),
            )
        })
        .collect();
    let ours = crate::send::cardano::vkey_witness_set(&witnesses);
    assert_eq!(
        hex::encode(&ours),
        text(&vectors["dapp"]["witness_set"]),
        "the SDK's order and encoding"
    );
    let expected: Vec<(String, String)> = vectors["dapp"]["witnesses"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pair| (text(&pair[0]).into(), text(&pair[1]).into()))
        .collect();
    let mut expected = expected;
    expected.sort();
    assert_eq!(witness_pairs(&ours), expected);
}

/// `getUtxos` and `getBalance` encode as the SDK does.
#[test]
fn unspent_outputs_and_the_balance_encode_as_the_sdk() {
    let vectors = vectors();
    let row = &vectors["unspent_output"]["utxo"];
    let input = crate::send::cardano::CardanoInput {
        address: text(&row["address"]).into(),
        path: None,
        tx_hash: text(&row["tx_hash"]).into(),
        tx_index: 0,
        lovelace: 10_000_000,
        assets: vec![crate::send::cardano::CardanoAssetAmount {
            asset: format!(
                "{}.{}",
                text(&vectors["token"]["policy"]),
                text(&vectors["token"]["name"])
            ),
            quantity: 100,
        }],
        script_size: 0,
    };
    assert_eq!(
        hex::encode(crate::send::cardano::encode_unspent_output(&input).unwrap()),
        text(&vectors["unspent_output"]["cbor"])
    );
    assert_eq!(
        hex::encode(crate::send::cardano::encode_balance(&[input]).unwrap()),
        text(&vectors["balance"])
    );
    let (lovelace, assets) = parse_value(text(&vectors["balance"])).unwrap();
    assert_eq!((lovelace, assets.len()), (10_000_000, 1));
}

/// `signData` of bytes by a payment address, by a reward address and by the
/// DRep key's enterprise address is the message-signing SDK's COSE_Sign1 and
/// COSE_Key.
#[test]
fn signed_data_is_the_sdks() {
    let vectors = vectors();
    let account = crate::derivation::cardano::account_signing_key(
        text(&vectors["phrase"]),
        "",
        "m/1852'/1815'/0'/0/0",
    )
    .unwrap();
    let payment = crate::derivation::cardano::payment_signing_key(&account, (0, 0)).unwrap();
    let stake = crate::derivation::cardano::stake_signing_key(&account).unwrap();
    for (case, key) in vectors["sign_data"]
        .as_array()
        .unwrap()
        .iter()
        .zip([&payment.0, &payment.0, &stake.0])
    {
        let (signature, cose_key) = crate::send::message::cardano::sign_data(
            key,
            &hex::decode(text(&case["address"])).unwrap(),
            &hex::decode(text(&case["payload"])).unwrap(),
        )
        .unwrap();
        assert_eq!(signature, text(&case["signature"]));
        assert_eq!(cose_key, text(&case["key"]));
    }
    let drep = crate::derivation::cardano::drep_signing_key(&account).unwrap();
    let case = &vectors["cip95"]["sign_data"];
    let named = key_address(drep_key(&vectors));
    assert_eq!(hex::encode(&named), text(&case["address"]));
    let (signature, cose_key) =
        crate::send::message::cardano::sign_data(&drep.0, &named, &[0xde, 0xad, 0xbe, 0xef])
            .unwrap();
    assert_eq!(signature, text(&case["signature"]));
    assert_eq!(cose_key, text(&case["key"]));
    // The stake key does not sign for a payment address.
    assert!(
        crate::send::message::cardano::sign_data(
            &stake.0,
            &hex::decode(text(&vectors["own_hex"])).unwrap(),
            b"x"
        )
        .is_err()
    );
}

fn encoded(value: &Value) -> Vec<u8> {
    let mut bytes = vec![];
    ciborium::into_writer(value, &mut bytes).unwrap();
    bytes
}

fn int(n: i64) -> Value {
    Value::Integer(n.into())
}

/// A transaction of `body`, with no witnesses and `auxiliary`.
fn transaction_of(body: Vec<(Value, Value)>, valid: bool, auxiliary: Value) -> String {
    hex::encode(encoded(&Value::Array(vec![
        Value::Map(body),
        Value::Map(vec![]),
        Value::Bool(valid),
        auxiliary,
    ])))
}

fn spending() -> Vec<(Value, Value)> {
    vec![
        (
            int(0),
            Value::Array(vec![Value::Array(vec![
                Value::Bytes(vec![0x11; 32]),
                int(0),
            ])]),
        ),
        (int(1), Value::Array(vec![])),
        (int(2), int(170_000)),
    ]
}

fn refusal(hex: &str) -> String {
    DappTransaction::parse(hex).unwrap_err().to_string()
}

/// What Spectra does not read it refuses rather than sign unread: a pool or
/// committee certificate, a field it does not know, a field named twice, metadata the body does not
/// name, a transaction marked invalid, bytes past its end.
#[test]
fn what_is_not_read_is_refused() {
    let with = |key: i64, value: Value| {
        let mut body = spending();
        body.push((int(key), value));
        transaction_of(body, true, Value::Null)
    };
    assert!(refusal(&with(99, int(0))).contains("does not read"));
    assert!(refusal(&with(2, int(1))).contains("twice"));
    let pool_retirement = Value::Array(vec![Value::Array(vec![
        int(4),
        Value::Bytes(vec![0xab; 28]),
        int(300),
    ])]);
    assert!(refusal(&with(4, pool_retirement)).contains("pool or committee"));
    let message = Value::Map(vec![(int(674), Value::Map(vec![]))]);
    assert!(refusal(&transaction_of(spending(), true, message)).contains("metadata"));
    assert!(refusal(&transaction_of(spending(), false, Value::Null)).contains("invalid"));
    let mut trailing = hex::decode(transaction_of(spending(), true, Value::Null)).unwrap();
    trailing.push(0);
    assert!(refusal(&hex::encode(trailing)).contains("array of its body"));
    assert!(DappTransaction::parse(&transaction_of(spending(), true, Value::Null)).is_ok());
}

/// An output or a withdrawal on another network is refused, a Byron output
/// by the network its attributes name; so are a body naming another network,
/// an output to a reward address or to bytes that are no address, and a
/// withdrawal from anything but a reward account.
#[test]
fn a_transaction_paying_or_drawing_where_none_can_is_refused() {
    let vectors = vectors();
    let wallet = wallet(&vectors);
    let resolved = resolved(&vectors);
    let refusal = |body| {
        DappTransaction::parse(&transaction_of(body, true, Value::Null))
            .unwrap()
            .plan(&wallet, &resolved)
            .unwrap_err()
            .to_string()
    };
    let paying = |address: Vec<u8>| {
        let mut body = spending();
        body[1].1 = Value::Array(vec![Value::Array(vec![
            Value::Bytes(address),
            int(2_000_000),
        ])]);
        refusal(body)
    };
    let drawing = |account: Vec<u8>| {
        let mut body = spending();
        body.push((int(5), Value::Map(vec![(Value::Bytes(account), int(1))])));
        refusal(body)
    };
    let own = address(text(&vectors["own"]));
    let reward = hex::decode(text(&vectors["reward_hex"])).unwrap();
    let on_testnet = |mut bytes: Vec<u8>| {
        bytes[0] &= 0xf0;
        bytes
    };
    let other = "another network";
    let preprod = address("FHnt4NL7yPYBmmHUX5URkTbcvce1idt6BLb34NncTNqz6yMVfKgQ3YYTbCspFQE");
    let mut elsewhere = spending();
    elsewhere.push((int(15), int(0)));
    let no_payment = "not one a payment goes to";
    let no_account = "names a reward account";
    for (refused, words) in [
        (paying(on_testnet(own.clone())), other),
        (paying(preprod), other),
        (refusal(elsewhere), other),
        (paying(own[..56].to_vec()), no_payment),
        (paying(reward.clone()), no_payment),
        (drawing(on_testnet(reward)), other),
        (drawing(own), no_account),
    ] {
        assert!(refused.contains(words), "{words}: {refused}");
    }
}

/// The id is the hash of the body's own bytes, however the dApp encoded
/// them: an indefinite-length array is hashed as written, not as it would
/// be re-encoded.
#[test]
fn the_id_is_the_hash_of_the_bodys_own_bytes() {
    let body = [
        &[0xa3, 0x00, 0x9f, 0x82, 0x58, 0x20][..],
        &[0x11; 32],
        &[0x00, 0xff, 0x01, 0x80, 0x02, 0x19, 0x03, 0xe8],
    ]
    .concat();
    let transaction = [&[0x84][..], &body, &[0xa0, 0xf5, 0xf6]].concat();
    let read = DappTransaction::parse(&hex::encode(transaction)).unwrap();
    assert_eq!(
        read.id,
        crate::derivation::primitives::blake2b::<32>(&[&body])
    );
    assert_eq!(read.fee, 1000);
    assert_eq!(read.inputs.len(), 1);
}

/// The governance transaction `name` of the vectors, checked against the
/// SDK's id.
fn governing(vectors: &Json, name: &str) -> DappTransaction {
    let vector = &vectors["cip95"][name];
    let transaction = DappTransaction::parse(text(&vector["transaction"])).unwrap();
    assert_eq!(hex::encode(transaction.id), text(&vector["id"]), "{name}");
    assert!(transaction.governs(), "{name}");
    transaction
}

/// The witness set the wallet's keys give `transaction` as `plan` says.
fn witness_set(vectors: &Json, transaction: &DappTransaction, plan: &DappPlan) -> String {
    use crate::derivation::cardano::{drep_signing_key, payment_signing_key, stake_signing_key};
    let account = crate::derivation::cardano::account_signing_key(
        text(&vectors["phrase"]),
        "",
        "m/1852'/1815'/0'/0/0",
    )
    .unwrap();
    let witnesses: Vec<_> = plan
        .signers
        .iter()
        .map(|signer| {
            let (key, public) = match signer {
                DappSigner::Payment { path, .. } => {
                    payment_signing_key(&account, path.unwrap_or((0, 0)))
                }
                DappSigner::Stake => stake_signing_key(&account),
                DappSigner::Drep => drep_signing_key(&account),
            }
            .unwrap();
            let signature =
                crate::derivation::ed25519_extended::sign(&key, &public, &transaction.id).unwrap();
            (public, signature)
        })
        .collect();
    hex::encode(crate::send::cardano::vkey_witness_set(&witnesses))
}

fn about(name: &str, byte: u8) -> Anchor {
    Anchor {
        url: format!("https://{name}.example/a.json"),
        hash: [byte; 32],
    }
}

fn proposed(byte: u8, index: u16) -> GovernanceActionId {
    GovernanceActionId {
        tx_hash: [byte; 32],
        index,
    }
}

/// A DRep's votes are read with the action, the choice and the anchor of
/// each, in the ledger's numbering, and its key witnesses beside the input's;
/// the witnesses are the SDK's.
#[test]
fn a_dreps_votes_are_read_and_witnessed_as_the_sdk_does() {
    let vectors = vectors();
    let wallet = wallet(&vectors);
    let transaction = governing(&vectors, "vote");
    let voter = Credential::Key(drep_key(&vectors));
    let mut votes = transaction.votes.clone();
    votes.sort_by_key(|vote| vote.action);
    assert_eq!(
        votes,
        [
            DappVote {
                voter,
                action: proposed(0x00, 17),
                choice: VoteChoice::No,
                anchor: None,
            },
            DappVote {
                voter,
                action: proposed(0x11, 0),
                choice: VoteChoice::Yes,
                anchor: Some(about("vote", 0x33)),
            },
            DappVote {
                voter,
                action: proposed(0x12, 256),
                choice: VoteChoice::Abstain,
                anchor: None,
            },
        ]
    );
    // CIP-129's own examples, and an index past one byte.
    assert_eq!(
        votes[0].action.id().unwrap(),
        "gov_action1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqpzklpgpf"
    );
    assert_eq!(
        votes[1].action.id().unwrap(),
        "gov_action1zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zygsq6dmejn"
    );
    let (_, long) = bech32::decode(&votes[2].action.id().unwrap()).unwrap();
    assert_eq!(long, [&[0x12; 32][..], &[1, 0]].concat());

    let plan = transaction.plan(&wallet, &resolved(&vectors)).unwrap();
    assert!(plan.signers.contains(&DappSigner::Drep));
    assert_eq!(plan.signers.len(), 2);
    assert!(!plan.others_sign);
    assert_eq!(plan.ada_change, -200_000);
    assert_eq!(
        witness_set(&vectors, &transaction, &plan),
        text(&vectors["cip95"]["vote"]["witness_set"])
    );
}

/// Every kind of proposal is read whole: what it asks for, its deposit, who
/// that returns to and its anchor. The deposits are what the wallet pays,
/// and no DRep key signs for them.
#[test]
fn every_kind_of_proposal_is_read_whole() {
    let vectors = vectors();
    let transaction = governing(&vectors, "proposals");
    let reward = hex::decode(text(&vectors["reward_hex"])).unwrap();
    let (_, other) = bech32::decode(text(&vectors["cip95"]["other_reward"])).unwrap();
    let guardrails = Some([0xdd; 28]);
    assert_eq!(transaction.proposals.len(), 7);
    for (i, proposal) in transaction.proposals.iter().enumerate() {
        assert_eq!(proposal.deposit, 100_000_000_000);
        assert_eq!(proposal.anchor, about("proposal", 0x40 + i as u8));
        let returned = if i == 6 { &other } else { &reward };
        assert_eq!(&proposal.return_account, returned);
    }
    let actions: Vec<_> = transaction.proposals.iter().map(|p| &p.action).collect();
    let GovernanceAction::ParameterChange {
        previous,
        parameters,
        guardrails: script,
    } = actions[0]
    else {
        panic!("{:?}", actions[0]);
    };
    assert_eq!((*previous, *script), (Some(proposed(0x21, 1)), guardrails));
    let changes: Vec<_> = parameters
        .iter()
        .map(|parameter| (parameter.name, parameter.value.as_str()))
        .collect();
    let half = ["51/100"; 5].join(", ");
    let rising = (60..70)
        .map(|n| format!("{n}/100"))
        .collect::<Vec<_>>()
        .join(", ");
    let costs = crate::derivation::primitives::blake2b::<28>(&[
        &100_788i64.to_be_bytes(),
        &(-420i64).to_be_bytes(),
    ]);
    let costs = format!("PlutusV3: 2 costs {}", hex::encode(&costs[..8]));
    for expected in [
        ("txFeePerByte", "44"),
        ("txFeeFixed", "155381"),
        ("maxBlockBodySize", "90112"),
        ("maxTxSize", "16384"),
        ("maxBlockHeaderSize", "1100"),
        ("stakeAddressDeposit", "2000000"),
        ("stakePoolDeposit", "500000000"),
        ("poolRetireMaxEpoch", "18"),
        ("stakePoolTargetNum", "500"),
        ("poolPledgeInfluence", "3/10"),
        ("monetaryExpansion", "3/1000"),
        ("treasuryCut", "1/5"),
        ("minPoolCost", "170000000"),
        ("utxoCostPerByte", "4310"),
        ("costModels", costs.as_str()),
        ("executionUnitPrices", "577/10000, 721/10000000"),
        ("maxTxExecutionUnits", "14000000, 10000000000"),
        ("maxBlockExecutionUnits", "62000000, 20000000000"),
        ("maxValueSize", "5000"),
        ("collateralPercentage", "150"),
        ("maxCollateralInputs", "3"),
        ("poolVotingThresholds", half.as_str()),
        ("dRepVotingThresholds", rising.as_str()),
        ("committeeMinSize", "7"),
        ("committeeMaxTermLength", "146"),
        ("govActionLifetime", "6"),
        ("govActionDeposit", "100000000000"),
        ("dRepDeposit", "500000000"),
        ("dRepActivity", "20"),
        ("minFeeRefScriptCostPerByte", "15/1"),
    ] {
        assert!(changes.contains(&expected), "{expected:?} in {changes:?}");
    }
    assert_eq!(changes.len(), 30);
    assert_eq!(
        actions[1..],
        [
            &GovernanceAction::HardFork {
                previous: Some(proposed(0x22, 0)),
                major: 11,
                minor: 0,
            },
            &GovernanceAction::TreasuryWithdrawals {
                withdrawals: vec![(other, 7_000_000)],
                guardrails,
            },
            &GovernanceAction::NoConfidence { previous: None },
            &GovernanceAction::UpdateCommittee {
                previous: Some(proposed(0x23, 300)),
                removed: vec![Credential::Script([0xac; 28])],
                added: vec![(Credential::Key([0xab; 28]), 600)],
                threshold: "2/3".into(),
            },
            &GovernanceAction::NewConstitution {
                previous: None,
                constitution: about("constitution", 0x34),
                guardrails,
            },
            &GovernanceAction::Info,
        ]
    );
    let plan = transaction
        .plan(&wallet(&vectors), &resolved(&vectors))
        .unwrap();
    assert_eq!(plan.ada_change, -(7 * 100_000_000_000 + 200_000));
    assert!(!plan.signers.contains(&DappSigner::Drep));
    assert_eq!(
        witness_set(&vectors, &transaction, &plan),
        text(&vectors["cip95"]["proposals"]["witness_set"])
    );
}

/// The wallet's DRep registers, updates and retires with its own key, the
/// SDK's witnesses. Registering pays the deposit; retiring pays it back into
/// the transaction, which the wallet's own output returns here.
#[test]
fn a_dreps_certificates_are_read_and_witnessed_as_the_sdk_does() {
    let vectors = vectors();
    let wallet = wallet(&vectors);
    let resolved = resolved(&vectors);
    let deposit = 500_000_000;
    for (name, action, ada_change) in [
        (
            "registration",
            DrepAction::Register {
                deposit,
                anchor: Some(about("drep", 0x31)),
            },
            -500_200_000,
        ),
        ("update", DrepAction::Update { anchor: None }, -200_000),
        (
            "deregistration",
            DrepAction::Deregister { refund: deposit },
            -200_000,
        ),
    ] {
        let transaction = governing(&vectors, name);
        assert_eq!(
            transaction.drep_certificates,
            [DrepCertificate {
                drep: Credential::Key(drep_key(&vectors)),
                action,
            }]
        );
        let plan = transaction.plan(&wallet, &resolved).unwrap();
        assert_eq!(plan.ada_change, ada_change, "{name}");
        assert!(plan.signers.contains(&DappSigner::Drep) && !plan.others_sign);
        assert_eq!(
            witness_set(&vectors, &transaction, &plan),
            text(&vectors["cip95"][name]["witness_set"]),
            "{name}"
        );
    }
}

/// The DRep key signs for its own votes and certificates alone: not for
/// another DRep's vote, not because a body requires its signature, and not
/// in a wallet that has none.
#[test]
fn the_drep_key_signs_for_its_own_drep_alone() {
    let vectors = vectors();
    let resolved = resolved(&vectors);
    let plan = |transaction: &DappTransaction, wallet: &DappWallet| {
        transaction.plan(wallet, &resolved).unwrap()
    };
    let others = governing(&vectors, "others_vote");
    let theirs = plan(&others, &wallet(&vectors));
    assert!(theirs.others_sign && !theirs.signers.contains(&DappSigner::Drep));

    let mut required = others.clone();
    required.votes.clear();
    required.required_signers = vec![drep_key(&vectors)];
    let only_required = plan(&required, &wallet(&vectors));
    assert!(only_required.others_sign && !only_required.signers.contains(&DappSigner::Drep));

    let mut own = governing(&vectors, "vote");
    own.required_signers = vec![drep_key(&vectors)];
    let voting = plan(&own, &wallet(&vectors));
    assert!(!voting.others_sign && voting.signers.contains(&DappSigner::Drep));
    let without = DappWallet {
        drep_key_hash: None,
        ..wallet(&vectors)
    };
    let unsigned = plan(&own, &without);
    assert!(unsigned.others_sign && !unsigned.signers.contains(&DappSigner::Drep));
}

/// A witness signs the whole transaction, so a DRep key that also locks an
/// input, collateral, rewards or a stake credential, and a payment or stake
/// key that stands as a DRep, is refused rather than signed for unseen.
#[test]
fn a_key_used_for_something_else_is_refused() {
    let vectors = vectors();
    let wallet = wallet(&vectors);
    let resolved = resolved(&vectors);
    let vote = governing(&vectors, "vote");
    let key = Credential::Key(drep_key(&vectors));
    let locked = key_address(drep_key(&vectors));
    let refused = |transaction: &DappTransaction, resolved: &BTreeMap<_, _>| {
        let refusal = transaction.plan(&wallet, resolved).unwrap_err().to_string();
        assert!(refusal.contains("the key is not for"), "{refusal}");
    };

    let mut spent = resolved.clone();
    spent.get_mut(&vote.inputs[0]).unwrap().address = locked.clone();
    refused(&vote, &spent);

    let dapp = DappTransaction::parse(text(&vectors["dapp"]["transaction"])).unwrap();
    let mut collateral = vote.clone();
    collateral.collateral = dapp.collateral;
    let mut held = resolved.clone();
    held.get_mut(&collateral.collateral[0]).unwrap().address = locked;
    refused(&collateral, &held);

    let mut rewards = vote.clone();
    let account = crate::derivation::cardano::reward_account(key, true);
    rewards.withdrawals = vec![(account, 0)];
    refused(&rewards, &resolved);

    let mut staking = vote.clone();
    staking.certificates = vec![DappCertificate {
        credential: key,
        changes: vec![StakeChange::DelegateVote {
            drep: CardanoDrep::AlwaysAbstain,
        }],
        witnessed: true,
    }];
    refused(&staking, &resolved);

    let payment = payment_credential(&address(text(&vectors["own"]))).unwrap();
    for other in [payment, Credential::Key(wallet.stake_key_hash.unwrap())] {
        let mut voting = vote.clone();
        voting.votes[0].voter = other;
        refused(&voting, &resolved);
        let mut updating = governing(&vectors, "update");
        updating.drep_certificates[0].drep = other;
        refused(&updating, &resolved);
    }
}

/// The current treasury value and a donation are read; a donation is paid
/// out of the inputs.
#[test]
fn treasury_fields_are_read() {
    let vectors = vectors();
    let transaction = governing(&vectors, "treasury");
    assert_eq!(transaction.treasury, Some(1_500_000_000_000_000));
    assert_eq!(transaction.donation, Some(5_000_000));
    let plan = transaction
        .plan(&wallet(&vectors), &resolved(&vectors))
        .unwrap();
    assert_eq!(plan.ada_change, -5_200_000);
}

/// What the inputs hold is a server's word: a transaction whose deposits,
/// refunds, donation, fee and outputs are not what goes in is refused,
/// whichever of them is off, as is one that loses or makes up an asset.
#[test]
fn a_transaction_that_does_not_balance_is_refused() {
    let vectors = vectors();
    let wallet = wallet(&vectors);
    let resolved = resolved(&vectors);
    let refused = |transaction: &DappTransaction, resolved: &BTreeMap<_, _>| {
        let refusal = transaction.plan(&wallet, resolved).unwrap_err().to_string();
        assert!(refusal.contains("does not pay out what"), "{refusal}");
    };
    for name in [
        "vote",
        "proposals",
        "registration",
        "deregistration",
        "treasury",
    ] {
        let transaction = governing(&vectors, name);
        let mut overstated = resolved.clone();
        overstated.get_mut(&transaction.inputs[0]).unwrap().lovelace += 1;
        refused(&transaction, &overstated);
    }
    let mut proposal = governing(&vectors, "proposals");
    proposal.proposals[0].deposit -= 1;
    refused(&proposal, &resolved);
    let mut registration = governing(&vectors, "registration");
    registration.drep_certificates[0].action = DrepAction::Register {
        deposit: 1,
        anchor: None,
    };
    refused(&registration, &resolved);
    let mut donation = governing(&vectors, "treasury");
    donation.donation = None;
    refused(&donation, &resolved);

    let mut dapp = DappTransaction::parse(text(&vectors["dapp"]["transaction"])).unwrap();
    dapp.mint.clear();
    refused(&dapp, &resolved);
    // Shelley's certificate leaves its refund unstated: its ADA cannot be
    // weighed, its tokens still are.
    let mut shelley =
        DappTransaction::parse(text(&vectors["drain_shelley"]["transaction"])).unwrap();
    shelley.outputs[0].assets.clear();
    refused(&shelley, &resolved);
}

/// A proposal that returns its deposit to, or draws the treasury for, an
/// account of another network is refused.
#[test]
fn a_proposal_for_another_network_is_refused() {
    let vectors = vectors();
    let on_testnet = |account: &mut Vec<u8>| account[0] &= 0xf0;
    let mut returned = governing(&vectors, "proposals");
    on_testnet(&mut returned.proposals[6].return_account);
    let mut drawn = governing(&vectors, "proposals");
    let GovernanceAction::TreasuryWithdrawals { withdrawals, .. } = &mut drawn.proposals[2].action
    else {
        panic!("not a treasury withdrawal");
    };
    on_testnet(&mut withdrawals[0].0);
    for transaction in [returned, drawn] {
        let refusal = transaction
            .plan(&wallet(&vectors), &resolved(&vectors))
            .unwrap_err()
            .to_string();
        assert!(refusal.contains("another network"), "{refusal}");
    }
}

/// Governance Spectra does not sign or cannot read whole is refused: a
/// committee member's or a stake pool's vote, a committee certificate, one
/// Conway took out, and every field the ledger's definition does not have.
#[test]
fn governance_that_is_not_read_is_refused() {
    let vectors = vectors();
    for name in ["committee_vote", "pool_vote"] {
        let refused = refusal(text(&vectors["cip95"][name]["transaction"]));
        assert!(
            refused.contains("committee member's or a stake pool's"),
            "{refused}"
        );
    }
    let certificate = refusal(text(
        &vectors["cip95"]["committee_certificate"]["transaction"],
    ));
    assert!(certificate.contains("pool or committee"), "{certificate}");

    let with = |key: i64, value: Value| {
        let mut body = spending();
        body.push((int(key), value));
        transaction_of(body, true, Value::Null)
    };
    let list = Value::Array;
    let hash = |byte: u8, length: usize| Value::Bytes(vec![byte; length]);
    let about = |url: String| list(vec![Value::Text(url), hash(9, 32)]);
    let anchored = || about("https://a.example".into());

    // Conway took these out, whatever they hold.
    for kind in [5, 6] {
        let old = with(4, list(vec![list(vec![int(kind), list(vec![])])]));
        let transaction = DappTransaction::parse(&old).unwrap();
        assert!(transaction.holds_deprecated_certificate);
        let refused = transaction
            .plan(&wallet(&vectors), &resolved(&vectors))
            .unwrap_err()
            .to_string();
        assert!(refused.contains("Conway took out"), "{refused}");
    }

    let voter = |kind: i64| list(vec![int(kind), hash(1, 28)]);
    let action = |index: i64| list(vec![hash(2, 32), int(index)]);
    let vote = |choice: i64, about: Value| list(vec![int(choice), about]);
    let votes = |voter: Value, cast: Vec<(Value, Value)>| {
        with(19, Value::Map(vec![(voter, Value::Map(cast))]))
    };
    let proposing = |fields: Vec<Value>| {
        let account = [&[0xe1][..], &[3; 28]].concat();
        with(
            20,
            list(vec![list(vec![
                int(1),
                Value::Bytes(account),
                list(fields),
                anchored(),
            ])]),
        )
    };
    let proposal = |kind: Value| proposing(vec![kind]);
    let changing = |parameters: Vec<(Value, Value)>| {
        proposing(vec![
            int(0),
            Value::Null,
            Value::Map(parameters),
            Value::Null,
        ])
    };
    let share = |n: i64, d: i64| Value::Tag(30, Box::new(list(vec![int(n), int(d)])));
    let certificate = |fields: Vec<Value>| with(4, list(vec![list(fields)]));
    let key = || list(vec![int(0), hash(1, 28)]);
    let member = || list(vec![int(0), hash(4, 28)]);
    // Read as it should be, so each refusal below is of what it changes.
    assert!(
        DappTransaction::parse(&votes(voter(2), vec![(action(0), vote(1, anchored()))])).is_ok()
    );
    assert!(DappTransaction::parse(&proposal(int(6))).is_ok());
    assert!(DappTransaction::parse(&changing(vec![(int(0), int(44))])).is_ok());
    assert!(DappTransaction::parse(&certificate(vec![int(18), key(), anchored()])).is_ok());

    for (hex, words) in [
        (with(19, Value::Map(vec![])), "votes are empty"),
        (votes(voter(2), vec![]), "casts no vote"),
        (
            votes(voter(5), vec![(action(0), vote(1, Value::Null))]),
            "A voter Spectra does not read",
        ),
        (
            votes(voter(2), vec![(action(0), vote(3, Value::Null))]),
            "yes, no or abstain",
        ),
        (
            votes(voter(2), vec![(action(0), list(vec![int(1)]))]),
            "yes, no or abstain",
        ),
        (
            votes(voter(2), vec![(action(65_536), vote(1, Value::Null))]),
            "index is out of range",
        ),
        (
            votes(
                voter(2),
                vec![
                    (action(0), vote(1, Value::Null)),
                    (action(0), vote(0, Value::Null)),
                ],
            ),
            "votes twice",
        ),
        (
            votes(voter(2), vec![(action(0), vote(1, about("a".repeat(129))))]),
            "at most 128 bytes",
        ),
        (with(20, list(vec![])), "proposals are empty"),
        (
            with(20, list(vec![list(vec![int(1)])])),
            "wrong number of fields",
        ),
        (proposal(int(7)), "action Spectra does not read"),
        (
            proposing(vec![int(6), int(0)]),
            "action Spectra does not read",
        ),
        (proposing(vec![]), "has no kind"),
        (
            proposing(vec![int(1), Value::Null, list(vec![int(11)])]),
            "major and a minor",
        ),
        (
            proposing(vec![
                int(2),
                Value::Map(vec![(hash(0x61, 29), int(1))]),
                Value::Null,
            ]),
            "reward accounts alone",
        ),
        (
            proposing(vec![int(5), Value::Null, list(vec![anchored()])]),
            "A constitution is",
        ),
        (
            proposing(vec![
                int(4),
                Value::Null,
                list(vec![]),
                Value::Map(vec![(member(), int(600)), (member(), int(700))]),
                share(2, 3),
            ]),
            "names something twice",
        ),
        (
            proposing(vec![
                int(4),
                Value::Null,
                list(vec![]),
                Value::Map(vec![]),
                share(4, 3),
            ]),
            "fraction is not one",
        ),
        (
            changing(vec![(int(12), share(1, 2))]),
            "parameter Spectra does not read",
        ),
        (
            changing(vec![(int(0), int(44)), (int(0), int(45))]),
            "names something twice",
        ),
        (
            changing(vec![(int(4), int(65_536))]),
            "parameter is out of range",
        ),
        (
            changing(vec![(int(10), share(1, 0))]),
            "fraction is not one",
        ),
        (changing(vec![(int(10), int(1))]), "fraction is not one"),
        (
            changing(vec![(int(25), list(vec![share(1, 2)]))]),
            "wrong number of parts",
        ),
        (
            changing(vec![(int(19), list(vec![share(1, 2)]))]),
            "wrong number of parts",
        ),
        (
            changing(vec![(int(20), list(vec![int(1)]))]),
            "wrong number of parts",
        ),
        (
            changing(vec![(int(18), Value::Map(vec![(int(256), list(vec![]))]))]),
            "Plutus version",
        ),
        (
            certificate(vec![int(16), key(), int(1)]),
            "wrong number of fields",
        ),
        (certificate(vec![int(17)]), "missing a field"),
        (with(22, int(0)), "donates nothing"),
        (with(21, int(-1)), "out of range"),
    ] {
        let refused = refusal(&hex);
        assert!(refused.contains(words), "{words}: {refused}");
    }
}

/// A DRep's key is read from its CIP-129 id and from CIP-105's, and its
/// CIP-129 id is the one core writes.
#[test]
fn a_drep_id_is_read_in_cip129s_and_cip105s_form() {
    let vectors = vectors();
    let drep = &vectors["cip95"];
    let key = CardanoDrep::Key(text(&drep["key_hash"]).into());
    for id in ["drep_id", "cip105_id"] {
        assert_eq!(CardanoDrep::parse(text(&drep[id])).unwrap(), key, "{id}");
    }
    assert_eq!(key.id().unwrap(), text(&drep["drep_id"]));
}
