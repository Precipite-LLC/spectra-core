//! What Babylon's own dapp has a wallet sign, held to Babylon's rules: the
//! Bitcoin transactions of a stake its library, btc-staking-ts, builds, the
//! proof of possession and the registration. Each transaction is made here
//! again from the chain's parameters and must be the page's byte for byte.

use bitcoin::consensus::encode::{deserialize, serialize};
use bitcoin::hashes::Hash as _;
use bitcoin::psbt::{Input, Psbt};
use bitcoin::secp256k1::SecretKey;
use bitcoin::sighash::TapSighashType;
use bitcoin::taproot::LeafVersion;
use bitcoin::{OutPoint, Transaction, TxOut};
use prost::Message as _;
use serde_json::Value;

use super::registration::proto;
use super::script::leaf_hash;
use super::tx::{self, DelegationTerms, ScriptSpend};
use super::{WithdrawalPath, terms};
use crate::api::cosmos_rest::BabylonStakingParams;
use crate::registry::Chain;
use crate::send::error::SendError;

/// The account of Babylon Genesis's `btcstaking` module, which its proofs of
/// possession name.
const STAKING_MODULE: &str = "bbn13837feaxn8t0zvwcjwhw7lhpgdcx4s36eqteah";

/// The most finality providers a page names for one stake.
const MOST_PROVIDERS: usize = 10;

/// Which of a stake's Bitcoin transactions a page asks to be signed, as the
/// `contracts` btc-staking-ts hands a wallet beside the PSBT name it, with
/// what the chain's parameters do not say of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AskedTransaction {
    /// The staking transaction, whose inputs are the wallet's own coins.
    Stake,
    /// The slashing of the staking output.
    Slashing {
        finality_providers: Vec<[u8; 32]>,
        staking_time: u32,
    },
    /// The slashing of the unbonding output.
    UnbondingSlashing {
        finality_providers: Vec<[u8; 32]>,
    },
    Unbonding,
    Withdrawal,
}

impl AskedTransaction {
    /// Read `contracts`, a list of `{id, params}`.
    pub(crate) fn read(contracts: &Value) -> Result<Self, SendError> {
        let listed = contracts
            .as_array()
            .ok_or_else(|| SendError::invalid("Contracts are a list"))?;
        let mut ids: Vec<&str> = listed
            .iter()
            .filter_map(|contract| contract["id"].as_str())
            .collect();
        // Where a slashing's bitcoin goes is the chain's to say.
        ids.retain(|id| *id != "babylon:slashing-burn");
        let params = listed
            .iter()
            .find(|contract| contract["id"].as_str() == ids.first().copied())
            .map(|contract| &contract["params"])
            .unwrap_or(&Value::Null);
        match ids.as_slice() {
            ["babylon:staking"] => Ok(Self::Stake),
            ["babylon:staking", "babylon:slashing"] => Ok(Self::Slashing {
                finality_providers: named_providers(params)?,
                staking_time: params["stakingDuration"]
                    .as_u64()
                    .and_then(|blocks| u32::try_from(blocks).ok())
                    .ok_or_else(|| SendError::invalid("A stake names its duration in blocks"))?,
            }),
            ["babylon:unbonding", "babylon:slashing"] => Ok(Self::UnbondingSlashing {
                finality_providers: named_providers(params)?,
            }),
            ["babylon:staking", "babylon:unbonding"] => Ok(Self::Unbonding),
            ["babylon:withdraw"] => Ok(Self::Withdrawal),
            _ => Err(SendError::invalid(
                "Spectra signs only the staking, unbonding, slashing and withdrawal transactions of Babylon.",
            )),
        }
    }
}

fn named_providers(params: &Value) -> Result<Vec<[u8; 32]>, SendError> {
    params["finalityProviders"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|key| {
            key.as_str()
                .and_then(|key| hex::decode(key).ok())
                .and_then(|key| key.try_into().ok())
        })
        .collect::<Option<Vec<[u8; 32]>>>()
        .filter(|keys| (1..=MOST_PROVIDERS).contains(&keys.len()))
        .ok_or_else(|| SendError::invalid("A stake names its finality providers by their keys"))
}

