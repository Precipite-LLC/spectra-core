//! A Cardano native-script account's transactions: a transfer from the
//! script's address carrying the script and its cosigners' vkey witnesses,
//! each over the hash of the body it reviewed.
//!
//! A transaction read from elsewhere is decoded and encoded again as
//! `send::cardano` writes one: one that does not come out byte for byte the
//! same carries something no review here shows, and is refused. What its
//! inputs hold is not in it: the caller reads them from the network.
//!
//! A transaction pays ADA alone: every native asset its inputs hold comes
//! back to the script's address, and one that mints or burns an asset, or
//! pays one anywhere else, is refused.

use ciborium::value::Value;

use crate::derivation::cardano_script::NativeScript;
use crate::registry::Chain;
use crate::registry::cardano_asset::CardanoAssetId;
use crate::send::cardano::{
    CardanoAssetAmount, CardanoInput, CardanoOutput, CardanoScriptSpend, PreparedCardanoTransaction,
};
use crate::send::error::SendError;

/// A vkey witness: the key and its signature of the body's hash.
pub(crate) type Witness = ([u8; 32], [u8; 64]);

/// A transaction's body as decoded, its inputs by outpoint alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DecodedTransaction {
    pub inputs: Vec<(String, u32)>,
    pub outputs: Vec<CardanoOutput>,
    pub fee: u64,
    pub ttl: u64,
    pub validity_start: Option<u64>,
    pub witnesses: Vec<Witness>,
    /// Its CIP-20 message's lines; empty for none.
    pub message: Vec<String>,
}

fn unread() -> SendError {
    SendError::invalid("The transaction is not a script spend as Spectra writes one.")
}

fn pays_assets() -> SendError {
    SendError::invalid(
        "The transaction mints, burns or pays out native assets; a multisig session pays ADA alone.",
    )
}

fn uint(value: &Value) -> Result<u64, SendError> {
    match value {
        Value::Integer(integer) => u64::try_from(i128::from(*integer)).map_err(|_| unread()),
        _ => Err(unread()),
    }
}

fn bytes(value: &Value) -> Result<&[u8], SendError> {
    match value {
        Value::Bytes(bytes) => Ok(bytes),
        _ => Err(unread()),
    }
}

fn array(value: &Value) -> Result<&[Value], SendError> {
    match value {
        Value::Array(items) => Ok(items),
        _ => Err(unread()),
    }
}

fn set(value: &Value) -> Result<&[Value], SendError> {
    match value {
        Value::Tag(258, inner) => array(inner),
        _ => Err(unread()),
    }
}

/// An output's address as a person pastes it, taken only where the rule a
/// recipient is held to (`validation::address`) takes it: a Shelley payment
/// address (CIP-19 types 0 to 7) of `chain`'s network whose length fits its
/// type, in bech32 under the network's prefix, or a Byron address (type 8,
/// whose CBOR starts with the array header 0x82) of that network, in base58.
/// A Shelley header naming the other network, or a Byron address naming
/// another network's magic, is refused as another network's; anything else,
/// a reward address included, as unread.
fn address(bytes: &[u8], chain: Chain) -> Result<String, SendError> {
    let header = *bytes.first().ok_or_else(unread)?;
    let mainnet = !chain.is_testnet();
    let another_network = || SendError::invalid("This transaction is for another network.");
    let text = if header >> 4 == 8 {
        if !crate::derivation::cardano::byron_on(bytes, chain).map_err(|_| unread())? {
            return Err(another_network());
        }
        bs58::encode(bytes).into_string()
    } else {
        if header >> 4 <= 7 && header & 0x0f == u8::from(!mainnet) {
            return Err(another_network());
        }
        let hrp = bech32::Hrp::parse(if mainnet { "addr" } else { "addr_test" })
            .map_err(SendError::invalid)?;
        bech32::encode::<bech32::Bech32>(hrp, bytes).map_err(|_| unread())?
    };
    if !crate::send::flow::is_valid_send_address(chain, text.clone()) {
        return Err(unread());
    }
    Ok(text)
}

/// Refused unless each output pays an address `address` takes, written as
/// it writes it.
pub(crate) fn payable(
    prepared: &PreparedCardanoTransaction,
    chain: Chain,
) -> Result<(), SendError> {
    for output in &prepared.outputs {
        let bytes = crate::derivation::cardano::decode_cardano_addr_bytes(&output.address)
            .map_err(|_| unread())?;
        if address(&bytes, chain)? != output.address {
            return Err(unread());
        }
    }
    Ok(())
}

