//! NEAR send: BORSH-encoded Transfer, FunctionCall and DeleteKey
//! transaction builders and Ed25519 signer.

use crate::send::error::SendError;
use crate::send::keys::Ed25519Seed;

pub(crate) fn nep141_transfer_args(receiver: &str, amount: u128) -> Result<Vec<u8>, SendError> {
    Ok(serde_json::to_vec(
        &serde_json::json!({"receiver_id":receiver,"amount":amount.to_string()}),
    )?)
}

/// NEP-145 `storage_deposit` registering `account` and nothing more.
pub(crate) fn nep145_registration_args(account: &str) -> Result<Vec<u8>, SendError> {
    Ok(serde_json::to_vec(
        &serde_json::json!({"account_id":account,"registration_only":true}),
    )?)
}

/// NEP-145 `storage_unregister`'s method and arguments. The arguments are
/// empty, so `force` is never passed: a contract still holding the account's
/// tokens refuses rather than burns them.
pub(crate) const STORAGE_UNREGISTER: &str = "storage_unregister";
pub(crate) const STORAGE_UNREGISTER_ARGS: &[u8] = b"{}";

/// One FunctionCall action: a contract method, its JSON arguments, the gas
/// it may burn and the yoctoNEAR it attaches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NearFunctionCall {
    pub method: &'static str,
    pub args: Vec<u8>,
    pub gas: u64,
    pub deposit: u128,
}

/// A NEP-141 transfer's actions, to the token contract: when the token has
/// not registered `receiver`, `storage_deposit` registering it with
/// `registration` yoctoNEAR first — a standard token refuses a transfer to an
/// account it has not registered, after the gas is spent — then
/// `ft_transfer` with the one yoctoNEAR it requires.
pub(crate) fn nep141_transfer_calls(
    receiver: &str,
    amount: u128,
    registration: Option<u128>,
    gas: u64,
) -> Result<Vec<NearFunctionCall>, SendError> {
    let mut calls = Vec::with_capacity(2);
    if let Some(deposit) = registration {
        calls.push(NearFunctionCall {
            method: "storage_deposit",
            args: nep145_registration_args(receiver)?,
            gas,
            deposit,
        });
    }
    calls.push(NearFunctionCall {
        method: "ft_transfer",
        args: nep141_transfer_args(receiver, amount)?,
        gas,
        deposit: 1,
    });
    Ok(calls)
}

// ── NEAR transactions in Borsh

/// A transaction as its key signs it: who sends it, with which key and
/// nonce, to which account, the block it references, and its actions.
fn borsh_transaction(
    signer: &str,
    public_key: &[u8; 32],
    nonce: u64,
    receiver: &str,
    block_hash: &[u8; 32],
    actions: &[Vec<u8>],
) -> Vec<u8> {
    let mut out = Vec::new();
    borsh_bytes(&mut out, signer.as_bytes());
    out.push(0); // PublicKey::ED25519
    out.extend_from_slice(public_key);
    out.extend_from_slice(&nonce.to_le_bytes());
    borsh_bytes(&mut out, receiver.as_bytes());
    out.extend_from_slice(block_hash);
    out.extend_from_slice(&(actions.len() as u32).to_le_bytes());
    for action in actions {
        out.extend_from_slice(action);
    }
    out
}

/// `Action::Transfer`.
fn borsh_transfer(deposit: u128) -> Vec<u8> {
    let mut out = vec![3];
    out.extend_from_slice(&deposit.to_le_bytes());
    out
}

/// `Action::FunctionCall`.
fn borsh_function_call(method: &str, args: &[u8], gas: u64, deposit: u128) -> Vec<u8> {
    let mut out = vec![2];
    borsh_bytes(&mut out, method.as_bytes());
    borsh_bytes(&mut out, args);
    out.extend_from_slice(&gas.to_le_bytes());
    out.extend_from_slice(&deposit.to_le_bytes());
    out
}

/// `Action::DeleteKey` of an Ed25519 key.
fn borsh_delete_key(key: &[u8; 32]) -> Vec<u8> {
    let mut out = vec![6, 0];
    out.extend_from_slice(key);
    out
}

/// A string or a `Vec<u8>`: its length, then its bytes.
fn borsh_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

/// `message` signed by `key`, which has to be `public_key`'s, and the hash
/// it lands under. Refused unless `message` is `fields`, what the prepared
/// transaction's own fields encode to.
fn sign_message(
    message: &[u8],
    fields: &[u8],
    public_key: &[u8; 32],
    key: &Ed25519Seed,
) -> Result<(Vec<u8>, String), SendError> {
    use sha2::{Digest, Sha256};
    key.require_public_key(public_key)?;
    if message != fields {
        return Err(SendError::invalid(
            "NEAR call fields differ from the reviewed message",
        ));
    }
    let digest = Sha256::digest(message);
    let mut signed = message.to_vec();
    signed.push(0); // Signature::ED25519
    signed.extend(key.sign(&digest));
    Ok((signed, bs58::encode(digest).into_string()))
}

