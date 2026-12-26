//! Babylon's dapp against btc-staking-ts's own PSBTs, signatures and
//! registrations (`tests/vectors/generate-babylon-staking-vectors.cjs`).

use super::*;
use crate::api::cosmos_rest::staking_params;
use bitcoin::secp256k1::Secp256k1;
use serde_json::json;

struct Case {
    case: Value,
    params: BabylonStakingParams,
    staker: [u8; 32],
    finality_providers: Vec<[u8; 32]>,
    staking_time: u32,
}

fn bytes(value: &Value) -> Vec<u8> {
    hex::decode(value.as_str().unwrap()).unwrap()
}

fn cases() -> Vec<Case> {
    let vectors: Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/babylon-staking.json")).unwrap();
    vectors["cases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|case| Case {
            params: staking_params(&vectors["params"][case["params"].as_str().unwrap()], 5)
                .unwrap(),
            staker: bytes(&case["staker_btc_pk"]).try_into().unwrap(),
            finality_providers: case["finality_providers"]
                .as_array()
                .unwrap()
                .iter()
                .map(|key| bytes(key).try_into().unwrap())
                .collect(),
            staking_time: case["staking_time"].as_u64().unwrap() as u32,
            case: case.clone(),
        })
        .collect()
}

impl Case {
    fn psbt(&self, transaction: &str) -> Psbt {
        Psbt::deserialize(&bytes(&self.case[transaction]["psbt"])).unwrap()
    }

    /// Both slashings the staker signs first, as the wallet makes them from
    /// what each PSBT spends.
    fn slashings(&self) -> [(&'static str, ScriptSpend); 2] {
        let spent = |name| spent_output(&self.psbt(name)).unwrap();
        [
            (
                "slashing",
                staking_slashing(
                    &self.params,
                    self.staker,
                    self.finality_providers.clone(),
                    self.staking_time,
                    spent("slashing"),
                )
                .unwrap(),
            ),
            (
                "unbonding_slashing",
                unbonding_slashing(
                    &self.params,
                    self.staker,
                    self.finality_providers.clone(),
                    spent("unbonding_slashing"),
                )
                .unwrap(),
            ),
        ]
    }

    fn registrant(&self) -> Registrant<'_> {
        Registrant {
            bitcoin_address: self.case["staker_address"].as_str().unwrap(),
            key: self.staker,
            address: self.case["babylon"]["address"].as_str().unwrap(),
        }
    }

    fn registration(&self) -> proto::MsgCreateBtcDelegation {
        proto::MsgCreateBtcDelegation::decode(bytes(&self.case["babylon"]["msg"]).as_slice())
            .unwrap()
    }
}

/// The PSBTs btc-staking-ts hands a wallet are the ones Babylon's parameters
/// make, and one that differs anywhere is not signed.
#[test]
fn a_slashing_psbt_is_the_one_babylons_parameters_make() {
    for case in cases() {
        for (name, spend) in case.slashings() {
            let psbt = case.psbt(name);
            check_psbt(&psbt, &spend).unwrap();
            assert_eq!(
                hex::encode(spend.sighash().unwrap()),
                case.case[name]["sighash"]
            );
            let mut changed = Vec::new();
            let mut pays = psbt.clone();
            pays.unsigned_tx.output[1].value += bitcoin::Amount::ONE_SAT;
            changed.push(pays);
            let mut holds = psbt.clone();
            holds.inputs[0].witness_utxo.as_mut().unwrap().value += bitcoin::Amount::ONE_SAT;
            changed.push(holds);
            let mut open = psbt.clone();
            open.inputs[0].sighash_type = Some(TapSighashType::None.into());
            changed.push(open);
            let mut other = psbt.clone();
            let leaves = &mut other.inputs[0].tap_scripts;
            let (control, (script, version)) = leaves.first_entry().unwrap().remove_entry();
            let mut longer = script.to_bytes();
            longer.push(0x51);
            leaves.insert(control, (longer.into(), version));
            changed.push(other);
            let mut unread = psbt.clone();
            unread.inputs[0].tap_scripts.clear();
            changed.push(unread);
            for psbt in changed {
                let refused = check_psbt(&psbt, &spend).unwrap_err().to_string();
                assert!(refused.contains("Babylon's own parameters"), "{refused}");
            }
        }
        // A stake the parameters do not take.
        let (spent, value) = spent_output(&case.psbt("slashing")).unwrap();
        for (value, time) in [
            (case.params.min_staking_value - 1, case.staking_time),
            (value, case.params.max_staking_time + 1),
        ] {
            let refused = staking_slashing(
                &case.params,
                case.staker,
                case.finality_providers.clone(),
                time,
                (spent, value),
            );
            let Err(refused) = refused else {
                panic!("a stake outside the bounds");
            };
            assert!(refused.to_string().contains("bounds"), "{refused}");
        }
    }
}

