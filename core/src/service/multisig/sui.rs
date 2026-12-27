//! A Sui multisig account's sessions: a transfer of SUI or of a token from
//! the account's address with its members' signatures, gathered as data
//! (Sui's own serialized signatures) and combined into one `MultiSig`
//! signature once their weights meet the threshold. The policy is the
//! wallet's own, from which its address derives; the objects the transfer
//! spends and the network's epoch are read again before a signature and
//! before execution, so a session whose objects the account spent elsewhere,
//! or whose last epoch has ended, is refused rather than signed.
//!
//! The transaction names a token's objects and not what they are, so the
//! network says which token a session pays: when it is built here, and when
//! it is read from another member, whose word for it is never taken.
use super::*;
use super::{
    MultisigAccount, MultisigOutput, MultisigPermission, MultisigScheme, MultisigSigner,
    MultisigSpend, SessionBody, SessionReview, StoredSession,
};
use crate::api::sui_graphql::SUI_COIN_TYPE;
use crate::derivation::sui_multisig::{SuiMultisig, SuiScheme};
use crate::send::payload::SignedPayload;
use crate::send::sui_multisig::{self as sui, MemberSignature};
use crate::service::pending_status::UnlandedSend;
use crate::store::state::WalletState;
use base64::{Engine, engine::general_purpose::STANDARD};

/// The gas budget a session's transfer carries, in MIST: what an ordinary
/// SUI send carries.
const GAS_BUDGET: u64 = crate::registry::SUI_TRANSFER_GAS_BUDGET;

/// How long an epoch lasts on both networks (`epoch_duration_ms` of the Sui
/// system object).
const EPOCH_SECS: u64 = 24 * 60 * 60;

/// A session's content: the transaction and the members' signatures, both
/// base64, as Sui writes them.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SuiSession {
    pub transaction: String,
    pub signatures: Vec<String>,
    /// The type of the objects the transfer pays with, as the network named
    /// it when the session was built or read. `None` where the gas coin pays.
    pub coin_type: Option<String>,
}

/// What one member hands the next.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Shared {
    transaction: String,
    signatures: Vec<String>,
}

fn policy(wallet: &WalletState) -> Result<SuiMultisig, SpectraBridgeError> {
    Ok(SuiMultisig::parse(
        wallet.multisig_policy.as_deref().ok_or_else(|| {
            SpectraBridgeError::invalid("This wallet is not a Sui multisig account.")
        })?,
    )?)
}

fn members(policy: &SuiMultisig, signed: &[usize]) -> Vec<MultisigSigner> {
    policy
        .members
        .iter()
        .enumerate()
        .map(|(index, member)| MultisigSigner {
            signer: member.sui_public_key(),
            weight: u64::from(member.weight),
            signed: signed.contains(&index),
            wallet_id: None,
        })
        .collect()
}

fn transaction_bytes(text: &str) -> Result<Vec<u8>, SpectraBridgeError> {
    STANDARD
        .decode(text.trim())
        .map_err(|_| SpectraBridgeError::invalid("Not a Sui transaction."))
}

/// The session's transfer and its verified signatures.
fn read(
    wallet: &WalletState,
    session: &SuiSession,
) -> Result<(SuiMultisig, Vec<u8>, sui::SuiTransfer, Vec<MemberSignature>), SpectraBridgeError> {
    let policy = policy(wallet)?;
    let bytes = transaction_bytes(&session.transaction)?;
    let transfer = sui::decode(&bytes)?;
    if transfer.tokens.is_empty() != session.coin_type.is_none() {
        return Err(SpectraBridgeError::failure(
            "The session does not say which coin it pays",
        ));
    }
    if format!("0x{}", hex::encode(transfer.sender)) != policy.address() {
        return Err(SpectraBridgeError::invalid(
            "This transaction spends another account.",
        ));
    }
    let signatures = session
        .signatures
        .iter()
        .map(|signature| sui::member_signature(&policy, &bytes, signature))
        .collect::<Result<Vec<_>, _>>()?;
    sui::signed_weight(&policy, &signatures)?;
    Ok((policy, bytes, transfer, signatures))
}