/// The token a transfer sends, through its contract's calls.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct PreparedNearToken {
    pub contract: String,
    /// The gas each call may burn.
    pub gas: u64,
    /// The yoctoNEAR deposited to register the recipient with the token
    /// first; `None` when the token has registered it.
    #[serde(with = "crate::amount::units_u128::option")]
    pub registration_deposit: Option<u128>,
}

/// A transfer of NEAR, or of a NEP-141 token.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct PreparedNearTransfer {
    pub signer: String,
    pub public_key: [u8; 32],
    pub nonce: u64,
    pub recipient: String,
    /// In yoctoNEAR, or the token's smallest unit.
    #[serde(with = "crate::amount::units_u128")]
    pub amount: u128,
    /// `None` when NEAR itself is sent.
    pub token: Option<PreparedNearToken>,
    pub block_hash: [u8; 32],
    pub message: Vec<u8>,
    /// The most the network charges, in yoctoNEAR; a registration deposit
    /// comes on top.
    #[serde(with = "crate::amount::units_u128")]
    pub fee_budget: u128,
}

impl PreparedNearTransfer {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prepare(
        signer: &str,
        public_key: [u8; 32],
        nonce: u64,
        recipient: &str,
        amount: u128,
        token: Option<PreparedNearToken>,
        block_hash: [u8; 32],
        fee_budget: u128,
    ) -> Result<Self, SendError> {
        let mut prepared = Self {
            signer: signer.into(),
            public_key,
            nonce,
            recipient: recipient.into(),
            amount,
            token,
            block_hash,
            message: Vec::new(),
            fee_budget,
        };
        prepared.message = prepared.encode()?;
        Ok(prepared)
    }

    /// What its fields encode to.
    fn encode(&self) -> Result<Vec<u8>, SendError> {
        let (receiver, actions) = match &self.token {
            None => (&self.recipient, vec![borsh_transfer(self.amount)]),
            Some(token) => (
                &token.contract,
                nep141_transfer_calls(
                    &self.recipient,
                    self.amount,
                    token.registration_deposit,
                    token.gas,
                )?
                .iter()
                .map(|call| borsh_function_call(call.method, &call.args, call.gas, call.deposit))
                .collect(),
            ),
        };
        Ok(borsh_transaction(
            &self.signer,
            &self.public_key,
            self.nonce,
            receiver,
            &self.block_hash,
            &actions,
        ))
    }

    /// Whether the message signed is exactly the transfer its fields state.
    pub(crate) fn is_exact(&self) -> bool {
        self.encode().is_ok_and(|fields| fields == self.message)
    }

    pub(crate) fn sign(&self, key: &Ed25519Seed) -> Result<(Vec<u8>, String), SendError> {
        sign_message(&self.message, &self.encode()?, &self.public_key, key)
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct PreparedNearFunctionCall {
    pub signer: String,
    pub public_key: [u8; 32],
    pub nonce: u64,
    pub receiver: String,
    pub method: String,
    pub args: Vec<u8>,
    pub gas: u64,
    #[serde(with = "crate::amount::units_u128")]
    pub deposit: u128,
    pub block_hash: [u8; 32],
    pub message: Vec<u8>,
    #[serde(with = "crate::amount::units_u128")]
    pub fee_budget: u128,
}
impl PreparedNearFunctionCall {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prepare(
        signer: &str,
        public_key: [u8; 32],
        nonce: u64,
        receiver: &str,
        method: &str,
        args: Vec<u8>,
        gas: u64,
        deposit: u128,
        block_hash: [u8; 32],
    ) -> Self {
        let mut prepared = Self {
            signer: signer.into(),
            public_key,
            nonce,
            receiver: receiver.into(),
            method: method.into(),
            args,
            gas,
            deposit,
            block_hash,
            message: Vec::new(),
            fee_budget: 0,
        };
        prepared.message = prepared.encode();
        prepared
    }

    /// What its fields encode to.
    fn encode(&self) -> Vec<u8> {
        borsh_transaction(
            &self.signer,
            &self.public_key,
            self.nonce,
            &self.receiver,
            &self.block_hash,
            &[borsh_function_call(
                &self.method,
                &self.args,
                self.gas,
                self.deposit,
            )],
        )
    }

    /// `storage_unregister` on `contract`, unregistering the signer with the
    /// one yoctoNEAR NEP-145 requires; `fee_budget` is the most it costs.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn storage_unregister(
        signer: &str,
        public_key: [u8; 32],
        nonce: u64,
        contract: &str,
        gas: u64,
        block_hash: [u8; 32],
        fee_budget: u128,
    ) -> Self {
        let mut prepared = Self::prepare(
            signer,
            public_key,
            nonce,
            contract,
            STORAGE_UNREGISTER,
            STORAGE_UNREGISTER_ARGS.to_vec(),
            gas,
            1,
            block_hash,
        );
        prepared.fee_budget = fee_budget;
        prepared
    }

    /// Whether this is exactly `signer` unregistering itself from
    /// `contract`: no other method, arguments or deposit.
    pub(crate) fn is_storage_unregister(&self, signer: &str, contract: &str) -> bool {
        self.signer == signer
            && self.receiver == contract
            && self.method == STORAGE_UNREGISTER
            && self.args == STORAGE_UNREGISTER_ARGS
            && self.deposit == 1
    }

    pub(crate) fn sign(&self, key: &Ed25519Seed) -> Result<(Vec<u8>, String), SendError> {
        sign_message(&self.message, &self.encode(), &self.public_key, key)
    }
}

/// A transaction deleting one of the signer's access keys: its own receiver,
/// one `DeleteKey` action.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct PreparedNearDeleteKey {
    pub signer: String,
    pub public_key: [u8; 32],
    pub nonce: u64,
    pub deleted_key: [u8; 32],
    pub block_hash: [u8; 32],
    pub message: Vec<u8>,
    /// The most the transaction costs, in yoctoNEAR.
    #[serde(with = "crate::amount::units_u128")]
    pub fee_budget: u128,
}

