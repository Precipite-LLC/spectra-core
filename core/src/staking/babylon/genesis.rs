//! A sign document Babylon's own dapp has a Babylon Genesis wallet sign: its
//! body and signer info decoded, held to the network, the signer and the
//! messages that dapp sends, and signed as the bytes it gave. A document
//! that does not encode back to its own bytes says something unread, so it
//! is refused, as is a message of any other type.

use secp256k1::{PublicKey, Secp256k1, SecretKey};

use super::registration::MSG_CREATE_BTC_DELEGATION;
use crate::registry::Chain;
use crate::send::cosmos::{
    BTC_STAKER, MSG_WITHDRAW_REWARD, SIGN_MODE_DIRECT, proto, sign_document,
};
use crate::send::error::SendError;

/// The network a document is for.
const CHAIN: Chain = Chain::Babylon;

const MSG_WRAPPED_DELEGATE: &str = "/babylon.epoching.v1.MsgWrappedDelegate";
const MSG_WRAPPED_UNDELEGATE: &str = "/babylon.epoching.v1.MsgWrappedUndelegate";
const MSG_WITHDRAW_DELEGATOR_REWARD: &str =
    "/cosmos.distribution.v1beta1.MsgWithdrawDelegatorReward";

/// The most messages one document holds.
const MOST_MESSAGES: usize = 20;

/// `cosmos.staking.v1beta1.MsgDelegate`, and `MsgUndelegate`, written alike.
#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct Delegation {
    #[prost(string, tag = "1")]
    pub delegator_address: String,
    #[prost(string, tag = "2")]
    pub validator_address: String,
    #[prost(message, optional, tag = "3")]
    pub amount: Option<proto::Coin>,
}

/// `babylon.epoching.v1.MsgWrappedDelegate`, and `MsgWrappedUndelegate`.
#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct WrappedDelegation {
    #[prost(message, optional, tag = "1")]
    pub msg: Option<Delegation>,
}

/// `cosmos.distribution.v1beta1.MsgWithdrawDelegatorReward`.
#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct WithdrawDelegatorReward {
    #[prost(string, tag = "1")]
    pub delegator_address: String,
    #[prost(string, tag = "2")]
    pub validator_address: String,
}

/// What a message of the dapp's does, by the signer for itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GenesisMessage {
    /// Registers a Bitcoin stake: a `MsgCreateBTCDelegation`'s bytes, which
    /// [`check_registration`](super::dapp::check_registration) holds to its rules.
    RegisterStake(Vec<u8>),
    /// Withdraws what the signer's Bitcoin stakes earned.
    ClaimStakeRewards,
    /// Stakes the network's own coin with a validator, or takes it back.
    Delegate {
        validator: String,
        amount: u128,
    },
    Undelegate {
        validator: String,
        amount: u128,
    },
    /// Withdraws what a stake of its own coin earned with a validator.
    ClaimDelegationRewards {
        validator: String,
    },
}

/// A document read and found to be the dapp's.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DappDocument {
    document: proto::SignDoc,
    public_key: PublicKey,
    pub messages: Vec<GenesisMessage>,
    pub memo: String,
    /// What it pays, in the network's base units.
    pub fee: u128,
}

fn unread() -> SendError {
    SendError::invalid(
        "The page's transaction holds what Spectra does not read, so it does not sign it.",
    )
}

/// `bytes` as a message that encodes back to them.
fn decoded<M: prost::Message + Default>(bytes: &[u8]) -> Result<M, SendError> {
    M::decode(bytes)
        .ok()
        .filter(|read| read.encode_to_vec() == bytes)
        .ok_or_else(unread)
}

/// An amount above zero of the network's own coin.
fn coin(coin: &proto::Coin) -> Result<u128, SendError> {
    let denom = CHAIN.cosmos_network()?.denom;
    coin.amount
        .parse::<u128>()
        .ok()
        .filter(|amount| coin.denom == denom && *amount > 0 && amount.to_string() == coin.amount)
        .ok_or_else(|| {
            SendError::refused(
                "Spectra signs amounts of %@ alone for this page.",
                [CHAIN.coin_symbol()],
            )
        })
}