pub(super) fn review(
    wallet: &WalletState,
    session: &SuiSession,
) -> Result<SessionReview, SpectraBridgeError> {
    let (policy, bytes, transfer, signatures) = read(wallet, session)?;
    let (signed, weight) = sui::signed_weight(&policy, &signatures)?;
    Ok(SessionReview {
        change: None,
        transaction_id: sui::transaction_digest(&bytes),
        digest: hex::encode(sui::intent_digest(&bytes)),
        threshold: u64::from(policy.threshold),
        signers: members(&policy, &signed),
        inputs: Vec::new(),
        outputs: vec![MultisigOutput {
            address: format!("0x{}", hex::encode(transfer.recipient)),
            value: transfer.amount.to_string(),
            is_change: false,
            data: None,
            asset: session
                .coin_type
                .clone()
                .filter(|coin_type| coin_type != SUI_COIN_TYPE),
            memo: None,
            ..Default::default()
        }],
        fee: transfer.gas_budget.to_string(),
        sequence: None,
        expires_at: None,
        expires_at_height: transfer.last_epoch,
        complete: weight >= u64::from(policy.threshold),
        data: serde_json::to_string(&Shared {
            transaction: session.transaction.clone(),
            signatures: session.signatures.clone(),
        })?,
    })
}

pub(super) fn account(wallet: &WalletState) -> Result<MultisigAccount, SpectraBridgeError> {
    let policy = policy(wallet)?;
    Ok(MultisigAccount {
        wallet_id: wallet.id.clone(),
        chain: wallet.chain_id,
        scheme: MultisigScheme::SuiMultisig,
        address: policy.address(),
        permissions: vec![MultisigPermission {
            name: "multisig".into(),
            threshold: u64::from(policy.threshold),
            signers: members(&policy, &[]),
            covers: Vec::new(),
        }],
        warnings: Vec::new(),
        submission: MultisigScheme::SuiMultisig.submission(),
        pays_tokens: MultisigScheme::SuiMultisig.pays_tokens(wallet.chain_id),
        signer_rules: MultisigScheme::SuiMultisig.signer_rules(),
        signer_sets: Vec::new(),
        signer_wallet_ids: Vec::new(),
    })
}

/// The address a member's key holds alone, for naming the wallet that
/// holds it.
pub(super) fn member_address(signer: &str) -> Option<String> {
    let bytes = STANDARD.decode(signer).ok()?;
    let (&flag, key) = bytes.split_first()?;
    let scheme = SuiScheme::of_flag(flag)?;
    (key.len() == scheme.key_length()).then(|| {
        crate::derivation::sui_multisig::SuiMember {
            scheme,
            public_key: key.to_vec(),
            weight: 1,
        }
        .address()
    })
}

impl WalletService {
    async fn sui_verified_client(&self, chain: Chain) -> Result<SuiClient, SpectraBridgeError> {
        let client = SuiClient::new(
            self.endpoints_for(chain, &[EndpointCapability::Verification])
                .await?,
        );
        Ok(client)
    }

    /// The transfer can still land, paying `coin_type`: its last epoch has
    /// not ended, and every object it spends is still the account's, of the
    /// coin it is spent as, at the version and digest the transaction names.
    async fn sui_unchanged(
        &self,
        wallet: &WalletState,
        transfer: &sui::SuiTransfer,
        coin_type: Option<&str>,
    ) -> Result<(), SpectraBridgeError> {
        let client = self.sui_verified_client(wallet.chain_id).await?;
        if let Some(last) = transfer.last_epoch
            && client.fetch_epoch().await? > last
        {
            return Err(SpectraBridgeError::invalid(
                "The transaction's expiration has passed; build it again.",
            ));
        }
        let account = policy(wallet)?.address();
        let holds = async |coin_type: &str, objects: &[sui::ObjectRef]| {
            let owned = crate::send::sui::owned_coins(&client, &account, coin_type, 256).await?;
            Ok::<_, SpectraBridgeError>(objects.iter().all(|(id, version, digest)| {
                owned.iter().any(|coin| {
                    coin.id == *id && coin.version == *version && coin.digest == *digest
                })
            }))
        };
        if !holds(SUI_COIN_TYPE, &transfer.gas).await? {
            return Err(SpectraBridgeError::invalid(
                "A gas object the transaction pays with was spent or changed; build it again.",
            ));
        }
        if let Some(coin_type) = coin_type
            && !holds(coin_type, &transfer.tokens).await?
        {
            return Err(SpectraBridgeError::invalid(
                "A coin object the transaction pays with was spent or changed; build it again.",
            ));
        }
        Ok(())
    }