impl PreparedNearDeleteKey {
    pub(crate) fn prepare(
        signer: &str,
        public_key: [u8; 32],
        nonce: u64,
        deleted_key: [u8; 32],
        block_hash: [u8; 32],
        fee_budget: u128,
    ) -> Result<Self, SendError> {
        let mut prepared = Self {
            signer: signer.into(),
            public_key,
            nonce,
            deleted_key,
            block_hash,
            message: Vec::new(),
            fee_budget,
        };
        prepared.message = prepared.encode()?;
        Ok(prepared)
    }

    /// What its fields encode to: the account deletes its own key, so it is
    /// the receiver.
    fn encode(&self) -> Result<Vec<u8>, SendError> {
        if self.deleted_key == self.public_key {
            return Err(SendError::invalid(
                "NEAR: a transaction cannot delete the key that signs it",
            ));
        }
        Ok(borsh_transaction(
            &self.signer,
            &self.public_key,
            self.nonce,
            &self.signer,
            &self.block_hash,
            &[borsh_delete_key(&self.deleted_key)],
        ))
    }

    pub(crate) fn sign(&self, key: &Ed25519Seed) -> Result<(Vec<u8>, String), SendError> {
        sign_message(&self.message, &self.encode()?, &self.public_key, key)
    }
}

#[cfg(test)]
mod protocol_tests {
    use super::*;

    /// A case's text in near-transactions.json, or the text every case shares.
    fn case_text(near: &serde_json::Value, case: &str, key: &str) -> String {
        let value = near[case].get(key).unwrap_or(&near[key]);
        value.as_str().unwrap().to_string()
    }