/// A multi-asset value's assets, `{policy: {name: quantity}}`, each
/// quantity above zero, in the order `send::cardano` keeps them.
fn assets(policies: &[(Value, Value)]) -> Result<Vec<CardanoAssetAmount>, SendError> {
    let mut assets = Vec::new();
    for (policy, names) in policies {
        let policy: [u8; 28] = bytes(policy)?.try_into().map_err(|_| unread())?;
        let Value::Map(names) = names else {
            return Err(unread());
        };
        if names.is_empty() {
            return Err(unread());
        }
        for (name, quantity) in names {
            let name = bytes(name)?;
            let quantity = uint(quantity)?;
            if name.len() > 32 || quantity == 0 {
                return Err(unread());
            }
            assets.push(CardanoAssetAmount {
                asset: CardanoAssetId {
                    policy,
                    name: name.to_vec(),
                }
                .identifier(),
                quantity,
            });
        }
    }
    assets.sort_by(|a, b| a.asset.cmp(&b.asset));
    Ok(assets)
}

fn output(value: &Value, chain: Chain) -> Result<CardanoOutput, SendError> {
    let [address_bytes, amount] = array(value)? else {
        return Err(unread());
    };
    let (lovelace, assets) = match amount {
        // `[coin, multiasset]`: a value carrying native assets.
        Value::Array(parts) => match parts.as_slice() {
            [coin, Value::Map(policies)] if !policies.is_empty() => {
                (uint(coin)?, assets(policies)?)
            }
            _ => return Err(unread()),
        },
        amount => (uint(amount)?, Vec::new()),
    };
    Ok(CardanoOutput {
        address: address(bytes(address_bytes)?, chain)?,
        lovelace,
        assets,
    })
}

/// `raw` as a transaction of `script`'s on `chain`, its body and its vkey
/// witnesses; refused unless the witness set carries exactly that script and
/// each output pays a Shelley address of `chain`'s network.
pub(crate) fn decode(
    raw: &[u8],
    script: &NativeScript,
    chain: Chain,
) -> Result<DecodedTransaction, SendError> {
    let value: Value = ciborium::de::from_reader(raw).map_err(|_| unread())?;
    let [
        Value::Map(body),
        Value::Map(witness_set),
        Value::Bool(true),
        auxiliary,
    ] = array(&value)?
    else {
        return Err(unread());
    };
    let message = match auxiliary {
        Value::Null => Vec::new(),
        auxiliary => message(auxiliary)?,
    };
    let (mut inputs, mut outputs, mut fee, mut ttl, mut start) = (None, None, None, None, None);
    for (key, value) in body {
        match uint(key)? {
            0 => {
                inputs = Some(
                    set(value)?
                        .iter()
                        .map(|input| {
                            let [hash, index] = array(input)? else {
                                return Err(unread());
                            };
                            Ok((
                                hex::encode(bytes(hash)?),
                                u32::try_from(uint(index)?).map_err(|_| unread())?,
                            ))
                        })
                        .collect::<Result<Vec<_>, _>>()?,
                )
            }
            1 => {
                outputs = Some(
                    array(value)?
                        .iter()
                        .map(|value| output(value, chain))
                        .collect::<Result<Vec<_>, _>>()?,
                )
            }
            2 => fee = Some(uint(value)?),
            3 => ttl = Some(uint(value)?),
            // The auxiliary data's hash, which encoding the message again
            // reproduces.
            7 => {}
            8 => start = Some(uint(value)?),
            // Mint, which a negative quantity makes a burn.
            9 => return Err(pays_assets()),
            _ => return Err(unread()),
        }
    }
    let script_value: Value =
        ciborium::de::from_reader(script.cbor().as_slice()).map_err(|_| unread())?;
    let mut witnesses = Vec::new();
    let mut carries_script = false;
    for (key, value) in witness_set {
        match uint(key)? {
            0 => {
                for witness in set(value)? {
                    let [vkey, signature] = array(witness)? else {
                        return Err(unread());
                    };
                    witnesses.push((
                        bytes(vkey)?.try_into().map_err(|_| unread())?,
                        bytes(signature)?.try_into().map_err(|_| unread())?,
                    ));
                }
            }
            1 => carries_script = set(value)? == [script_value.clone()],
            _ => return Err(unread()),
        }
    }
    if !carries_script {
        return Err(SendError::invalid(
            "The transaction does not carry this account's script.",
        ));
    }
    Ok(DecodedTransaction {
        inputs: inputs.ok_or_else(unread)?,
        outputs: outputs.ok_or_else(unread)?,
        fee: fee.ok_or_else(unread)?,
        ttl: ttl.ok_or_else(unread)?,
        validity_start: start,
        witnesses,
        message,
    })
}

