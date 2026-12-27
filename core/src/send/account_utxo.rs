//! A transparent transfer spent from a wallet account's addresses, as it is
//! reviewed: each input with the source address whose key signs it, the
//! exact outputs, the fee, and the facts its network's signer needs. Signing
//! changes nothing of it: the keys are each input's own, checked against the
//! script the input pays.

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::legacy_p2pkh::LegacyHash;
use super::payload::SignedPayload;
use super::stages::UtxoPreparedInput;
use super::zcash::ZcashNetworkUpgrade;
use crate::derivation::utxo_address::parse_utxo_address;
use crate::registry::{Chain, cash_token};
use crate::send::error::SendError;

/// How a network serializes and signs an account transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum AccountProtocol {
    /// Bitcoin's own transaction and signature hashes, which Qtum, Fractal
    /// Bitcoin and DigiByte keep: version 2, every input signalling
    /// replace-by-fee, P2PKH, nested and native P2WPKH and Taproot key-path
    /// inputs.
    Bitcoin,
    /// Version-1 P2PKH under the legacy hash (Dogecoin, Dash), BIP143 with
    /// SIGHASH_FORKID (Bitcoin SV, Bitcoin Gold, eCash) or that with
    /// SIGHASH_UTXOS (Bitcoin Cash).
    LegacyP2pkh { hash: LegacyHash },
    /// Zcash's transparent V5 transaction, mined below `expiry_height` under
    /// the network upgrade it was reviewed in.
    Zcash {
        expiry_height: u32,
        upgrade: ZcashNetworkUpgrade,
    },
    /// Decred's regular-tree transaction.
    Decred,
    /// Kaspa's version-0 transaction of Schnorr P2PK inputs.
    Kaspa,
}

impl AccountProtocol {
    /// The protocol `chain`'s account transfers use, with what is fixed for
    /// the network; Zcash's expiry and upgrade come from the network at build.
    pub(crate) fn for_chain(chain: Chain) -> Result<Self, SendError> {
        use crate::registry::UtxoTransfer;
        Ok(match chain.utxo_transfer() {
            Some(UtxoTransfer::Bitcoin) => Self::Bitcoin,
            Some(UtxoTransfer::LegacyP2pkh) => Self::LegacyP2pkh {
                hash: LegacyHash::All,
            },
            Some(UtxoTransfer::ForkId(_)) if chain.signs_spent_outputs() => Self::LegacyP2pkh {
                hash: LegacyHash::ForkIdUtxos,
            },
            Some(UtxoTransfer::ForkId(fork_id)) => Self::LegacyP2pkh {
                hash: LegacyHash::ForkId(fork_id),
            },
            Some(UtxoTransfer::Decred) => Self::Decred,
            Some(UtxoTransfer::Kaspa) => Self::Kaspa,
            // Zcash's comes from the network at build; Litecoin and Peercoin
            // build with stages of their own.
            Some(UtxoTransfer::Zcash | UtxoTransfer::Litecoin | UtxoTransfer::Peercoin) | None => {
                return Err(SendError::Invalid(
                    "This network has no account transfer protocol".into(),
                ));
            }
        })
    }
}

/// A reviewed transfer: the recipient's output first, then any change back
/// to the wallet's own address.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PreparedAccountTransfer {
    pub inputs: Vec<UtxoPreparedInput>,
    pub outputs: Vec<(Vec<u8>, u64)>,
    pub fee: u64,
    pub protocol: AccountProtocol,
    /// The outputs paying a silent payment address, in output order: each
    /// holds [`super::silent_payment::PENDING_OUTPUT`] until signing derives
    /// its key from the inputs'.
    pub silent_payments: Vec<SilentPaymentOutput>,
}

/// An output paying a silent payment address (BIP-352).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SilentPaymentOutput {
    pub output: usize,
    pub address: String,
}

/// What signing produced: the payload broadcast takes, and the transaction
/// hash where it is known before the network says.
pub(crate) struct SignedAccountTransfer {
    pub payload: super::payload::SignedPayload,
    pub transaction_hash: Option<String>,
}

/// The newest of the blocks coins were confirmed in; `None` where the
/// indexer names no block of one of them.
pub(crate) fn newest_block(heights: impl IntoIterator<Item = Option<u64>>) -> Option<u64> {
    heights
        .into_iter()
        .collect::<Option<Vec<_>>>()?
        .into_iter()
        .max()
}

