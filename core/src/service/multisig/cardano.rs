//! A Cardano native-script account's sessions: a transfer of ADA or of one
//! native asset from the script's address carrying the script, its change
//! returning every other asset the outputs it spends hold, signed by its
//! cosigners' CIP-1854 keys.
//! Each cosigner signs from a Cardano wallet of its own holding a phrase:
//! the key at `m/1854'/1815'/0'/0/index` the script names. The transaction
//! travels as its CBOR with the witnesses gathered, which any Cardano
//! tool reads. Before a witness and before submission, the inputs are read
//! again (still the script's, unspent) and the slot checked against the
//! spend's validity.
use super::*;
use super::{
    MultisigAccount, MultisigOutput, MultisigPermission, MultisigScheme, MultisigSigner,
    MultisigSpend, SessionBody, SessionReview, StoredSession,
};
use crate::derivation::cardano_script::NativeScript;
use crate::registry::cardano_asset::CardanoAssetId;
use crate::send::cardano::{
    CardanoOutput, CardanoTransfer, LIFETIME_SLOTS, PreparedCardanoTransaction,
};
use crate::send::cardano_multisig::{self as cardano, Witness};
use crate::send::payload::SignedPayload;
use crate::service::pending_status::UnlandedSend;
use crate::store::state::{WalletSigning, WalletState};

/// How many of a phrase's CIP-1854 keys are searched for a cosigner's.
const COSIGNER_KEYS: u32 = 20;

/// A session's content: the transaction as built or read, the outputs it
/// spends included, and the witnesses gathered.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CardanoSession {
    pub transaction: PreparedCardanoTransaction,
    /// `(vkey, signature)`, hex.
    pub witnesses: Vec<(String, String)>,
}

fn script(wallet: &WalletState) -> Result<NativeScript, SpectraBridgeError> {
    Ok(NativeScript::parse(
        wallet.multisig_policy.as_deref().ok_or_else(|| {
            SpectraBridgeError::invalid("This wallet is not a Cardano multisig account.")
        })?,
    )?)
}

fn witnesses(session: &CardanoSession) -> Result<Vec<Witness>, SpectraBridgeError> {
    session
        .witnesses
        .iter()
        .map(|(vkey, signature)| {
            Ok((
                hex::decode(vkey)?
                    .try_into()
                    .map_err(|_| SpectraBridgeError::invalid("A witness key is 32 bytes."))?,
                hex::decode(signature)?
                    .try_into()
                    .map_err(|_| SpectraBridgeError::invalid("A witness signature is 64 bytes."))?,
            ))
        })
        .collect()
}

/// Each key the script names, signed where `signed` holds it; a key whose
/// signature counts for nothing (not among `counting`) weighs nothing.
fn members(
    script: &NativeScript,
    signed: &[[u8; 28]],
    counting: &[[u8; 28]],
) -> Vec<MultisigSigner> {
    script
        .key_hashes()
        .iter()
        .map(|hash| MultisigSigner {
            signer: hex::encode(hash),
            weight: u64::from(counting.contains(hash)),
            signed: signed.contains(hash),
            wallet_id: None,
        })
        .collect()
}

/// The session's script, transaction and verified signers; refused when an
/// output pays another network's or no Shelley address, or what the outputs
/// and the fee carry is not what the inputs hold, in ADA and in every asset.
fn read(
    wallet: &WalletState,
    session: &CardanoSession,
) -> Result<(NativeScript, Vec<Witness>, Vec<[u8; 28]>), SpectraBridgeError> {
    let script = script(wallet)?;
    let transaction = &session.transaction;
    let expected = cardano::spend(
        &script,
        transaction.script.as_ref().and_then(|s| s.validity_start),
    );
    if transaction.script.as_ref() != Some(&expected) {
        return Err(SpectraBridgeError::invalid(
            "This transaction spends another script's outputs.",
        ));
    }
    cardano::payable(transaction, wallet.chain_id)?;
    transaction.conserves()?;
    let witnesses = witnesses(session)?;
    let signed = cardano::signed_keys(transaction, &script, &witnesses)?;
    Ok((script, witnesses, signed))
}

