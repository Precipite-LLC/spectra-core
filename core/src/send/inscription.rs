//! A BRC-20 transfer inscription: the text the token's indexers read, and
//! the two transactions that inscribe it. The commit pays a Taproot output
//! whose one script holds the text in an Ordinals envelope, and the reveal
//! spends that output by the script, which puts the text on the chain and
//! the inscription on the first satoshi of the reveal's one output, paid
//! back to the address the token is held at.
//!
//! The script's key and the output's internal key are both the output key
//! of that address, so the commit's address follows from the wallet's own
//! address and the text alone, and the wallet's key opens it either way:
//! by the script, or by the output's own key, which takes the coins back
//! without inscribing anything.
//!
//! Every coin the commit spends is a native witness output. Its id then
//! covers no signature, so it, the reveal's id and the inscription's are
//! known when the send is reviewed.

use bitcoin::consensus::encode::serialize_hex;
use bitcoin::hashes::Hash as _;
use bitcoin::key::{Keypair, TapTweak, XOnlyPublicKey};
use bitcoin::opcodes::all::{OP_CHECKSIG, OP_ENDIF, OP_IF, OP_PUSHBYTES_0};
use bitcoin::script::{Builder, PushBytesBuf};
use bitcoin::secp256k1::{Message, SECP256K1, SecretKey};
use bitcoin::sighash::{Prevouts, SighashCache, TapSighashType};
use bitcoin::taproot::{LeafVersion, TapLeafHash, TaprootBuilder, TaprootSpendInfo};
use bitcoin::{Amount, OutPoint, Script, ScriptBuf, Sequence, Transaction, TxIn, TxOut, Witness};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::account_utxo::{AccountProtocol, PreparedAccountTransfer, SignedAccountTransfer};
use super::error::SendError;
use super::payload::SignedPayload;
use super::stages::UtxoSendSource;
use crate::api::utxo::UtxoInput;
use crate::registry::Chain;

/// The value the inscription's output holds: enough for every kind of
/// address to receive it, so the inscription can be sent on whole.
pub(crate) const POSTAGE: u64 = 546;

/// The content type BRC-20's indexers read the text under.
const CONTENT_TYPE: &[u8; 24] = b"text/plain;charset=utf-8";

/// The text inscribing a transfer of `amount` of `ticker`, both exactly as
/// the token's indexers read them.
pub(crate) fn transfer_content(ticker: &str, amount: &str) -> String {
    let text = |value: &str| serde_json::Value::from(value).to_string();
    format!(
        r#"{{"p":"brc-20","op":"transfer","tick":{},"amt":{}}}"#,
        text(ticker),
        text(amount)
    )
}

/// The output a commit pays, and the script that opens it.
struct CommitOutput {
    holder: ScriptBuf,
    script: ScriptBuf,
    info: TaprootSpendInfo,
}

impl CommitOutput {
    /// The output inscribing `content` for the Taproot output `holder`.
    fn new(holder: &[u8], content: &str) -> Result<Self, SendError> {
        let holder = Script::from_bytes(holder);
        if !holder.is_p2tr() {
            return Err(SendError::invalid("An inscription needs a Taproot address"));
        }
        if content.len() > bitcoin::blockdata::constants::MAX_SCRIPT_ELEMENT_SIZE {
            return Err(SendError::invalid("The inscribed text is too long"));
        }
        let key =
            XOnlyPublicKey::from_slice(&holder.as_bytes()[2..]).map_err(SendError::invalid)?;
        let body =
            PushBytesBuf::try_from(content.as_bytes().to_vec()).map_err(SendError::invalid)?;
        let script = Builder::new()
            .push_x_only_key(&key)
            .push_opcode(OP_CHECKSIG)
            .push_opcode(OP_PUSHBYTES_0)
            .push_opcode(OP_IF)
            .push_slice(b"ord")
            // The content type's tag, a byte of data rather than the opcode
            // for one: an envelope with that opcode is a cursed inscription.
            .push_slice([1u8])
            .push_slice(CONTENT_TYPE)
            .push_opcode(OP_PUSHBYTES_0)
            .push_slice(body)
            .push_opcode(OP_ENDIF)
            .into_script();
        let info = TaprootBuilder::new()
            .add_leaf(0, script.clone())
            .map_err(SendError::invalid)?
            .finalize(SECP256K1, key)
            .map_err(|_| SendError::invalid("Incomplete script tree"))?;
        Ok(Self {
            holder: holder.to_owned(),
            script,
            info,
        })
    }