/// The networks beside `chain` a transaction paying `outputs` is valid on,
/// where the newest coin it spends was confirmed in block `newest`: those
/// that hold every one of its coins ([`Chain::networks_sharing`]) and take
/// its outputs, which Bitcoin SV does of none that pays P2SH
/// (`bad-txns-vout-p2sh`). A coin of no known block may be as old as any.
pub(crate) fn valid_beside<'a>(
    chain: Chain,
    newest: Option<u64>,
    outputs: impl IntoIterator<Item = &'a [u8]>,
) -> Vec<Chain> {
    let pays_p2sh = outputs
        .into_iter()
        .any(|script| bitcoin::Script::from_bytes(script).is_p2sh());
    chain
        .networks_sharing(newest.unwrap_or(0))
        .iter()
        .copied()
        .filter(|network| !(pays_p2sh && *network == Chain::BitcoinSV))
        .collect()
}

impl PreparedAccountTransfer {
    /// The networks beside `chain` the transfer is valid on: none where its
    /// signatures commit every output it spends, however old those are.
    pub(crate) fn valid_beside(&self, chain: Chain) -> Vec<Chain> {
        if chain.signs_spent_outputs() {
            return Vec::new();
        }
        valid_beside(
            chain,
            newest_block(self.inputs.iter().map(|input| input.height)),
            self.outputs.iter().map(|(script, _)| script.as_slice()),
        )
    }

    /// The transfer's own arithmetic: inputs on distinct outpoints, each
    /// paying its source's script, and the inputs' total exactly the outputs'
    /// plus the fee; of CashTokens, which pay no fee, the inputs' exactly the
    /// outputs', and no NFT.
    pub(crate) fn validate(&self) -> Result<(), SendError> {
        if self.inputs.is_empty() || self.outputs.is_empty() {
            return Err(SendError::Invalid(
                "transfer must have inputs and outputs".into(),
            ));
        }
        let carries_tokens = matches!(
            self.protocol,
            AccountProtocol::LegacyP2pkh {
                hash: LegacyHash::ForkIdUtxos
            }
        );
        let mut outpoints = std::collections::HashSet::new();
        for input in &self.inputs {
            if !input.pays_source(carries_tokens)
                || !outpoints.insert((&input.utxo.txid, input.utxo.vout))
            {
                return Err(SendError::Invalid("Invalid prepared input".into()));
            }
        }
        let total_in = self
            .inputs
            .iter()
            .try_fold(0u64, |sum, input| sum.checked_add(input.utxo.value));
        let total_out = self
            .outputs
            .iter()
            .try_fold(self.fee, |sum, (_, value)| sum.checked_add(*value));
        if total_in.is_none() || total_in != total_out {
            return Err(SendError::Invalid(
                "Inputs do not pay the outputs and fee".into(),
            ));
        }
        // Consensus takes a transaction that pays out fewer CashTokens than it
        // spends, which destroys them.
        if carries_tokens {
            let fields = |scripts: Vec<&[u8]>| cash_token::fungible_totals(scripts);
            let spent = fields(
                self.inputs
                    .iter()
                    .map(|input| input.utxo.script_pubkey.as_slice())
                    .collect(),
            );
            let paid = fields(
                self.outputs
                    .iter()
                    .map(|(script, _)| script.as_slice())
                    .collect(),
            );
            if spent.is_none() || spent != paid {
                return Err(SendError::Invalid(
                    "The CashTokens spent are not all paid out".into(),
                ));
            }
        }
        // Exactly the silent payments' outputs wait for their keys, and only
        // Bitcoin's signer derives them.
        let pending = self
            .outputs
            .iter()
            .enumerate()
            .filter(|(_, (script, _))| *script == super::silent_payment::PENDING_OUTPUT)
            .map(|(index, _)| index);
        if !pending.eq(self.silent_payments.iter().map(|payment| payment.output))
            || (!self.silent_payments.is_empty() && self.protocol != AccountProtocol::Bitcoin)
        {
            return Err(SendError::Invalid("Invalid silent payment output".into()));
        }
        Ok(())
    }