pub(super) fn review(
    wallet: &WalletState,
    session: &CardanoSession,
) -> Result<SessionReview, SpectraBridgeError> {
    let (script, witnesses, signed) = read(wallet, session)?;
    let transaction = &session.transaction;
    let own = script.address(wallet.chain_id)?;
    let start = transaction
        .script
        .as_ref()
        .and_then(|spend| spend.validity_start);
    // The fewest keys that satisfy the script within the transaction's
    // validity, each counted once; one no keys can complete is refused.
    let threshold = script
        .fewest_signers(start, Some(transaction.ttl))
        .ok_or_else(no_signatures_satisfy)?;
    // A key whose every branch the validity rules out counts for nothing.
    let counting = script.counting_keys(start, Some(transaction.ttl));
    let counted = signed.iter().filter(|key| counting.contains(key)).count();
    let hash = hex::encode(transaction.transaction_hash()?);
    Ok(SessionReview {
        change: None,
        transaction_id: hash.clone(),
        digest: hash,
        threshold,
        signers: members(&script, &signed, &counting),
        inputs: transaction
            .inputs
            .iter()
            .flat_map(|input| {
                // The ADA, then each native asset the output holds.
                let row = super::MultisigInput {
                    outpoint: format!("{}#{}", input.tx_hash, input.tx_index),
                    address: own.clone(),
                    value: input.lovelace.to_string(),
                    signatures: counted as u32,
                    ..Default::default()
                };
                let assets: Vec<_> = input
                    .assets
                    .iter()
                    .map(|amount| super::MultisigInput {
                        value: amount.quantity.to_string(),
                        asset: Some(amount.asset.clone()),
                        ..row.clone()
                    })
                    .collect();
                std::iter::once(row).chain(assets)
            })
            .collect(),
        outputs: transaction
            .outputs
            .iter()
            .flat_map(|output| {
                output_rows(
                    output,
                    own == output.address,
                    transaction.memo(),
                    wallet.chain_id,
                )
            })
            .collect(),
        fee: transaction.fee.to_string(),
        sequence: None,
        expires_at: None,
        expires_at_height: Some(transaction.ttl),
        complete: script.satisfied(&signed, start, Some(transaction.ttl)),
        data: hex::encode(transaction.encode_signed(&witnesses)?),
    })
}

/// An output as a signer reads it. One that pays assets is a payment of
/// them: a row for each comes first, and the ADA beside them says that it
/// goes with them. Any other is its ADA, then each asset it returns to the
/// script. The transaction's message is shown on a payment's first row.
fn output_rows(
    output: &CardanoOutput,
    is_change: bool,
    memo: Option<String>,
    chain: Chain,
) -> Vec<MultisigOutput> {
    let row = MultisigOutput {
        address: output.address.clone(),
        is_change,
        ..Default::default()
    };
    let pays_assets = !is_change && !output.assets.is_empty();
    let mut ada = MultisigOutput {
        value: output.lovelace.to_string(),
        ..row.clone()
    };
    if pays_assets {
        ada.warnings.push(crate::error::LocalizableMessage::new(
            "The token goes with %@ %@, which the recipient keeps.",
            [
                crate::amount::decimal::from_units(
                    u128::from(output.lovelace),
                    u32::from(chain.native_decimals()),
                ),
                chain.coin_symbol().to_string(),
            ],
        ));
    }
    let mut rows: Vec<_> = output
        .assets
        .iter()
        .map(|amount| MultisigOutput {
            value: amount.quantity.to_string(),
            asset: Some(amount.asset.clone()),
            ..row.clone()
        })
        .collect();
    rows.insert(if pays_assets { rows.len() } else { 0 }, ada);
    if !is_change {
        rows[0].memo = memo;
    }
    rows
}

fn no_signatures_satisfy() -> SpectraBridgeError {
    SpectraBridgeError::invalid(
        "No signatures satisfy the script within this transaction's validity.",
    )
}