/// A finalized input holds the signature, the script and its control block;
/// one left open holds the signature beside its script.
#[test]
fn a_script_path_is_signed_by_the_stakers_key_untweaked() {
    let secret = SecretKey::from_slice(&[7; 32]).unwrap();
    let key = secret
        .x_only_public_key(&Secp256k1::signing_only())
        .0
        .serialize();
    let case = cases().remove(0);
    let (spent, value) = spent_output(&case.psbt("slashing")).unwrap();
    let spend = staking_slashing(
        &case.params,
        key,
        case.finality_providers.clone(),
        case.staking_time,
        (spent, value),
    )
    .unwrap();
    let mut asked = Psbt::from_unsigned_tx(spend.transaction.clone()).unwrap();
    asked.inputs[0].witness_utxo = Some(spend.prevout.clone());
    asked.inputs[0].tap_scripts.insert(
        bitcoin::taproot::ControlBlock::decode(&spend.control_block).unwrap(),
        (spend.script.clone(), LeafVersion::TapScript),
    );
    let digest = spend.sighash().unwrap();
    let mut finalized = asked.clone();
    sign_psbt(&mut finalized, &spend, &secret, true).unwrap();
    let witness = finalized.inputs[0].final_script_witness.as_ref().unwrap();
    assert_eq!(witness.len(), 3);
    assert!(tx::verifies(&key, witness[0].try_into().unwrap(), digest));
    assert_eq!(&witness[1], spend.script.as_bytes());
    assert_eq!(&witness[2], spend.control_block.as_slice());
    let mut open = asked;
    sign_psbt(&mut open, &spend, &secret, false).unwrap();
    let [(_, signature)] = open.inputs[0].tap_script_sigs.iter().collect::<Vec<_>>()[..] else {
        panic!("one signature");
    };
    assert!(tx::verifies(&key, &signature.signature.serialize(), digest));
}

/// Each output a delegation's bitcoin waits in, and no other, and the PSBTs
/// btc-staking-ts makes of them and of the unbonding.
#[test]
fn a_withdrawal_names_the_output_of_the_stake_it_spends() {
    for case in cases() {
        let terms = terms(
            &case.params,
            case.staker,
            case.finality_providers.clone(),
            case.staking_time,
        )
        .unwrap();
        let staking: Transaction =
            deserialize(&bytes(&case.case["staking"]["unsigned_tx"])).unwrap();
        let amount = case.case["amount_sat"].as_u64().unwrap();
        let staked = OutPoint {
            txid: staking.compute_txid(),
            vout: 0,
        };
        for (name, path) in [
            ("early_unbonded", WithdrawalPath::Unbonded),
            ("staking_expired", WithdrawalPath::Expired),
            ("slashing", WithdrawalPath::Slashed),
        ] {
            let signed: Transaction =
                deserialize(&bytes(&case.case["withdrawals"][name]["signed_tx"])).unwrap();
            let spent = signed.input[0].previous_output;
            let (found, value) = withdrawn_output(&terms, staked, amount, spent)
                .unwrap()
                .unwrap();
            assert_eq!(found, path, "{name}");
            let paid = signed.output[0].clone();
            let spend = terms
                .withdrawal(
                    path,
                    spent,
                    value,
                    paid.script_pubkey,
                    value - paid.value.to_sat(),
                )
                .unwrap();
            assert_eq!(spend.transaction.compute_txid(), signed.compute_txid());
            let psbt = Psbt::deserialize(&bytes(&case.case["withdrawals"][name]["psbt"])).unwrap();
            check_psbt(&psbt, &spend).unwrap();
        }
        check_psbt(
            &case.psbt("unbonding"),
            &terms.unbonding(staked, amount).unwrap(),
        )
        .unwrap();
        let other = OutPoint {
            txid: staking.compute_txid(),
            vout: 1,
        };
        assert_eq!(
            withdrawn_output(&terms, staked, amount, other).unwrap(),
            None
        );
    }
}

