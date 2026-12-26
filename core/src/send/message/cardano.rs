//! CIP-8 as CIP-30's `signData` returns it: a COSE_Sign1 whose protected
//! header names EdDSA and the address, over the message as its payload,
//! and the COSE_Key of the payment key; both hex, in CIP-30's
//! `{"signature", "key"}` object.

use super::*;
use crate::derivation::cardano::{CardanoAddress, Credential, verification_key_hash};
use crate::derivation::cardano_cbor as cbor;

/// `{1: -8, "address": address}`: EdDSA and the signing address.
fn protected(address: &[u8]) -> Vec<u8> {
    cbor::map(&[
        (cbor::uint(1), cbor::int(-8)),
        (cbor::text("address"), cbor::bytes(address)),
    ])
}

/// `["Signature1", protected, h'', payload]`, what the key signs.
fn sig_structure(protected: &[u8], payload: &[u8]) -> Vec<u8> {
    cbor::array(&[
        cbor::text("Signature1"),
        cbor::bytes(protected),
        cbor::bytes(&[]),
        cbor::bytes(payload),
    ])
}

/// The key hash that signs for `address`: its payment key's, or a reward
/// address's stake key's, as CIP-30's `signData` takes them; `None` where
/// a script stands there.
fn signing_key_hash(address: &[u8]) -> Option<[u8; 28]> {
    match CardanoAddress::read(address).ok()?.credential()? {
        Credential::Key(hash) => Some(hash),
        Credential::Script(_) => None,
    }
}

/// Whether `address` signs with a payment key at all.
pub(super) fn signs(address: &str) -> bool {
    crate::derivation::cardano::decode_cardano_addr_bytes(address)
        .is_ok_and(|bytes| signing_key_hash(&bytes).is_some())
}

pub(super) fn sign(key: &[u8; 64], address: &str, message: &str) -> Result<String, SendError> {
    let address = crate::derivation::cardano::decode_cardano_addr_bytes(address)
        .map_err(|e| SendError::Invalid(e.to_string().into()))?;
    let (signature, key) = sign_data(key, &address, message.as_bytes())?;
    // CIP-30's DataSignature, signature first.
    Ok(format!(r#"{{"signature":"{signature}","key":"{key}"}}"#))
}

/// CIP-30's `signData` of `payload` by `address`, its raw bytes: the
/// COSE_Sign1 and the COSE_Key, each hex. `key` is the key the address
/// names: its payment key, or a reward address's stake key.
pub(crate) fn sign_data(
    key: &[u8; 64],
    address: &[u8],
    payload: &[u8],
) -> Result<(String, String), SendError> {
    let public = crate::derivation::ed25519_extended::public_key(key)
        .map_err(|e| SendError::Invalid(e.to_string().into()))?;
    if signing_key_hash(address) != Some(verification_key_hash(&public)) {
        return Err(SendError::Invalid(
            "This key is not the address's payment key".into(),
        ));
    }
    let protected = protected(address);
    let signature = crate::derivation::ed25519_extended::sign(
        key,
        &public,
        &sig_structure(&protected, payload),
    )?;
    let sign1 = cbor::array(&[
        cbor::bytes(&protected),
        // The payload is the message itself.
        cbor::map(&[(cbor::text("hashed"), cbor::boolean(false))]),
        cbor::bytes(payload),
        cbor::bytes(&signature),
    ]);
    let cose_key = cbor::map(&[
        // The key's type, OKP.
        (cbor::uint(1), cbor::uint(1)),
        // Its algorithm, EdDSA.
        (cbor::uint(3), cbor::int(-8)),
        // Its curve, Ed25519.
        (cbor::int(-1), cbor::uint(6)),
        (cbor::int(-2), cbor::bytes(&public)),
    ]);
    Ok((hex::encode(sign1), hex::encode(cose_key)))
}

pub(super) fn verify(address: &str, message: &str, signature: &str) -> bool {
    verified(address, message, signature).unwrap_or(false)
}

fn verified(address: &str, message: &str, signature: &str) -> Option<bool> {
    use ciborium::Value;
    let address = crate::derivation::cardano::decode_cardano_addr_bytes(address).ok()?;
    let object: serde_json::Value = serde_json::from_str(signature).ok()?;
    let decode = |field: &str| -> Option<Value> {
        let bytes = hex::decode(object.get(field)?.as_str()?).ok()?;
        ciborium::from_reader(bytes.as_slice()).ok()
    };
    let entry = |map: &[(Value, Value)], key: Value| {
        map.iter().find(|(k, _)| *k == key).map(|(_, v)| v.clone())
    };
    let Value::Map(cose_key) = decode("key")? else {
        return None;
    };
    let public: [u8; 32] = entry(&cose_key, Value::from(-2))?
        .into_bytes()
        .ok()?
        .try_into()
        .ok()?;
    if entry(&cose_key, Value::from(1)) != Some(Value::from(1))
        || entry(&cose_key, Value::from(3)) != Some(Value::from(-8))
        || signing_key_hash(&address) != Some(verification_key_hash(&public))
    {
        return Some(false);
    }
    let sign1 = match decode("signature")? {
        Value::Tag(18, inner) => *inner,
        value => value,
    };
    let Value::Array(parts) = sign1 else {
        return None;
    };
    let [protected, unprotected, payload, signature] = parts.as_slice() else {
        return None;
    };
    let protected = protected.as_bytes()?;
    let Value::Map(headers) = ciborium::from_reader::<Value, _>(protected.as_slice()).ok()? else {
        return None;
    };
    let hashed = unprotected
        .as_map()
        .and_then(|map| entry(map, Value::from("hashed")))
        .is_some_and(|hashed| hashed == Value::from(true));
    Some(
        !hashed
            && entry(&headers, Value::from(1)) == Some(Value::from(-8))
            && entry(&headers, Value::from("address")) == Some(Value::Bytes(address))
            && payload
                .as_bytes()
                .is_some_and(|payload| payload == message.as_bytes())
            && ed25519_verify(
                &public,
                &sig_structure(protected, message.as_bytes()),
                signature.as_bytes()?,
            ),
    )
}