/// Refuse a stake of `value` for `staking_time` the parameters do not take.
fn within_bounds(
    params: &BabylonStakingParams,
    value: u64,
    staking_time: u32,
) -> Result<(), SendError> {
    if !(params.min_staking_value..=params.max_staking_value).contains(&value) {
        return Err(SendError::invalid(
            "Staking amount is outside Babylon's bounds",
        ));
    }
    if !(params.min_staking_time..=params.max_staking_time).contains(&staking_time) {
        return Err(SendError::invalid(
            "Staking time is outside Babylon's bounds",
        ));
    }
    Ok(())
}

/// The output the one input of `psbt` spends, and what the PSBT says it
/// holds, which a Taproot signature commits to.
pub(crate) fn spent_output(psbt: &Psbt) -> Result<(OutPoint, u64), SendError> {
    let ([txin], [input]) = (psbt.unsigned_tx.input.as_slice(), psbt.inputs.as_slice()) else {
        return Err(not_babylons());
    };
    let prevout = input.witness_utxo.as_ref().ok_or_else(not_babylons)?;
    Ok((txin.previous_output, prevout.value.to_sat()))
}

fn not_babylons() -> SendError {
    SendError::invalid(
        "This is not the transaction Babylon's own parameters make of the stake, so Spectra does not sign it.",
    )
}

/// The slashing transaction a staker of `staker` signs before the staking
/// output `spent` of `value` is on Bitcoin.
pub(crate) fn staking_slashing(
    params: &BabylonStakingParams,
    staker: [u8; 32],
    finality_providers: Vec<[u8; 32]>,
    staking_time: u32,
    (spent, value): (OutPoint, u64),
) -> Result<ScriptSpend, SendError> {
    within_bounds(params, value, staking_time)?;
    terms(params, staker, finality_providers, staking_time)?.staking_slashing(spent, value)
}

/// The same of the unbonding output `spent` of `value`, whose scripts do
/// not depend on how long the bitcoin was staked for.
pub(crate) fn unbonding_slashing(
    params: &BabylonStakingParams,
    staker: [u8; 32],
    finality_providers: Vec<[u8; 32]>,
    (spent, value): (OutPoint, u64),
) -> Result<ScriptSpend, SendError> {
    let staked = value
        .checked_add(params.unbonding_fee)
        .ok_or_else(not_babylons)?;
    within_bounds(params, staked, params.max_staking_time)?;
    terms(params, staker, finality_providers, params.max_staking_time)?
        .unbonding_output_slashing(spent, value)
}