pub(super) fn account(wallet: &WalletState) -> Result<MultisigAccount, SpectraBridgeError> {
    let script = script(wallet)?;
    let mut warnings = Vec::new();
    let (after, before) = script.validity();
    if let Some(slot) = after {
        warnings.push(crate::error::LocalizableMessage::new(
            "The script spends only from slot %@ on.",
            [slot],
        ));
    }
    if let Some(slot) = before {
        warnings.push(crate::error::LocalizableMessage::new(
            "The script spends only before slot %@; after it the funds are locked for good.",
            [slot],
        ));
    }
    Ok(MultisigAccount {
        wallet_id: wallet.id.clone(),
        chain: wallet.chain_id,
        scheme: MultisigScheme::CardanoNativeScript,
        address: script.address(wallet.chain_id)?,
        // The fewest keys that spend in the slot most favourable to the
        // script: no spend in any slot takes fewer. A session's own
        // threshold is the fewest within its transaction's validity.
        permissions: vec![MultisigPermission {
            name: "native script".into(),
            threshold: script.min_signers().ok_or_else(|| {
                SpectraBridgeError::invalid(
                    "No keys satisfy this script in any slot: its funds can never be spent.",
                )
            })?,
            signers: members(&script, &[], &script.keys_counting_in_some_slot()),
            covers: Vec::new(),
        }],
        warnings,
        submission: MultisigScheme::CardanoNativeScript.submission(),
        pays_tokens: MultisigScheme::CardanoNativeScript.pays_tokens(),
        signer_rules: MultisigScheme::CardanoNativeScript.signer_rules(),
        signer_sets: Vec::new(),
        signer_wallet_ids: Vec::new(),
    })
}

/// The native asset `token` is, refused where its standard has no transfer
/// core builds: a CIP-113 token moves only through its issuer's logic.
fn sent_asset(
    chain: Chain,
    token: &crate::catalog::tokens::TokenDeploymentEntry,
) -> Result<CardanoAssetId, SpectraBridgeError> {
    if let Some(standard) = token.token_standard
        && !chain.sends_token_standard(standard)
    {
        return Err(SpectraBridgeError::refused(
            "Sending %@ tokens is not supported on %@.",
            [standard.to_string(), chain.chain_display_name().to_string()],
        ));
    }
    Ok(CardanoAssetId::parse(&token.contract)?)
}

impl WalletService {
    async fn koios(&self, chain: Chain) -> Result<KoiosClient, SpectraBridgeError> {
        let client = KoiosClient::new(
            self.endpoints_for(chain, &[EndpointCapability::Verification])
                .await?,
        );
        Ok(client)
    }

    /// The slot now, refused unless the transaction is valid in it, and
    /// every input still one of the script's unspent outputs, as it was.
    async fn cardano_unchanged(
        &self,
        wallet: &WalletState,
        script: &NativeScript,
        transaction: &PreparedCardanoTransaction,
    ) -> Result<(), SpectraBridgeError> {
        let chain = wallet.chain_id;
        let slot = self.koios(chain).await?.fetch_latest_slot().await?;
        if slot >= transaction.ttl {
            return Err(SpectraBridgeError::invalid(
                "The transaction's last slot has passed; build it again.",
            ));
        }
        if transaction
            .script
            .as_ref()
            .and_then(|spend| spend.validity_start)
            .is_some_and(|start| slot < start)
        {
            return Err(SpectraBridgeError::invalid(
                "The transaction is not valid yet: the script spends only from a later slot.",
            ));
        }
        let held = self.cardano_inputs(chain, &script.address(chain)?).await?;
        if transaction.inputs.iter().any(|input| !held.contains(input)) {
            return Err(SpectraBridgeError::invalid(
                "An output the transaction spends is spent or changed; build it again.",
            ));
        }
        Ok(())
    }