    /// A transfer from the account of SUI, or of the token `spend` names, one
    /// of the wallet's token list, out of its own coin objects, gathering
    /// signatures for at least `spend.expires_in_secs`, or a day, to the end
    /// of an epoch.
    pub(super) async fn create_sui(
        &self,
        wallet: &WalletState,
        spend: &MultisigSpend,
    ) -> Result<SessionBody, SpectraBridgeError> {
        let chain = wallet.chain_id;
        let to = spend.to_address.trim();
        if !crate::send::flow::is_valid_send_address(chain, to.to_string()) {
            return Err(SpectraBridgeError::refused(
                "Not an address on %@: %@",
                [chain.chain_display_name(), to],
            ));
        }
        let (token, units) = self.spent_units(wallet, spend).await?;
        let amount =
            u64::try_from(units).map_err(|_| SpectraBridgeError::invalid("Invalid amount"))?;
        let coin_type = token.and_then(|token| {
            crate::catalog::tokens::normalize_token_identifier(Some(token.contract), chain)
        });
        let epochs = spend
            .expires_in_secs
            .map_or(1, |secs| secs.div_ceil(EPOCH_SECS).max(1));
        let client = self.sui_verified_client(chain).await?;
        let prepared = crate::send::sui::prepare_any_transfer(
            &client,
            None,
            &policy(wallet)?.address(),
            to,
            amount,
            GAS_BUDGET,
            coin_type.as_deref(),
            self.sui_last_epoch(chain, epochs).await?,
        )
        .await?;
        Ok(SessionBody::Sui(SuiSession {
            transaction: STANDARD.encode(&prepared.bytes),
            signatures: Vec::new(),
            coin_type,
        }))
    }

    /// The type of the objects `transfer` pays with, `None` where the gas
    /// coin pays: that of the first, by the network, which every other has
    /// to be of too ([`Self::sui_unchanged`]).
    async fn sui_coin_paid(
        &self,
        wallet: &WalletState,
        transfer: &sui::SuiTransfer,
    ) -> Result<Option<String>, SpectraBridgeError> {
        let Some((id, _, _)) = transfer.tokens.first() else {
            return Ok(None);
        };
        let coin_type = self
            .sui_verified_client(wallet.chain_id)
            .await?
            .owned_coin_type(
                &format!("0x{}", hex::encode(id)),
                &policy(wallet)?.address(),
            )
            .await?;
        self.sui_unchanged(wallet, transfer, Some(&coin_type))
            .await?;
        Ok(Some(coin_type))
    }

    /// A session another member wrote: refused unless it spends from this
    /// account, each signature a member's, and, where it pays a token, the
    /// account still holds the objects it pays with. A copy of a transaction
    /// an open session holds joins it.
    pub(super) async fn import_sui(
        &self,
        wallet: &WalletState,
        open: Vec<StoredSession>,
        data: &str,
    ) -> Result<StoredSession, SpectraBridgeError> {
        let shared: Shared = serde_json::from_str(data)
            .map_err(|_| SpectraBridgeError::invalid("Not a Sui multisig session."))?;
        let bytes = transaction_bytes(&shared.transaction)?;
        let held = open.into_iter().find(|stored| {
            matches!(&stored.body, SessionBody::Sui(held)
                if transaction_bytes(&held.transaction).is_ok_and(|held| held == bytes))
        });
        let coin_type = match held.as_ref().map(|stored| &stored.body) {
            Some(SessionBody::Sui(held)) => held.coin_type.clone(),
            _ => self.sui_coin_paid(wallet, &sui::decode(&bytes)?).await?,
        };
        let incoming = SuiSession {
            transaction: shared.transaction,
            signatures: shared.signatures,
            coin_type,
        };
        let (policy, _, _, signatures) = read(wallet, &incoming)?;
        if let Some(mut stored) = held
            && let SessionBody::Sui(held) = &stored.body
        {
            let (_, _, _, mut known) = read(wallet, held)?;
            let mut merged = held.clone();
            for (signature, serialized) in signatures.iter().zip(&incoming.signatures) {
                if known.iter().all(|own| own.member != signature.member) {
                    known.push(signature.clone());
                    merged.signatures.push(serialized.clone());
                }
            }
            sui::signed_weight(&policy, &known)?;
            stored.body = SessionBody::Sui(merged);
            return Ok(stored);
        }
        Ok(StoredSession::new(wallet, SessionBody::Sui(incoming)))
    }