/// The lines of a CIP-20 message, the only auxiliary data read:
/// `{674: {"msg": [line, …]}}`.
fn message(auxiliary: &Value) -> Result<Vec<String>, SendError> {
    let refused =
        || SendError::invalid("The transaction carries data other than a CIP-20 message.");
    let Value::Map(labels) = auxiliary else {
        return Err(refused());
    };
    let [(label, Value::Map(fields))] = labels.as_slice() else {
        return Err(refused());
    };
    let [(Value::Text(key), Value::Array(lines))] = fields.as_slice() else {
        return Err(refused());
    };
    if uint(label)? != 674 || key != "msg" {
        return Err(refused());
    }
    lines
        .iter()
        .map(|line| match line {
            Value::Text(line) if line.len() <= crate::send::cardano::MESSAGE_LINE_BYTES => {
                Ok(line.clone())
            }
            _ => Err(refused()),
        })
        .collect()
}

/// Refused unless every native asset the inputs hold comes back to `own`,
/// the script's address: an output elsewhere carries none, and the outputs
/// and fee carry exactly what the inputs hold, in ADA and in every asset.
pub(crate) fn returns_assets(
    prepared: &PreparedCardanoTransaction,
    own: &str,
) -> Result<(), SendError> {
    if prepared
        .outputs
        .iter()
        .any(|output| !output.assets.is_empty() && output.address != own)
    {
        return Err(pays_assets());
    }
    prepared.conserves()
}

/// The script spend a transaction of `script` takes: the script, every key
/// it names as a possible signer, and `validity_start`.
pub(crate) fn spend(script: &NativeScript, validity_start: Option<u64>) -> CardanoScriptSpend {
    CardanoScriptSpend {
        script: hex::encode(script.cbor()),
        signers: script.key_hashes().len(),
        validity_start,
    }
}

impl DecodedTransaction {
    /// The prepared transaction this decodes to, given what its inputs hold
    /// (`held`, read from the network); refused unless it encodes back to
    /// `raw` byte for byte and returns every native asset its inputs hold
    /// to the script's address on `chain`.
    pub(crate) fn prepared(
        &self,
        script: &NativeScript,
        chain: Chain,
        held: &[CardanoInput],
        raw: &[u8],
    ) -> Result<PreparedCardanoTransaction, SendError> {
        let inputs = self
            .inputs
            .iter()
            .map(|(hash, index)| {
                held.iter()
                    .find(|input| input.tx_hash == *hash && input.tx_index == *index)
                    .cloned()
                    .ok_or_else(|| {
                        SendError::invalid(
                            "The transaction spends an output this account does not hold, or one already spent.",
                        )
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let prepared = PreparedCardanoTransaction {
            inputs,
            outputs: self.outputs.clone(),
            fee: self.fee,
            ttl: self.ttl,
            script: Some(spend(script, self.validity_start)),
            message: self.message.clone(),
            staking: None,
        };
        if prepared.encode_signed(&self.witnesses)? != raw {
            return Err(unread());
        }
        returns_assets(&prepared, &script.address(chain)?)?;
        Ok(prepared)
    }
}

/// The key hashes `witnesses` prove for `body`: each a valid signature of
/// the body's hash by a key the script names, each key once.
pub(crate) fn signed_keys(
    prepared: &PreparedCardanoTransaction,
    script: &NativeScript,
    witnesses: &[Witness],
) -> Result<Vec<[u8; 28]>, SendError> {
    let hash = prepared.transaction_hash()?;
    let named = script.key_hashes();
    let mut signed: Vec<[u8; 28]> = Vec::new();
    for (vkey, signature) in witnesses {
        let key_hash = crate::derivation::cardano::verification_key_hash(vkey);
        let valid = ed25519_dalek::VerifyingKey::from_bytes(vkey).is_ok_and(|key| {
            key.verify_strict(&hash, &ed25519_dalek::Signature::from_bytes(signature))
                .is_ok()
        });
        if !valid || !named.contains(&key_hash) {
            return Err(SendError::invalid(
                "A witness is not a valid signature by one of the script's keys.",
            ));
        }
        if signed.contains(&key_hash) {
            return Err(SendError::invalid("A key signed twice."));
        }
        signed.push(key_hash);
    }
    Ok(signed)
}

#[cfg(test)]
#[path = "tests/cardano_multisig.rs"]
mod tests;