    /// A transfer from the script's outputs of ADA, or of the tracked token
    /// `spend.asset` names with the least ADA its output holds, its change
    /// returning every other asset they hold. It is valid for at most
    /// `spend.expires_in_secs` slots and within the bounds of every branch
    /// that can be satisfied now (`NativeScript::spend_validity`), and
    /// carries `spend.memo` as its CIP-20 message.
    pub(super) async fn create_cardano(
        &self,
        wallet: &WalletState,
        spend: &MultisigSpend,
    ) -> Result<SessionBody, SpectraBridgeError> {
        let chain = wallet.chain_id;
        let script = script(wallet)?;
        let address = script.address(chain)?;
        let to = spend.to_address.trim();
        if !crate::send::flow::is_valid_send_address(chain, to.to_string()) {
            return Err(SpectraBridgeError::refused(
                "Not an address on %@: %@",
                [chain.chain_display_name(), to],
            ));
        }
        let token = self.spend_token(wallet, spend).await?;
        let units = crate::amount::decimal::to_units(
            spend.amount.trim(),
            token
                .as_ref()
                .map_or(u32::from(chain.native_decimals()), |token| token.decimals),
        )
        .and_then(|units| u64::try_from(units).ok())
        .filter(|units| *units > 0)
        .ok_or_else(|| SpectraBridgeError::invalid("Invalid amount"))?;
        let transfer = match &token {
            Some(token) => CardanoTransfer::Asset {
                asset: sent_asset(chain, token)?,
                quantity: units,
            },
            None => CardanoTransfer::Ada(units),
        };
        let client = self.koios(chain).await?;
        let slot = client.fetch_latest_slot().await?;
        let last = slot
            .checked_add(spend.expires_in_secs.unwrap_or(LIFETIME_SLOTS).max(1))
            .ok_or_else(|| SpectraBridgeError::failure("Slot overflow"))?;
        // Every key the script names counts as able to sign: a cosigner's
        // key is found only when its phrase signs, often on another device.
        let Some((start, ttl)) = script.spend_validity(slot, last) else {
            return Err(match script.spendable_from(slot) {
                Some(from) => {
                    SpectraBridgeError::refused("The script spends only from slot %@ on.", [from])
                }
                None => SpectraBridgeError::invalid(
                    "The script's last slot has passed: its funds can no longer be spent.",
                ),
            });
        };
        // The outputs holding the token sent first, then those of ADA alone,
        // then the others, whose every asset the change returns to the script.
        let utxos = self.cardano_inputs(chain, &address).await?;
        let transaction = PreparedCardanoTransaction::plan(
            &utxos,
            &client.fetch_protocol_params().await?,
            &address,
            to,
            &transfer,
            ttl,
            Some(&cardano::spend(&script, start)),
            &crate::send::cardano::message_lines(crate::send::payment_memo::PaymentMemo::text(
                spend.memo.as_ref(),
                chain,
            )?),
        )?;
        Ok(SessionBody::Cardano(CardanoSession {
            transaction,
            witnesses: Vec::new(),
        }))
    }

    /// A transaction another cosigner wrote, its CBOR hex: refused unless it
    /// spends this script's unspent outputs, pays addresses of this network
    /// what they hold less the fee, in ADA and in every asset, minting and
    /// burning none, and carries the script, each witness a cosigner's. A
    /// copy of a transaction an open session holds joins it.
    pub(super) async fn import_cardano(
        &self,
        wallet: &WalletState,
        open: Vec<StoredSession>,
        data: &str,
    ) -> Result<StoredSession, SpectraBridgeError> {
        let chain = wallet.chain_id;
        let script = script(wallet)?;
        let raw = hex::decode(data.trim())
            .map_err(|_| SpectraBridgeError::invalid("Not a Cardano transaction."))?;
        let decoded = cardano::decode(&raw, &script, chain)?;
        let held = self.cardano_inputs(chain, &script.address(chain)?).await?;
        let transaction = decoded.prepared(&script, &held, &raw)?;
        cardano::signed_keys(&transaction, &script, &decoded.witnesses)?;
        let incoming = CardanoSession {
            transaction,
            witnesses: decoded
                .witnesses
                .iter()
                .map(|(vkey, signature)| (hex::encode(vkey), hex::encode(signature)))
                .collect(),
        };
        for mut stored in open {
            let SessionBody::Cardano(held) = &stored.body else {
                continue;
            };
            if held.transaction != incoming.transaction {
                continue;
            }
            let mut merged = held.clone();
            for witness in &incoming.witnesses {
                if merged.witnesses.iter().all(|(vkey, _)| *vkey != witness.0) {
                    merged.witnesses.push(witness.clone());
                }
            }
            read(wallet, &merged)?;
            stored.body = SessionBody::Cardano(merged);
            return Ok(stored);
        }
        Ok(StoredSession::new(wallet, SessionBody::Cardano(incoming)))
    }