    /// Sign with `keys`, one per input in order, on `chain`.
    pub(crate) fn sign(
        &self,
        chain: Chain,
        keys: &[Zeroizing<Vec<u8>>],
    ) -> Result<SignedAccountTransfer, SendError> {
        self.validate()?;
        if keys.len() != self.inputs.len() {
            return Err(SendError::Invalid("one key per input".into()));
        }
        let outputs = self.signed_outputs(chain, keys)?;
        let utxos = self.inputs.iter().map(|input| &input.utxo);
        let raw_hex = |raw: Vec<u8>| {
            let raw = hex::encode(raw);
            SignedAccountTransfer {
                transaction_hash: crate::send::payload::bitcoin_transaction_id(&raw),
                payload: SignedPayload::Hex(raw),
            }
        };
        Ok(match self.protocol {
            AccountProtocol::Bitcoin => raw_hex(super::bitcoin::sign_inputs(
                &utxos
                    .zip(keys)
                    .map(|(utxo, key)| super::bitcoin::SigningInput {
                        utxo,
                        private_key: key,
                    })
                    .collect::<Vec<_>>(),
                &outputs,
                bitcoin::transaction::Version::TWO,
                bitcoin::Sequence::ENABLE_RBF_NO_LOCKTIME,
            )?),
            AccountProtocol::LegacyP2pkh { hash } => raw_hex(super::legacy_p2pkh::sign(
                &utxos
                    .zip(keys)
                    .map(|(utxo, key)| super::legacy_p2pkh::LegacyInput {
                        utxo,
                        private_key: key,
                    })
                    .collect::<Vec<_>>(),
                &self.outputs,
                hash,
                if chain.replaces_by_fee() {
                    bitcoin::Sequence::ENABLE_RBF_NO_LOCKTIME
                } else {
                    bitcoin::Sequence::MAX
                },
            )?),
            AccountProtocol::Zcash {
                expiry_height,
                upgrade,
            } => {
                let utxos: Vec<_> = utxos.cloned().collect();
                let keys: Vec<&[u8]> = keys.iter().map(|key| key.as_slice()).collect();
                let (raw, txid) = super::zcash::sign_transaction(
                    &utxos,
                    &keys,
                    &self.outputs,
                    expiry_height,
                    upgrade,
                )?;
                SignedAccountTransfer {
                    payload: SignedPayload::Hex(hex::encode(raw)),
                    transaction_hash: Some(txid),
                }
            }
            AccountProtocol::Decred => {
                let signed = super::decred::sign(
                    &utxos
                        .zip(keys)
                        .map(|(utxo, key)| super::decred::DecredSigningInput {
                            utxo,
                            private_key: key,
                        })
                        .collect::<Vec<_>>(),
                    &self.outputs,
                )?;
                SignedAccountTransfer {
                    payload: SignedPayload::Hex(hex::encode(signed.raw)),
                    transaction_hash: Some(signed.txid),
                }
            }
            AccountProtocol::Kaspa => {
                let (transaction, txid) = super::kaspa::sign(
                    &utxos
                        .zip(keys)
                        .map(|(utxo, key)| super::kaspa::KaspaSigningInput {
                            utxo,
                            private_key: key,
                        })
                        .collect::<Vec<_>>(),
                    &self.outputs,
                )?;
                SignedAccountTransfer {
                    payload: SignedPayload::Kaspa(transaction),
                    transaction_hash: Some(txid),
                }
            }
        })
    }