impl DappDocument {
    /// Read `document`, asked of the address `signer`.
    pub(crate) fn read(document: proto::SignDoc, signer: &str) -> Result<Self, SendError> {
        let network = CHAIN.cosmos_network()?;
        if document.chain_id != network.chain_id {
            return Err(SendError::invalid(
                "The page's transaction is for another network.",
            ));
        }
        let body: proto::TxBody = decoded(&document.body_bytes)?;
        let info: proto::AuthInfo = decoded(&document.auth_info_bytes)?;
        let ([signs], Some(fee)) = (info.signer_infos.as_slice(), &info.fee) else {
            return Err(unread());
        };
        let key = signs
            .public_key
            .as_ref()
            .filter(|key| key.type_url == network.key.type_url())
            .and_then(|key| decoded::<proto::PubKey>(&key.value).ok())
            .and_then(|key| PublicKey::from_slice(&key.key).ok())
            .filter(|key| {
                crate::derivation::cosmos::address_from_public_key(CHAIN, key)
                    .is_ok_and(|address| address == signer)
            });
        let direct = signs
            .mode_info
            .as_ref()
            .and_then(|mode| mode.single.as_ref())
            .is_some_and(|single| single.mode == SIGN_MODE_DIRECT);
        let Some(public_key) = key.filter(|_| direct) else {
            return Err(SendError::invalid(
                "The page's transaction is not signed by the Babylon Genesis wallet it is connected to.",
            ));
        };
        let paid = match fee.amount.as_slice() {
            [] => 0,
            [paid] => coin(paid)?,
            _ => return Err(unread()),
        };
        if body.messages.is_empty() || body.messages.len() > MOST_MESSAGES {
            return Err(unread());
        }
        let messages = body
            .messages
            .iter()
            .map(|message| read_message(message, signer))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            document,
            public_key,
            messages,
            memo: body.memo,
            fee: paid,
        })
    }

    /// The signature over the document as the page gave it, refused unless
    /// `key` is the one it names.
    pub(crate) fn sign(&self, key: &SecretKey) -> Result<[u8; 64], SendError> {
        if PublicKey::from_secret_key(&Secp256k1::signing_only(), key) != self.public_key {
            return Err(SendError::invalid(
                "Cosmos sender does not match the signing key",
            ));
        }
        sign_document(CHAIN, &self.document, key)
    }
}

fn read_message(message: &proto::Any, signer: &str) -> Result<GenesisMessage, SendError> {
    let own = |address: &str| {
        if address == signer {
            Ok(())
        } else {
            Err(SendError::invalid(
                "The page's transaction acts for another address than the wallet's.",
            ))
        }
    };
    let delegation = |bytes: &[u8]| -> Result<(String, u128), SendError> {
        let held = decoded::<WrappedDelegation>(bytes)?
            .msg
            .ok_or_else(unread)?;
        own(&held.delegator_address)?;
        let amount = coin(held.amount.as_ref().ok_or_else(unread)?)?;
        Ok((held.validator_address, amount))
    };
    match message.type_url.as_str() {
        MSG_CREATE_BTC_DELEGATION => Ok(GenesisMessage::RegisterStake(message.value.clone())),
        MSG_WITHDRAW_REWARD => {
            let claim: proto::MsgWithdrawReward = decoded(&message.value)?;
            own(&claim.address)?;
            if claim.r#type != BTC_STAKER {
                return Err(unread());
            }
            Ok(GenesisMessage::ClaimStakeRewards)
        }
        MSG_WRAPPED_DELEGATE => {
            let (validator, amount) = delegation(&message.value)?;
            Ok(GenesisMessage::Delegate { validator, amount })
        }
        MSG_WRAPPED_UNDELEGATE => {
            let (validator, amount) = delegation(&message.value)?;
            Ok(GenesisMessage::Undelegate { validator, amount })
        }
        MSG_WITHDRAW_DELEGATOR_REWARD => {
            let claim: WithdrawDelegatorReward = decoded(&message.value)?;
            own(&claim.delegator_address)?;
            Ok(GenesisMessage::ClaimDelegationRewards {
                validator: claim.validator_address,
            })
        }
        other => Err(SendError::refused(
            "Spectra does not sign %@ for a page.",
            [other],
        )),
    }
}

#[cfg(test)]
#[path = "genesis_tests.rs"]
mod tests;