    fn script_pubkey(&self) -> ScriptBuf {
        ScriptBuf::new_p2tr_tweaked(self.info.output_key())
    }

    /// The transaction spending the commit's output `commit` and paying
    /// `postage` to the holder, unsigned.
    fn reveal(&self, commit: OutPoint, postage: u64) -> Transaction {
        Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![TxIn {
                previous_output: commit,
                script_sig: ScriptBuf::new(),
                sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                witness: Witness::new(),
            }],
            output: vec![TxOut {
                value: Amount::from_sat(postage),
                script_pubkey: self.holder.clone(),
            }],
        }
    }

    /// What the reveal's one signature commits to: the script path's hash
    /// over the whole transaction and the output of `value` it spends.
    fn sighash(&self, reveal: &Transaction, value: u64) -> Result<[u8; 32], SendError> {
        let spent = TxOut {
            value: Amount::from_sat(value),
            script_pubkey: self.script_pubkey(),
        };
        Ok(SighashCache::new(reveal)
            .taproot_script_spend_signature_hash(
                0,
                &Prevouts::All(&[spent]),
                TapLeafHash::from_script(&self.script, LeafVersion::TapScript),
                TapSighashType::Default,
            )
            .map_err(SendError::invalid)?
            .to_byte_array())
    }

    /// `reveal` with `signature`, the script and its control block as its
    /// input's witness.
    fn witnessed(
        &self,
        mut reveal: Transaction,
        signature: &[u8; 64],
    ) -> Result<Transaction, SendError> {
        let control_block = self
            .info
            .control_block(&(self.script.clone(), LeafVersion::TapScript))
            .ok_or_else(|| SendError::invalid("Incomplete script tree"))?
            .serialize();
        reveal.input[0].witness = Witness::from_slice(&[
            signature.as_slice(),
            self.script.as_bytes(),
            control_block.as_slice(),
        ]);
        Ok(reveal)
    }
}

/// The script a commit inscribing `content` for the Taproot output `holder`
/// pays, and the virtual size of the reveal that spends it.
pub(crate) fn commit_output(holder: &[u8], content: &str) -> Result<(Vec<u8>, u64), SendError> {
    let output = CommitOutput::new(holder, content)?;
    let reveal = output.witnessed(output.reveal(OutPoint::null(), POSTAGE), &[0; 64])?;
    Ok((
        output.script_pubkey().into_bytes(),
        u64::try_from(reveal.vsize()).map_err(SendError::invalid)?,
    ))
}

/// The keypair of `holder`'s output key, from the wallet's own `key`, tweaked
/// as a key-path address is.
fn holder_keypair(holder: &UtxoSendSource, key: &[u8]) -> Result<Keypair, SendError> {
    let secret = SecretKey::from_slice(key).map_err(SendError::invalid)?;
    let keypair = Keypair::from_secret_key(SECP256K1, &secret)
        .tap_tweak(SECP256K1, None)
        .to_keypair();
    let (output_key, _) = keypair.x_only_public_key();
    if holder.script_pubkey.get(2..) != Some(output_key.serialize().as_slice()) {
        return Err(SendError::invalid("Key does not match the UTXO script"));
    }
    Ok(keypair)
}

/// The two transactions inscribing one BRC-20 transfer, as reviewed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PreparedInscription {
    /// The commit: its first output is the one the reveal spends, holding
    /// the postage and the reveal's fee, then at most change.
    pub commit: PreparedAccountTransfer,
    /// The address the token is held at, whose key signs the reveal and
    /// which the inscription is paid to.
    pub holder: UtxoSendSource,
    pub content: String,
    pub reveal_fee: u64,
}