    /// The outputs as signed: each silent payment's pending output paying
    /// the Taproot key BIP-352 derives from every input's outpoint and key
    /// (a Taproot input's tweaked output key) and the recipient's keys.
    fn signed_outputs(
        &self,
        chain: Chain,
        keys: &[Zeroizing<Vec<u8>>],
    ) -> Result<Vec<(Vec<u8>, u64)>, SendError> {
        use bitcoin::key::TapTweak;
        use bitcoin::secp256k1::{Keypair, SECP256K1, SecretKey};
        let mut outputs = self.outputs.clone();
        if self.silent_payments.is_empty() {
            return Ok(outputs);
        }
        let recipients = self
            .silent_payments
            .iter()
            .map(|payment| {
                super::silent_payment::parse(chain, &payment.address)
                    .ok_or_else(|| SendError::invalid("Not a silent payment address"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let outpoints: Vec<bitcoin::OutPoint> = self
            .inputs
            .iter()
            .map(|input| bitcoin::OutPoint {
                txid: input.utxo.txid.into(),
                vout: input.utxo.vout,
            })
            .collect();
        let secrets = self
            .inputs
            .iter()
            .zip(keys)
            .map(|(input, key)| {
                let secret = SecretKey::from_slice(key).map_err(SendError::invalid)?;
                let script = bitcoin::Script::from_bytes(&input.utxo.script_pubkey);
                Ok(if script.is_p2tr() {
                    let tweaked = Keypair::from_secret_key(SECP256K1, &secret)
                        .tap_tweak(SECP256K1, None)
                        .to_keypair();
                    (tweaked.secret_key(), true)
                } else {
                    (secret, false)
                })
            })
            .collect::<Result<Vec<_>, SendError>>()?;
        let derived = super::silent_payment::output_keys(&outpoints, &secrets, &recipients)?;
        for (payment, key) in self.silent_payments.iter().zip(derived) {
            outputs[payment.output].0 =
                bitcoin::ScriptBuf::new_p2tr_tweaked(key.dangerous_assume_tweaked()).into_bytes();
        }
        Ok(outputs)
    }
}

/// The script a reviewed transfer pays `address` with, and the address
/// again where it is a silent payment's: on a network that pays them,
/// [`super::silent_payment::PENDING_OUTPUT`], whose key signing derives.
pub(crate) fn payment_script(
    chain: Chain,
    address: &str,
) -> Result<(Vec<u8>, Option<String>), SendError> {
    if super::silent_payment::parse(chain, address).is_some() {
        return Ok((
            super::silent_payment::PENDING_OUTPUT.to_vec(),
            Some(address.trim().to_string()),
        ));
    }
    recipient_script(chain, address).map(|script| (script, None))
}

/// The script an address of a wallet's own account pays, as the account's
/// signer spends it: a key's P2PKH everywhere, its nested and native P2WPKH
/// and its Taproot key path where [`Chain::account_spends_witness`] says,
/// and a Schnorr P2PK on Kaspa. Any other script is refused.
pub(crate) fn source_script(chain: Chain, address: &str) -> Result<Vec<u8>, SendError> {
    use crate::derivation::types::BitcoinScriptType::{self, P2pkh, P2shP2wpkh, P2tr, P2wpkh};
    match chain.mainnet_counterpart() {
        Chain::Zcash => {
            let script = super::zcash_stages::address_script(address, chain)?;
            if script.len() != 25 {
                return Err(SendError::Invalid("Zcash sender must be P2PKH".into()));
            }
            Ok(script)
        }
        Chain::Decred => super::decred::sender_script(chain, address),
        Chain::Kaspa => super::kaspa::sender_script(chain, address),
        _ => {
            let script = parse_utxo_address(chain, address)?.script_pubkey();
            let kind = BitcoinScriptType::from_script(bitcoin::Script::from_bytes(&script));
            let supported = match kind {
                Ok(P2pkh) => true,
                Ok(P2shP2wpkh | P2wpkh) => chain.account_spends_witness(0),
                Ok(P2tr) => chain.account_spends_witness(1),
                Err(_) => false,
            };
            if !supported {
                return Err(SendError::Invalid(
                    "UTXO source script is unsupported by its chain's account signer".into(),
                ));
            }
            Ok(script)
        }
    }
}

/// The script paying `address` on `chain`, refused before any provider read
/// when it is not one of the network's addresses.
pub(crate) fn recipient_script(chain: Chain, address: &str) -> Result<Vec<u8>, SendError> {
    if super::silent_payment::parse(chain, address).is_some() {
        return Err(SendError::invalid(
            "Only a send from one wallet's own keys pays a silent payment address",
        ));
    }
    match chain.mainnet_counterpart() {
        Chain::Zcash => super::zcash_stages::address_script(address, chain),
        Chain::Decred => super::decred::recipient_script(chain, address),
        Chain::Kaspa => super::kaspa::recipient_script(chain, address),
        _ => Ok(parse_utxo_address(chain, address)?.script_pubkey()),
    }
}

#[cfg(test)]
#[path = "tests/account_utxo.rs"]
mod tests;