    /// Witness the session as `signer_wallet_id`, a Cardano wallet whose
    /// phrase holds one of the script's CIP-1854 keys.
    pub(super) async fn sign_cardano(
        &self,
        wallet: &WalletState,
        stored: &mut StoredSession,
        signer_wallet_id: Option<String>,
        password: Option<zeroize::Zeroizing<String>>,
    ) -> Result<(), SpectraBridgeError> {
        let SessionBody::Cardano(session) = &stored.body else {
            return Err(SpectraBridgeError::failure("not a Cardano session"));
        };
        let signer_wallet_id = signer_wallet_id
            .ok_or_else(|| SpectraBridgeError::invalid("Name the wallet that signs."))?;
        let signer = self.stored_wallet(&signer_wallet_id).await?;
        if signer.chain_id != wallet.chain_id {
            return Err(SpectraBridgeError::refused(
                "%@ is not on %@.",
                [signer.name.as_str(), wallet.chain_id.chain_display_name()],
            ));
        }
        if !matches!(signer.signing, WalletSigning::SeedPhrase { .. }) {
            return Err(SpectraBridgeError::refused(
                "%@ holds no phrase, and a cosigner's key derives from one.",
                [signer.name.as_str()],
            ));
        }
        let (script, mut gathered, signed) = read(wallet, session)?;
        self.cardano_unchanged(wallet, &script, &session.transaction)
            .await?;
        let mnemonic = crate::secrets::wallet::load_mnemonic(
            &*self.secrets()?,
            &signer.id,
            password.as_deref().map(String::as_str),
        )?;
        let named = script.key_hashes();
        let keys = crate::derivation::cardano::cosigner_keys(
            &mnemonic.phrase,
            mnemonic.overrides.passphrase().unwrap_or_default(),
            COSIGNER_KEYS,
        )?;
        let (private, public, hash) = keys
            .iter()
            .find(|(_, _, hash)| named.contains(hash))
            .ok_or_else(|| {
                SpectraBridgeError::refused(
                    "%@'s phrase holds none of the script's keys.",
                    [signer.name.as_str()],
                )
            })?;
        if signed.contains(hash) {
            return Err(SpectraBridgeError::invalid(
                "This key already signed the session.",
            ));
        }
        let signature = crate::derivation::ed25519_extended::sign(
            private,
            public,
            &session.transaction.transaction_hash()?,
        )?;
        gathered.push((*public, signature));
        cardano::signed_keys(&session.transaction, &script, &gathered)?;
        let mut session = session.clone();
        session
            .witnesses
            .push((hex::encode(public), hex::encode(signature)));
        stored.body = SessionBody::Cardano(session);
        Ok(())
    }

    /// The session's transaction and its id, once its witnesses satisfy the
    /// script, its inputs unspent and its slot valid.
    pub(super) async fn finished_cardano(
        &self,
        wallet: &WalletState,
        session: &CardanoSession,
    ) -> Result<(SignedPayload, String), SpectraBridgeError> {
        let (script, _, _) = read(wallet, session)?;
        self.cardano_unchanged(wallet, &script, &session.transaction)
            .await?;
        let reviewed = review(wallet, session)?;
        if !reviewed.complete {
            return Err(SpectraBridgeError::invalid(
                "The witnesses do not yet satisfy the script.",
            ));
        }
        Ok((SignedPayload::Hex(reviewed.data), reviewed.transaction_id))
    }

    /// Whether the session's transaction, submitted as `id`, can no longer
    /// land ([`Self::cardano_expired`]).
    pub(super) async fn cardano_session_unlanded(
        &self,
        wallet: &WalletState,
        session: &CardanoSession,
        id: &str,
    ) -> Result<UnlandedSend, SpectraBridgeError> {
        if review(wallet, session)?.transaction_id != id {
            return Ok(UnlandedSend::Open);
        }
        self.cardano_expired(wallet.chain_id, &session.transaction, id)
            .await
    }
}

#[cfg(test)]
#[path = "../tests/multisig_cardano.rs"]
mod tests;