/// The registration btc-staking-ts and Babylon's own messages write is
/// taken, and one that says anything else is not.
#[test]
fn a_registration_is_the_stake_babylons_parameters_make() {
    for case in cases() {
        let message = bytes(&case.case["babylon"]["msg"]);
        let stake = check_registration(&message, &case.params, &case.registrant()).unwrap();
        assert_eq!(stake.amount, case.case["amount_sat"].as_u64().unwrap());
        assert_eq!(stake.finality_providers, case.finality_providers);
        assert_eq!(
            stake.staking.compute_txid().to_string(),
            case.case["staking"]["txid"]
        );

        let refused = |message: &[u8], by: &Registrant<'_>| {
            check_registration(message, &case.params, by)
                .unwrap_err()
                .to_string()
        };
        // Tag 8, the proof that the stake is on Bitcoin.
        let mut proven = message.clone();
        proven.extend([0x42, 0x00]);
        assert!(refused(&proven, &case.registrant()).contains("already on Bitcoin"));
        let other = Registrant {
            address: "bbn1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq",
            ..case.registrant()
        };
        assert!(refused(&message, &other).contains("two wallets"));
        let changes: [(&str, fn(&mut proto::MsgCreateBtcDelegation)); 8] = [
            ("two wallets", |held| held.btc_pk[0] ^= 1),
            ("bounds", |held| held.staking_value = 1),
            ("own parameters", |held| held.staking_value += 1),
            ("own parameters", |held| held.unbonding_time += 1),
            ("own parameters", |held| held.unbonding_value -= 1),
            ("own parameters", |held| {
                held.slashing_tx = held.unbonding_slashing_tx.clone();
            }),
            ("not signed", |held| {
                held.delegator_slashing_sig = held.delegator_unbonding_slashing_sig.clone();
            }),
            ("not signed", |held| held.pop = None),
        ];
        for (reason, change) in changes {
            let mut changed = case.registration();
            change(&mut changed);
            let why = refused(&changed.encode_to_vec(), &case.registrant());
            assert!(why.contains(reason), "{reason}: {why}");
        }
    }
}

#[test]
fn a_proof_of_possession_names_the_address_it_is_for() {
    let address = "bbn19rl4cm2hmr8afy4kldpxz3fka4jguq0at7uvqv";
    for message in proof_messages(address).unwrap() {
        assert_eq!(proven_address(&message), Some(address));
    }
    for other in [
        "",
        "Sign in to Example",
        &address[1..],
        "ab".repeat(32).as_str(),
    ] {
        assert_eq!(proven_address(other), None, "{other}");
    }
}

/// btc-staking-ts names each transaction by the contracts it hands a wallet.
#[test]
fn the_contracts_of_a_psbt_name_its_transaction() {
    for case in cases() {
        let finality_providers = case.finality_providers.clone();
        for (action, asked) in [
            ("staking", AskedTransaction::Stake),
            (
                "slashing",
                AskedTransaction::Slashing {
                    finality_providers: finality_providers.clone(),
                    staking_time: case.staking_time,
                },
            ),
            (
                "unbonding-slashing",
                AskedTransaction::UnbondingSlashing { finality_providers },
            ),
            ("unbonding", AskedTransaction::Unbonding),
            ("withdraw", AskedTransaction::Withdrawal),
        ] {
            let contracts = &case.case["contracts"][format!("sign-btc-{action}-transaction")];
            assert_eq!(AskedTransaction::read(contracts).unwrap(), asked);
        }
    }
    for ids in [
        json!([{"id": "babylon:staking-expansion"}]),
        json!([{"id": "babylon:slashing"}]),
        json!([]),
    ] {
        let refused = AskedTransaction::read(&ids).unwrap_err();
        assert!(refused.to_string().contains("signs only"), "{refused}");
    }
    let unnamed = json!([{"id": "babylon:staking", "params": {}}, {"id": "babylon:slashing"}]);
    assert!(AskedTransaction::read(&unnamed).is_err());
}