impl PreparedInscription {
    /// The commit pays exactly the output the text and the holder make the
    /// postage and the reveal's fee, then at most one of change, from native
    /// witness coins of `chain`.
    pub(crate) fn validate(&self, chain: Chain) -> Result<(), SendError> {
        self.commit.validate()?;
        let altered = || SendError::invalid("The inscription's transactions were altered");
        let (script, _) = commit_output(&self.holder.script_pubkey, &self.content)?;
        let value = POSTAGE.checked_add(self.reveal_fee).ok_or_else(altered)?;
        if self.commit.outputs.first() != Some(&(script, value))
            || self.commit.outputs.len() > 2
            || !chain.carries_ordinals()
            || self.commit.protocol != AccountProtocol::Bitcoin
            || !self.commit.silent_payments.is_empty()
            || !self
                .commit
                .inputs
                .iter()
                .all(|input| funds_a_commit(&input.utxo.script_pubkey))
            || super::account_utxo::source_script(chain, &self.holder.address)?
                != self.holder.script_pubkey
        {
            return Err(altered());
        }
        Ok(())
    }

    /// The commit's id, which its signatures are no part of.
    pub(crate) fn commit_txid(&self) -> bitcoin::Txid {
        Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: self
                .commit
                .inputs
                .iter()
                .map(|input| TxIn {
                    previous_output: OutPoint {
                        txid: input.utxo.txid.into(),
                        vout: input.utxo.vout,
                    },
                    script_sig: ScriptBuf::new(),
                    sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                    witness: Witness::new(),
                })
                .collect(),
            output: self
                .commit
                .outputs
                .iter()
                .map(|(script, value)| TxOut {
                    value: Amount::from_sat(*value),
                    script_pubkey: ScriptBuf::from_bytes(script.clone()),
                })
                .collect(),
        }
        .compute_txid()
    }

    /// The commit's output the reveal spends.
    fn committed(&self) -> OutPoint {
        OutPoint {
            txid: self.commit_txid(),
            vout: 0,
        }
    }

    /// The reveal's id.
    pub(crate) fn reveal_txid(&self) -> Result<bitcoin::Txid, SendError> {
        Ok(
            CommitOutput::new(&self.holder.script_pubkey, &self.content)?
                .reveal(self.committed(), POSTAGE)
                .compute_txid(),
        )
    }

    /// The inscription's id: the first of the reveal's.
    pub(crate) fn inscription_id(&self) -> Result<String, SendError> {
        Ok(format!("{}i0", self.reveal_txid()?))
    }

    /// Sign both on `chain`: the commit with `keys`, one per coin in order,
    /// and the reveal with `holder_key`, the holder's. The transaction is
    /// known by the reveal's id, which nothing but the commit's inclusion
    /// lets the network take.
    pub(crate) fn sign(
        &self,
        chain: Chain,
        keys: &[Zeroizing<Vec<u8>>],
        holder_key: &[u8],
    ) -> Result<SignedAccountTransfer, SendError> {
        self.validate(chain)?;
        let output = CommitOutput::new(&self.holder.script_pubkey, &self.content)?;
        let keypair = holder_keypair(&self.holder, holder_key)?;
        let signed = self.commit.sign(chain, keys)?;
        let commit = signed.payload.raw_hex()?.to_string();
        let commit_txid = self.commit_txid();
        if signed.transaction_hash != Some(commit_txid.to_string()) {
            return Err(SendError::invalid(
                "The inscription's transactions were altered",
            ));
        }
        let reveal = output.reveal(self.committed(), POSTAGE);
        let value = self.commit.outputs[0].1;
        let signature = SECP256K1.sign_schnorr_no_aux_rand(
            &Message::from_digest(output.sighash(&reveal, value)?),
            &keypair,
        );
        let reveal = output.witnessed(reveal, &signature.serialize())?;
        Ok(SignedAccountTransfer {
            transaction_hash: Some(reveal.compute_txid().to_string()),
            payload: SignedPayload::Inscription {
                commit,
                reveal: serialize_hex(&reveal),
            },
        })
    }
}