    #[test]
    fn near_transactions_match_official_sdk_vectors() {
        let near: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/fixtures/near-transactions.json"))
                .unwrap();
        let public: [u8; 32] = hex::decode(near["public_key"].as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap();
        let seed = Ed25519Seed::from_hex(near["seed"].as_str().unwrap()).unwrap();
        let token = |contract: &str, gas, registration_deposit| PreparedNearToken {
            contract: contract.into(),
            gas,
            registration_deposit,
        };
        let transfer = PreparedNearTransfer::prepare(
            "alice.near",
            public,
            42,
            "token.near",
            123456789,
            None,
            [2; 32],
            0,
        )
        .unwrap();
        let call = PreparedNearTransfer::prepare(
            "alice.near",
            public,
            42,
            "bob.near",
            123456,
            Some(token("token.near", 30_000_000_000_000, None)),
            [2; 32],
            0,
        )
        .unwrap();
        for (prepared, vector) in [
            (&transfer, &near["transfer"]),
            (&call, &near["function_call"]),
        ] {
            let (raw, hash) = prepared.sign(&seed).unwrap();
            assert_eq!(hex::encode(&raw), vector["signed_hex"].as_str().unwrap());
            assert_eq!(hash, vector["hash"].as_str().unwrap());
        }
        // DeleteKey as @near-js/transactions builds and signs it.
        let text = |key: &str| case_text(&near, "delete_key", key);
        let bytes32 =
            |key: &str| -> [u8; 32] { hex::decode(text(key)).unwrap().try_into().unwrap() };
        let deleted: [u8; 32] = bs58::decode(text("deleted_key").strip_prefix("ed25519:").unwrap())
            .into_vec()
            .unwrap()
            .try_into()
            .unwrap();
        let prepared = PreparedNearDeleteKey::prepare(
            &text("signer"),
            bytes32("public_key"),
            near["nonce"].as_u64().unwrap(),
            deleted,
            bytes32("block_hash"),
            0,
        )
        .unwrap();
        let (raw, hash) = prepared.sign(&seed).unwrap();
        assert_eq!(hex::encode(&raw), text("signed_hex"));
        assert_eq!(hash, text("hash"));
        // The signing key cannot delete itself.
        assert!(
            PreparedNearDeleteKey::prepare(
                "alice.near",
                bytes32("public_key"),
                1,
                bytes32("public_key"),
                [2; 32],
                0
            )
            .is_err()
        );
        // A transfer to an account the token has not registered, and to
        // one it has, as @near-js/transactions builds and signs them.
        let registration = &near["token_registration"];
        let text = |key: &str| case_text(&near, "token_registration", key);
        let deposit: u128 = text("registration_deposit").parse().unwrap();
        for (case, registration_deposit) in [("registered", None), ("unregistered", Some(deposit))]
        {
            let (raw, hash) = PreparedNearTransfer::prepare(
                &text("signer"),
                public,
                near["nonce"].as_u64().unwrap(),
                &text("recipient"),
                text("amount").parse().unwrap(),
                Some(token(
                    &text("token"),
                    text("gas").parse().unwrap(),
                    registration_deposit,
                )),
                hex::decode(text("block_hash")).unwrap().try_into().unwrap(),
                0,
            )
            .unwrap()
            .sign(&seed)
            .unwrap();
            assert_eq!(
                hex::encode(&raw),
                registration[case]["signed_hex"].as_str().unwrap(),
                "{case}"
            );
            assert_eq!(hash, registration[case]["hash"].as_str().unwrap());
        }
        // storage_unregister as @near-js/transactions builds and signs it:
        // empty arguments, one yoctoNEAR.
        let text = |key: &str| case_text(&near, "storage_unregister", key);
        let prepared = PreparedNearFunctionCall::storage_unregister(
            &text("signer"),
            hex::decode(text("public_key")).unwrap().try_into().unwrap(),
            near["nonce"].as_u64().unwrap(),
            &text("token"),
            text("gas").parse().unwrap(),
            hex::decode(text("block_hash")).unwrap().try_into().unwrap(),
            0,
        );
        assert!(prepared.is_storage_unregister(&text("signer"), &text("token")));
        assert!(!prepared.is_storage_unregister(&text("signer"), "other.near"));
        let (raw, hash) = prepared.sign(&seed).unwrap();
        assert_eq!(hex::encode(&raw), text("signed_hex"));
        assert_eq!(hash, text("hash"));
        // A call with `force`, or with no deposit, is not the reviewed one.
        for altered in [
            PreparedNearFunctionCall {
                args: br#"{"force":true}"#.to_vec(),
                ..prepared.clone()
            },
            PreparedNearFunctionCall {
                deposit: 0,
                ..prepared.clone()
            },
        ] {
            assert!(!altered.is_storage_unregister(&text("signer"), &text("token")));
            assert!(altered.sign(&seed).is_err());
        }
    }

    /// A transfer is signed only by its own key, and only as its fields
    /// state it.
    #[test]
    fn a_transfer_signs_only_the_message_its_fields_state() {
        let seed = Ed25519Seed::from_hex(&"01".repeat(32)).unwrap();
        let prepare = |public_key| {
            PreparedNearTransfer::prepare(
                "alice.near",
                public_key,
                42,
                "bob.near",
                1,
                None,
                [2; 32],
                0,
            )
            .unwrap()
        };
        assert!(prepare([9; 32]).sign(&seed).is_err());
        let prepared = prepare(seed.public_key());
        assert!(prepared.is_exact() && prepared.sign(&seed).is_ok());
        for altered in [
            PreparedNearTransfer {
                recipient: "mallory.near".into(),
                ..prepared.clone()
            },
            PreparedNearTransfer {
                amount: 2,
                ..prepared.clone()
            },
            PreparedNearTransfer {
                token: Some(PreparedNearToken {
                    contract: "bob.near".into(),
                    gas: 1,
                    registration_deposit: None,
                }),
                ..prepared.clone()
            },
        ] {
            assert!(!altered.is_exact());
            assert!(altered.sign(&seed).is_err());
        }
    }
}