/// Which output of the delegation staked at `staking` for `value` the output
/// `spent` is, and what it holds; `None` for none of them.
pub(crate) fn withdrawn_output(
    terms: &DelegationTerms,
    staking: OutPoint,
    value: u64,
    spent: OutPoint,
) -> Result<Option<(WithdrawalPath, u64)>, SendError> {
    if spent == staking {
        return Ok(Some((WithdrawalPath::Expired, value)));
    }
    let unbonding = terms.unbonding_transaction(staking, value)?;
    let held = |path, transaction: &Transaction, vout: u32| {
        let output = transaction.output.get(vout as usize)?;
        let outpoint = OutPoint {
            txid: transaction.compute_txid(),
            vout,
        };
        (outpoint == spent).then_some((path, output.value.to_sat()))
    };
    if let Some(found) = held(WithdrawalPath::Unbonded, &unbonding, 0) {
        return Ok(Some(found));
    }
    // A slashing's second output is its change.
    for slashing in [
        terms.staking_slashing(staking, value)?,
        terms.unbonding_slashing(&unbonding)?,
    ] {
        if let Some(found) = held(WithdrawalPath::Slashed, &slashing.transaction, 1) {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// Refuse `psbt` unless it asks for `spend` and nothing else: its
/// transaction, the output it spends, the script it spends it by and that
/// script's place in the tree.
pub(crate) fn check_psbt(psbt: &Psbt, spend: &ScriptSpend) -> Result<(), SendError> {
    let [input] = psbt.inputs.as_slice() else {
        return Err(not_babylons());
    };
    let leaves: Vec<_> = input
        .tap_scripts
        .iter()
        .map(|(control, (script, version))| (control.serialize(), script, *version))
        .collect();
    let same = psbt.unsigned_tx == spend.transaction
        && input.witness_utxo.as_ref() == Some(&spend.prevout)
        && leaves
            == [(
                spend.control_block.clone(),
                &spend.script,
                LeafVersion::TapScript,
            )]
        && input
            .sighash_type
            .is_none_or(|asked| asked == TapSighashType::Default.into())
        && input.final_script_witness.is_none();
    if same { Ok(()) } else { Err(not_babylons()) }
}

/// Sign `spend`, which `psbt` was checked to be, with the staker's key: its
/// witness with `finalize`, or the signature beside the script.
pub(crate) fn sign_psbt(
    psbt: &mut Psbt,
    spend: &ScriptSpend,
    staker: &SecretKey,
    finalize: bool,
) -> Result<(), SendError> {
    check_psbt(psbt, spend)?;
    let signature = tx::sign(staker, spend.sighash()?);
    let input = &mut psbt.inputs[0];
    if finalize {
        *input = Input {
            witness_utxo: input.witness_utxo.clone(),
            final_script_witness: spend
                .witnessed(vec![signature.to_vec()])
                .input
                .into_iter()
                .next()
                .map(|signed| signed.witness),
            ..Input::default()
        };
        return Ok(());
    }
    let key = staker
        .x_only_public_key(&bitcoin::secp256k1::Secp256k1::signing_only())
        .0;
    input.tap_script_sigs.insert(
        (key, leaf_hash(&spend.script)),
        bitcoin::taproot::Signature {
            signature: bitcoin::secp256k1::schnorr::Signature::from_slice(&signature)
                .map_err(SendError::invalid)?,
            sighash_type: TapSighashType::Default,
        },
    );
    Ok(())
}

/// The Babylon Genesis address a message proves possession of a Bitcoin key
/// for: the message itself, or after the hash of a signing context in hex.
/// `None` for any other message.
pub(crate) fn proven_address(message: &str) -> Option<&str> {
    let address = match message.split_at_checked(64) {
        Some((context, address)) if context.bytes().all(|byte| byte.is_ascii_hexdigit()) => address,
        _ => message,
    };
    crate::derivation::cosmos::decode_address(Chain::Babylon, address)
        .is_ok()
        .then_some(address)
}

/// The messages Babylon takes as `address`'s proof of possession: the
/// address, or after the context its chain's upgrade names.
fn proof_messages(address: &str) -> Result<[String; 2], SendError> {
    let context = format!(
        "btcstaking/0/staker_pop/{}/{STAKING_MODULE}",
        Chain::Babylon.cosmos_network()?.chain_id
    );
    let hash = bitcoin::hashes::sha256::Hash::hash(context.as_bytes());
    Ok([address.to_string(), format!("{hash}{address}")])
}

/// The stake a registration opens, once everything in it is found to be
/// what Babylon's parameters make of it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RegisteredStake {
    pub staking: Transaction,
    pub amount: u64,
    pub finality_providers: Vec<[u8; 32]>,
    pub staking_time: u32,
}

/// Who registers a stake: the Bitcoin address and x-only key that hold it,
/// and the Babylon Genesis address that signs.
pub(crate) struct Registrant<'a> {
    pub bitcoin_address: &'a str,
    pub key: [u8; 32],
    pub address: &'a str,
}

/// Read a `MsgCreateBTCDelegation` and hold it to `params`: `by`'s own key
/// and addresses, an amount and a time the parameters take, the staking,
/// unbonding and slashing transactions they make, and `by`'s signatures and
/// proof of possession. A registration with anything else in it, such as the
/// proof that its stake is already on Bitcoin, is refused.
pub(crate) fn check_registration(
    message: &[u8],
    params: &BabylonStakingParams,
    by: &Registrant<'_>,
) -> Result<RegisteredStake, SendError> {
    let another = || {
        SendError::invalid("The stake this registers is not the one Babylon's own parameters make.")
    };
    let Some(read) = proto::MsgCreateBtcDelegation::decode(message)
        .ok()
        .filter(|read| read.encode_to_vec() == message)
    else {
        return Err(SendError::invalid(
            "This registration holds what a stake registered before it is sent does not, such as the proof that it is already on Bitcoin.",
        ));
    };
    if read.staker_addr != by.address || read.btc_pk != by.key {
        return Err(SendError::invalid(
            "This registration is not of the two wallets this page is connected to.",
        ));
    }
    let Some(finality_providers) = read
        .fp_btc_pk_list
        .iter()
        .map(|key| <[u8; 32]>::try_from(key.as_slice()).ok())
        .collect::<Option<Vec<_>>>()
        .filter(|keys| (1..=MOST_PROVIDERS).contains(&keys.len()))
    else {
        return Err(SendError::invalid(
            "A stake names its finality providers by their keys",
        ));
    };
    let amount = u64::try_from(read.staking_value).map_err(|_| another())?;
    within_bounds(params, amount, read.staking_time)?;
    if read.unbonding_time != params.unbonding_time {
        return Err(another());
    }
    let terms = terms(
        params,
        by.key,
        finality_providers.clone(),
        read.staking_time,
    )?;
    let Some(staking) = deserialize::<Transaction>(&read.staking_tx)
        .ok()
        .filter(|staking| serialize(staking) == read.staking_tx)
    else {
        return Err(another());
    };
    let locked = TxOut {
        value: bitcoin::Amount::from_sat(amount),
        script_pubkey: terms.staking_output()?.script_pubkey(),
    };
    let mut locks = (0u32..)
        .zip(&staking.output)
        .filter(|(_, output)| **output == locked);
    let (Some((vout, _)), None) = (locks.next(), locks.next()) else {
        return Err(another());
    };
    let outpoint = OutPoint {
        txid: staking.compute_txid(),
        vout,
    };
    let unbonding = terms.unbonding_transaction(outpoint, amount)?;
    if serialize(&unbonding) != read.unbonding_tx
        || u64::try_from(read.unbonding_value) != Ok(unbonding.output[0].value.to_sat())
    {
        return Err(another());
    }
    for (spend, written, signature) in [
        (
            terms.staking_slashing(outpoint, amount)?,
            &read.slashing_tx,
            &read.delegator_slashing_sig,
        ),
        (
            terms.unbonding_slashing(&unbonding)?,
            &read.unbonding_slashing_tx,
            &read.delegator_unbonding_slashing_sig,
        ),
    ] {
        if serialize(&spend.transaction) != *written {
            return Err(another());
        }
        let digest = spend.sighash()?;
        if !<[u8; 64]>::try_from(signature.as_slice())
            .is_ok_and(|signature| tx::verifies(&by.key, &signature, digest))
        {
            return Err(SendError::invalid(
                "This registration is not signed by this wallet's own key.",
            ));
        }
    }
    if !proves_possession(read.pop.as_ref(), by)? {
        return Err(SendError::invalid(
            "This registration is not signed by this wallet's own key.",
        ));
    }
    Ok(RegisteredStake {
        staking,
        amount,
        finality_providers,
        staking_time: read.staking_time,
    })
}

/// Whether `proof` is `by`'s BIP-322 signature over its Babylon Genesis
/// address.
fn proves_possession(
    proof: Option<&proto::ProofOfPossessionBtc>,
    by: &Registrant<'_>,
) -> Result<bool, SendError> {
    use base64::Engine as _;
    let Some(signed) = proof
        .filter(|proof| proof.btc_sig_type == super::pop::BIP322)
        .and_then(|proof| proto::Bip322Sig::decode(proof.btc_sig.as_slice()).ok())
        .filter(|signed| signed.address == by.bitcoin_address)
    else {
        return Ok(false);
    };
    let signature = base64::engine::general_purpose::STANDARD.encode(&signed.sig);
    Ok(proof_messages(by.address)?.into_iter().any(|message| {
        crate::send::message::verify_message(
            Chain::Bitcoin,
            by.bitcoin_address.to_string(),
            message,
            signature.clone(),
        )
    }))
}

#[cfg(test)]
#[path = "dapp_tests.rs"]
mod tests;