/// The transaction taking back what the commits of one inscription paid,
/// whose reveal is lost: each of their outputs spent by its own key rather
/// than by its script, so nothing is inscribed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PreparedCommitReturn {
    /// The address the inscription was made for, whose key opens the
    /// commits' output.
    pub holder: UtxoSendSource,
    pub content: String,
    /// The commits' outputs, all it spends.
    pub coins: Vec<UtxoInput>,
    /// The script of the wallet's own address, the one output.
    pub recipient_script: Vec<u8>,
    /// All the coins hold, less the fee.
    pub amount: u64,
    pub fee: u64,
}

impl PreparedCommitReturn {
    /// It spends distinct outputs of exactly the script the text and the
    /// holder make, each more than the postage a commit's always passes, and
    /// what they hold is the amount and the fee.
    pub(crate) fn validate(&self, chain: Chain) -> Result<(), SendError> {
        let (script, _) = commit_output(&self.holder.script_pubkey, &self.content)?;
        let outpoints: std::collections::BTreeSet<_> = self
            .coins
            .iter()
            .map(|coin| (coin.txid, coin.vout))
            .collect();
        let held = self
            .coins
            .iter()
            .try_fold(0u64, |held, coin| held.checked_add(coin.value));
        if self.coins.is_empty()
            || outpoints.len() != self.coins.len()
            || !self
                .coins
                .iter()
                .all(|coin| coin.script_pubkey == script && coin.value > POSTAGE)
            || held.is_none()
            || held != self.amount.checked_add(self.fee)
            || !chain.carries_ordinals()
            || super::account_utxo::source_script(chain, &self.holder.address)?
                != self.holder.script_pubkey
        {
            return Err(SendError::invalid(
                "The transaction taking the payment back was altered",
            ));
        }
        Ok(())
    }

    /// Sign it on `chain` with `holder_key`, the holder's.
    pub(crate) fn sign(
        &self,
        chain: Chain,
        holder_key: &[u8],
    ) -> Result<SignedAccountTransfer, SendError> {
        self.validate(chain)?;
        let output = CommitOutput::new(&self.holder.script_pubkey, &self.content)?;
        let keypair = holder_keypair(&self.holder, holder_key)?
            .tap_tweak(SECP256K1, output.info.merkle_root())
            .to_keypair();
        let mut transaction = Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: self
                .coins
                .iter()
                .map(|coin| TxIn {
                    previous_output: OutPoint {
                        txid: coin.txid.into(),
                        vout: coin.vout,
                    },
                    script_sig: ScriptBuf::new(),
                    sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                    witness: Witness::new(),
                })
                .collect(),
            output: vec![TxOut {
                value: Amount::from_sat(self.amount),
                script_pubkey: ScriptBuf::from_bytes(self.recipient_script.clone()),
            }],
        };
        let spent: Vec<TxOut> = self
            .coins
            .iter()
            .map(|coin| TxOut {
                value: Amount::from_sat(coin.value),
                script_pubkey: ScriptBuf::from_bytes(coin.script_pubkey.clone()),
            })
            .collect();
        let mut signatures = Vec::with_capacity(spent.len());
        let mut hashes = SighashCache::new(&transaction);
        for index in 0..spent.len() {
            let hash = hashes
                .taproot_key_spend_signature_hash(
                    index,
                    &Prevouts::All(&spent),
                    TapSighashType::Default,
                )
                .map_err(SendError::invalid)?;
            signatures.push(
                SECP256K1.sign_schnorr_no_aux_rand(
                    &Message::from_digest(hash.to_byte_array()),
                    &keypair,
                ),
            );
        }
        for (input, signature) in transaction.input.iter_mut().zip(signatures) {
            input.witness = Witness::from_slice(&[signature.serialize()]);
        }
        Ok(SignedAccountTransfer {
            transaction_hash: Some(transaction.compute_txid().to_string()),
            payload: SignedPayload::Hex(serialize_hex(&transaction)),
        })
    }
}

/// Whether a commit may spend a coin paid to `script`: a native witness
/// output, whose spending leaves the commit's id as reviewed.
pub(crate) fn funds_a_commit(script: &[u8]) -> bool {
    let script = Script::from_bytes(script);
    script.is_p2tr() || script.is_p2wpkh()
}

#[cfg(test)]
#[path = "tests/inscription.rs"]
mod tests;