    /// Sign the session as `signer_wallet_id`, a wallet holding one of the
    /// account's Ed25519 keys, where it can still land.
    pub(super) async fn sign_sui(
        &self,
        wallet: &WalletState,
        stored: &mut StoredSession,
        signer_wallet_id: Option<String>,
        password: Option<zeroize::Zeroizing<String>>,
    ) -> Result<(), SpectraBridgeError> {
        let SessionBody::Sui(session) = &stored.body else {
            return Err(SpectraBridgeError::failure("not a Sui session"));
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
        let (policy, bytes, transfer, signatures) = read(wallet, session)?;
        self.sui_unchanged(wallet, &transfer, session.coin_type.as_deref())
            .await?;
        let identity = self
            .resolve_send_identity(
                wallet.chain_id,
                &signer_wallet_id,
                password.as_deref().map(String::as_str),
            )
            .await?;
        let seed = crate::send::keys::Ed25519Seed::from_hex(&identity.private_key_hex)?;
        let member = policy
            .members
            .iter()
            .position(|member| {
                member.scheme == SuiScheme::Ed25519 && member.public_key == seed.public_key()
            })
            .ok_or_else(|| {
                SpectraBridgeError::refused(
                    "%@ holds none of the account's keys.",
                    [signer.name.as_str()],
                )
            })?;
        if signatures
            .iter()
            .any(|signature| signature.member == member)
        {
            return Err(SpectraBridgeError::invalid(
                "This key already signed the session.",
            ));
        }
        let serialized = sui::sign_ed25519(&bytes, &seed);
        if sui::member_signature(&policy, &bytes, &serialized)?.member != member {
            return Err(SpectraBridgeError::failure("signature does not verify"));
        }
        let mut session = session.clone();
        session.signatures.push(serialized);
        stored.body = SessionBody::Sui(session);
        Ok(())
    }

    /// The transaction and its combined signature, base64, once the
    /// members' weights meet the threshold.
    pub(super) fn finalize_sui(
        wallet: &WalletState,
        session: &SuiSession,
    ) -> Result<(String, String), SpectraBridgeError> {
        let (policy, bytes, _, signatures) = read(wallet, session)?;
        let combined = sui::combine(&policy, &signatures)?;
        Ok((STANDARD.encode(bytes), STANDARD.encode(combined)))
    }

    /// The session's transaction with its combined signature, and its
    /// digest, where it can still land.
    pub(super) async fn finished_sui(
        &self,
        wallet: &WalletState,
        session: &SuiSession,
    ) -> Result<(SignedPayload, String), SpectraBridgeError> {
        let (_, bytes, transfer, _) = read(wallet, session)?;
        self.sui_unchanged(wallet, &transfer, session.coin_type.as_deref())
            .await?;
        let (transaction, signature) = Self::finalize_sui(wallet, session)?;
        Ok((
            SignedPayload::Sui {
                transaction,
                signature,
            },
            sui::transaction_digest(&bytes),
        ))
    }

    /// Whether the session's transaction, submitted as `digest`, can no
    /// longer land ([`Self::sui_expired`]). Another member can have built it
    /// in any epoch before its last. Open for one that has no last epoch.
    pub(super) async fn sui_session_unlanded(
        &self,
        wallet: &WalletState,
        session: &SuiSession,
        digest: &str,
    ) -> Result<UnlandedSend, SpectraBridgeError> {
        let (_, bytes, transfer, _) = read(wallet, session)?;
        match transfer.last_epoch {
            Some(last) if sui::transaction_digest(&bytes) == digest => {
                self.sui_expired(wallet.chain_id, digest, 0, last).await
            }
            _ => Ok(UnlandedSend::Open),
        }
    }
}

#[cfg(test)]
#[path = "../tests/multisig_sui.rs"]
mod tests;
