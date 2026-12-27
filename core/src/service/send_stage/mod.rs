//! Core-owned Build → Sign → Broadcast. No stage rebuilds a reviewed transaction.
use super::*;
use crate::api::endpoint::EndpointApi;
use crate::send::stages::*;
use crate::store::wallet_domain::TransactionStatus;
use zeroize::Zeroizing;

mod algorand;
mod aptos;
pub(super) mod cardano;
pub(super) mod cash_tokens;
pub(super) mod cosmos;
mod evm;
mod evm_replacement;
pub(super) mod fee_bump;
mod filecoin;
mod hedera;
mod icp;
mod inscription;
pub(super) mod litecoin;
mod monero;
mod near;
mod nonce_replacement;
mod peercoin;
mod protocols;
mod runes;
mod solana;
mod starknet;
mod stellar;
mod substrate;
mod sui;
mod tezos;
mod ton;
mod tron;
pub(super) mod utxo;
mod vechain;
pub(super) mod xrp;
mod zcash_unlanded;

#[cfg(test)]
#[path = "../tests/send_stage.rs"]
mod tests;

/// The one action that moves a staged transaction on. A node's acceptance is
/// not a confirmation, but it ends what the stages can do: the history
/// record follows the transaction from there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, uniffi::Enum)]
#[serde(rename_all = "snake_case")]
pub enum SendNextStep {
    /// Built, and waiting for its signature.
    Sign,
    /// Built by a view-only Monero wallet: the device that holds the spend
    /// key signs it, from the file `export_monero_unsigned` gives, and
    /// `import_monero_signed` takes the answer back.
    SignOffline,
    /// Signed and never submitted: nodes are chosen and it is broadcast.
    Broadcast,
    /// Submitted, and no node accepted it: the same signed transaction goes
    /// again, when `can_rebroadcast` allows.
    Rebroadcast,
    /// A node accepted it, or the chain has settled it.
    Done,
}

/// Where a staged transaction stands, as every page that shows one says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, uniffi::Enum)]
#[serde(rename_all = "snake_case")]
pub enum SendStatus {
    /// Built, and waiting for its signature.
    AwaitingSignature,
    /// Signed and never submitted.
    Signed,
    /// Submitted, and no node accepted it: one may hold it all the same, so
    /// whether it is on the network is not known.
    Uncertain,
    /// A node accepted it and the chain has not settled it. Acceptance is not
    /// confirmation.
    AwaitingConfirmation,
    /// The chain confirmed it.
    Confirmed,
    /// The chain refused it.
    Failed,
}

/// A staged transaction as a front end acts on it: the artifact, its
/// history record once it was submitted, where it stands and what core
/// allows next.
#[derive(Debug, Clone, Serialize, uniffi::Record)]
pub struct SendProgress {
    pub artifact: SendArtifact,
    /// What its history record is, or will be, listed as.
    pub kind: crate::store::wallet_domain::TransactionKind,
    /// The history record, once the transaction was submitted.
    pub transaction: Option<crate::store::persistence_models::TransactionRecord>,
    pub status: SendStatus,
    pub next: SendNextStep,
    /// The same signed transaction can go to nodes again: it was submitted,
    /// and its record allows a rebroadcast.
    pub can_rebroadcast: bool,
    /// A submitted staking action that did not complete can be rebuilt from
    /// its saved intent (`repair_staking`).
    pub can_repair: bool,
    /// A submitted staking action whose execution is not settled can have its
    /// status read again (`recheck_staking`).
    pub can_recheck: bool,
    /// Its transaction was never submitted, so it can be deleted
    /// (`discard_send`). A Bitcoin stake's registration on Babylon Genesis,
    /// which goes first and spends none of the stake's coins, may have been.
    /// A rebuilt staking action's funding was: its record says so.
    pub can_discard: bool,
    /// Signing it takes `sign_send`'s `registration_password` as well: a
    /// Bitcoin stake whose registering wallet is under a password, unless
    /// Babylon Genesis already holds the stake.
    pub needs_registration_password: bool,
}

/// Every stored send, newest first.
#[derive(Debug, Clone, Serialize, uniffi::Record)]
pub struct StoredSends {
    pub sends: Vec<SendProgress>,
    pub unreadable: Vec<UnreadableSend>,
}

/// A stored send this build cannot read, or cannot show it stored: another
/// build wrote it, the device's key is not the one it was stored under, or
/// it was altered. It can be neither signed nor broadcast, and what it says
/// of itself is not vouched for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
pub struct UnreadableSend {
    pub id: String,
    /// The wallet it names, where this device has it.
    pub wallet_id: Option<String>,
    pub chain_id: Option<Chain>,
    /// It keeps a coin, nonce or sequence from every other send.
    pub holds_reservations: bool,
    /// Nothing was submitted of it, or the network is done with it, so
    /// `discard_send` deletes it. Any other may be on the network, and stays
    /// until its history record settles.
    pub can_discard: bool,
}

impl SendProgress {
    pub(crate) fn of(
        artifact: SendArtifact,
        transaction: Option<crate::store::persistence_models::TransactionRecord>,
        wallets: &[crate::store::state::WalletState],
    ) -> Self {
        let submitted = !artifact.attempts.is_empty();
        let recorded = transaction
            .as_ref()
            .is_some_and(|record| record.id == artifact.id);
        // A record speaks for what was submitted. A repaired staking action
        // keeps its id but has been rebuilt since its record was written,
        // and has no submission of its own yet.
        let transaction = transaction.filter(|record| submitted && record.id == artifact.id);
        let status = transaction.as_ref().map(|record| record.status);
        let signed = artifact.stage == SendStage::Signed;
        let accepted = artifact
            .attempts
            .iter()
            .any(|attempt| attempt.outcome == SubmissionOutcome::Accepted);
        let shown = match status {
            Some(TransactionStatus::Confirmed) => SendStatus::Confirmed,
            Some(TransactionStatus::Failed) => SendStatus::Failed,
            _ if !signed => SendStatus::AwaitingSignature,
            _ if !submitted => SendStatus::Signed,
            _ if accepted => SendStatus::AwaitingConfirmation,
            _ => SendStatus::Uncertain,
        };
        let next = if status.is_some_and(|status| status != TransactionStatus::Pending) {
            SendNextStep::Done
        } else if !signed {
            let offline = artifact.chain_id.scans_for_balance()
                && wallets
                    .iter()
                    .any(|wallet| wallet.id == artifact.wallet_id && wallet.is_watch_only());
            if offline {
                SendNextStep::SignOffline
            } else {
                SendNextStep::Sign
            }
        } else if accepted {
            SendNextStep::Done
        } else if submitted {
            SendNextStep::Rebroadcast
        } else {
            SendNextStep::Broadcast
        };
        let can_rebroadcast = signed
            && submitted
            && transaction
                .as_ref()
                .is_some_and(|record| record.actions.rebroadcast_unavailable_reason.is_none());
        // Only an interrupted new ICP neuron is rebuilt: its funding is on
        // chain, and repair completes the steps that follow it.
        let can_repair = signed
            && submitted
            && status != Some(TransactionStatus::Confirmed)
            && artifact.staking.as_ref().is_some_and(|intent| {
                intent.chain_id == Chain::Icp
                    && intent.action == crate::staking::StakingAction::Stake
            });
        let can_recheck = submitted
            && artifact.staking.is_some()
            && status.is_none_or(|status| status == TransactionStatus::Pending);
        // A stake Babylon already holds pays for no registration, and signs none.
        let registers = artifact
            .review
            .staking
            .as_ref()
            .and_then(|review| review.bitcoin_stake.as_ref())
            .is_none_or(|terms| terms.registration_fee != "0");
        let needs_registration_password = !signed
            && registers
            && artifact
                .staking
                .as_ref()
                .and_then(|intent| intent.registration_wallet_id.as_ref())
                .is_some_and(|id| {
                    wallets
                        .iter()
                        .any(|wallet| wallet.id == *id && wallet.signing.requires_password())
                });
        Self {
            kind: artifact.kind(),
            artifact,
            transaction,
            status: shown,
            next,
            can_rebroadcast,
            can_repair,
            can_recheck,
            can_discard: !submitted && !recorded,
            needs_registration_password,
        }
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl WalletService {
    /// Resolve owned edits and persist their review with the prepared transaction.
    pub async fn build_owned_send(
        &self,
        input: super::send_review::SendReviewInput,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let this = &this;
            let review = this.review_owned_send(input).await?;
            // This operation completes the review itself; no unused confirmation remains.
            this.send_reviews.lock().await.remove(&review.id);
            // The quote already cut its fee to the gas asset's precision.
            let network_fee = review
                .preview
                .as_ref()
                .map(|preview| preview.estimated_network_fee.clone());
            let ceiling = review
                .preview
                .as_ref()
                .and_then(|preview| match &preview.terms {
                    crate::send::preview_types::SendFeeTerms::Budget { maximum_fee } => {
                        Some(maximum_fee.clone())
                    }
                    _ => None,
                });
            let total = super::owned_send::send_total(
                review
                    .request
                    .chain_id
                    .pays_own_fee(review.request.contract_address.as_deref()),
                &review.request.amount_str,
                network_fee.as_deref(),
            );
            let advisories = SendArtifactReview {
                network_fee: network_fee.map(|amount| NetworkFee {
                    amount,
                    bound: FeeBound::Estimate,
                    value: None,
                    ceiling,
                }),
                total,
                ..SendArtifactReview::of_transfer(
                    review.warnings,
                    review.recipient_warnings,
                    review.requires_self_send_confirmation,
                )
            };
            this.build_send_with_review(review.request, Some(advisories))
                .await
        })
        .await
    }

    /// Every stored send with where it stands, newest first, and every one
    /// this build cannot read. What an app offers to resume, whatever it can
    /// send from now.
    pub async fn stored_sends(&self) -> Result<StoredSends, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let this = &this;
            let state = this.app_state().await;
            let db = this.bound_database().await?;
            tokio::task::spawn_blocking(move || {
                let mut sends = Vec::new();
                for stored in crate::wallet_db::send_list(&db)? {
                    let record = crate::wallet_db::history_find(&db, &stored.view.id)?;
                    let transaction =
                        super::history_query::with_actions(&db, record.into_iter().collect())?
                            .pop();
                    sends.push(SendProgress::of(stored.view, transaction, &state.wallets));
                }
                let unreadable = crate::wallet_db::sends_unreadable(&db)?
                    .into_iter()
                    .map(|row| UnreadableSend {
                        id: row.id,
                        wallet_id: row
                            .wallet_id
                            .filter(|id| state.wallets.iter().any(|wallet| wallet.id == *id)),
                        chain_id: row.chain_id.as_deref().and_then(Chain::from_str_id),
                        holds_reservations: row.holds,
                        can_discard: row.discardable,
                    })
                    .collect();
                Ok::<_, SpectraBridgeError>(StoredSends { sends, unreadable })
            })
            .await?
        })
        .await
    }

    pub async fn inspect_send(&self, id: String) -> Result<SendArtifact, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let this = &this;
            Ok(this.load_send_artifact(id).await?.view)
        })
        .await
    }

    /// Delete a transaction that will not be sent, and give back the coins,
    /// nonce or sequence it reserved. Only one that was never submitted, or
    /// that failed and that the network can no longer include: any other may
    /// still land, and what it spends is not free. Discarding signs nothing
    /// and tells the network nothing: a copy of a signed transaction held
    /// elsewhere stays valid, and can still be sent from there.
    pub async fn discard_send(&self, id: String) -> Result<(), SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move { this.discard_stored_send(id).await }).await
    }

    /// Where a staged transaction stands and what may be done with it now,
    /// from its stored artifact and its history record read together.
    pub async fn send_progress(&self, id: String) -> Result<SendProgress, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let this = &this;
            let artifact = this.load_send_artifact(id.clone()).await?.view;
            let transaction = this.transaction(id).await?;
            let wallets = this.app_state().await.wallets;
            Ok(SendProgress::of(artifact, transaction, &wallets))
        })
        .await
    }

    /// The caller confirms a fingerprint, never supplies replacement transaction fields.
    /// `password` opens the artifact's wallet; `registration_password` the
    /// wallet that registers a Bitcoin stake on Babylon Genesis
    /// ([`crate::staking::StakingRequest::registration_wallet_id`]), where
    /// that wallet has one, and nothing else.
    #[uniffi::method(default(registration_password = None))]
    pub async fn sign_send(
        &self,
        id: String,
        review_digest: String,
        password: Option<String>,
        registration_password: Option<String>,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let this = &this;
            let password = password.map(Zeroizing::new);
            let registration_password = registration_password.map(Zeroizing::new);
            let mut stored = this.load_send_artifact(id).await?;
            if stored.view.stage != SendStage::Prepared
                || stored.view.review_digest != review_digest
            {
                return Err(crate::error::SpectraBridgeError::failure(
                    "Transaction already signed or review does not match; inspect it again",
                ));
            }
            crate::send::scanned_payment::refuse_expired(
                stored.request.expires_at,
                crate::store::now_unix() as u64,
            )?;
            let chain = stored.view.chain_id;
            super::send_execution::send_chain_for(
                &this.app_state().await,
                &stored.view.wallet_id,
                chain,
            )?;
            let stake = matches!(
                stored.prepared,
                PreparedPayload::Babylon(crate::staking::babylon::PreparedBabylon::Stake(_))
            );
            if registration_password.is_some() && !stake {
                return Err(SpectraBridgeError::invalid(
                    "Only a Bitcoin stake signs with a registering wallet",
                ));
            }
            let signer = this
                .resolve_send_identity(
                    chain,
                    &stored.view.wallet_id,
                    password.as_ref().map(|p| p.as_str()),
                )
                .await?;
            if crate::send::flow::normalize_address(chain, &stored.view.sender)
                != signer.from_address
            {
                return Err(SpectraBridgeError::failure(
                    "Signer changed; build and review again",
                ));
            }
            let _guard = this.lock_sender(chain, &signer.from_address).await?;
            if stored.view.staking.is_some() {
                this.validate_staking_protocol_state(&stored).await?;
                if chain == crate::registry::Chain::Icp {
                    this.validate_icp_staking_signer_state(&stored, &signer)
                        .await?;
                }
            } else {
                this.validate_prepared_protocol_state(chain, &stored)
                    .await?;
            }
            // What the transaction consumes, read from the reviewed artifact
            // before anything is signed: a payload that cannot say refuses.
            let reservations = stored.reservations()?;
            this.refuse_unresolved_repeat(&stored, &reservations)
                .await?;
            let submission = match &stored.prepared {
                PreparedPayload::ZcashShielded(p) => {
                    this.sign_zcash_shielded(&stored, p, password.as_ref().map(|p| p.as_str()))
                        .await?
                }
                PreparedPayload::LitecoinMweb(p) => {
                    this.sign_litecoin_mweb(&stored, p, password.as_ref().map(|p| p.as_str()))
                        .await?
                }
                PreparedPayload::Evm(p) => {
                    let key = Zeroizing::new(hex::decode(signer.private_key_hex.as_str())?);
                    let raw = p.sign(&key)?;
                    use sha3::Digest;
                    crate::send::payload::PreparedSubmission {
                        payload: crate::send::payload::SignedPayload::Hex(format!(
                            "0x{}",
                            hex::encode(&raw)
                        )),
                        transaction_hash: Some(format!(
                            "0x{}",
                            hex::encode(sha3::Keccak256::digest(&raw))
                        )),
                        nonce: Some(p.nonce),
                    }
                }
                PreparedPayload::Babylon(_) => {
                    this.sign_babylon_staking(
                        &stored,
                        &signer,
                        registration_password.as_ref().map(|p| p.as_str()),
                    )
                    .await?
                }
                _ => this.sign_staged_protocol(chain, &stored, &signer).await?,
            };
            this.store_signed(&mut stored, submission, &reservations)
                .await?;
            Ok(stored.view)
        })
        .await
    }

    /// The servers `broadcast_send` takes for the stored send `id`, whatever
    /// it does, each found on its network: the network's own, an ICP stake's
    /// replicas or a shielded Zcash transaction's lightwalletd servers.
    pub async fn send_endpoints(&self, id: String) -> Result<Vec<String>, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let this = &this;
            let stored = this.load_send_artifact(id).await?;
            let chain = stored.view.chain_id;
            match broadcast_route(&stored.prepared) {
                (Some(api), required) => this.api_endpoints(chain, api, required).await,
                (None, required) => Ok(this.endpoints_for(chain, required).await?.to_vec()),
            }
        })
        .await
    }

    pub async fn broadcast_send(
        &self,
        id: String,
        endpoints: Vec<String>,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let this = &this;
            let service = this.clone();
            tokio::spawn(async move { service.broadcast_send_owned(id, endpoints).await }).await?
        })
        .await
    }
}

fn submitted_refusal() -> SpectraBridgeError {
    SpectraBridgeError::refused(
        "This transaction was submitted and may be on the network, so what it spends is not free. It cannot be discarded.",
        [] as [&str; 0],
    )
}

/// The API whose servers take a stored send, where they are not its
/// network's own, and what each server must be declared for. A replica
/// answers an ICP stake's calls with the proofs its steps wait for, and a
/// shielded transaction goes to the servers its wallet scans with.
fn broadcast_route(
    prepared: &PreparedPayload,
) -> (Option<EndpointApi>, &'static [EndpointCapability]) {
    match prepared {
        PreparedPayload::ZcashShielded(_) => (
            Some(EndpointApi::Lightwalletd),
            &[EndpointCapability::Broadcast],
        ),
        PreparedPayload::IcpStaking(_) => (
            Some(EndpointApi::IcpReplica),
            &[EndpointCapability::Staking, EndpointCapability::Broadcast],
        ),
        _ => (None, &[EndpointCapability::Broadcast]),
    }
}

impl WalletService {
    /// The stored sends this build can read, newest first.
    #[cfg(test)]
    pub(crate) async fn list_sends(&self) -> Result<Vec<SendArtifact>, SpectraBridgeError> {
        let stored = self.stored_sends().await?;
        Ok(stored.sends.into_iter().map(|send| send.artifact).collect())
    }

    pub async fn build_send(
        &self,
        request: crate::send::SendExecutionRequest,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let this = &this;
            this.build_send_with_review(request, None).await
        })
        .await
    }
}

impl WalletService {
    pub(super) async fn load_send_artifact(
        &self,
        id: String,
    ) -> Result<StoredSend, SpectraBridgeError> {
        let db = self.bound_database().await?;
        Ok(tokio::task::spawn_blocking(move || crate::wallet_db::send_load(&db, &id)).await??)
    }

    /// The send `id` as its row states it, to follow what the network says of
    /// it and for nothing else ([`crate::wallet_db::send_load_stated`]).
    pub(super) async fn load_stated_send(
        &self,
        id: String,
    ) -> Result<StoredSend, SpectraBridgeError> {
        let db = self.bound_database().await?;
        Ok(
            tokio::task::spawn_blocking(move || crate::wallet_db::send_load_stated(&db, &id))
                .await??,
        )
    }

    /// Store `stored` as signed with `submission`, which consumes
    /// `reservations`.
    pub(super) async fn store_signed(
        &self,
        stored: &mut StoredSend,
        submission: crate::send::payload::PreparedSubmission,
        reservations: &[crate::send::reservation::Reservation],
    ) -> Result<(), SpectraBridgeError> {
        stored.view.stage = SendStage::Signed;
        stored.view.signed_payload = Some(submission.payload.to_string());
        stored.view.transaction_hash = submission.transaction_hash.clone();
        stored.submission = Some(submission);
        stored.view.revision += 1;
        // Frees what an expired one held; any other holder refuses the save.
        self.reserved_by(stored.view.chain_id, reservations).await?;
        self.save_send_artifact(stored, reservations).await
    }

    /// Store a newly prepared artifact and return what a front end reviews.
    pub(super) async fn save_prepared_send(
        &self,
        new: crate::send::stages::NewArtifact,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let state = self.app_state().await;
        let stored = StoredSend::prepared(new, |request, fee| {
            super::send_preflight::review_values(&state, request, fee)
        })?;
        self.prove_coins(stored.view.chain_id, &stored.account_coins())
            .await?;
        self.save_send_artifact(&stored, &[]).await?;
        Ok(stored.view)
    }

    /// Which signed send holds each of `reservations` on `chain`, by the
    /// reservation's key and the send's id; one that is free is not in the
    /// answer. A send that has expired gives back what it holds first: a
    /// transaction the network can no longer include consumes nothing, and
    /// one that was included moved the counter on or spent the coin, so what
    /// is built on what the network holds now does not ask for it. A holder
    /// that has not expired, or whose expiry cannot be read, keeps what it
    /// reserves.
    pub(super) async fn reserved_by(
        &self,
        chain: Chain,
        reservations: &[crate::send::reservation::Reservation],
    ) -> Result<std::collections::HashMap<String, String>, SpectraBridgeError> {
        if reservations.is_empty() {
            return Ok(Default::default());
        }
        let resources: Vec<String> = reservations.iter().map(|r| r.key(chain)).collect();
        let db = self.bound_database().await?;
        let mut held = {
            let db = db.clone();
            tokio::task::spawn_blocking(move || {
                crate::wallet_db::send_reservation_holders(&db, &resources)
            })
            .await??
        };
        let holders: std::collections::HashSet<String> = held.values().cloned().collect();
        for id in holders {
            // One this build cannot read cannot be asked whether it expired.
            let Ok(holder) = self.load_stated_send(id.clone()).await else {
                continue;
            };
            if holder.submission.is_none()
                || !self
                    .signed_send_expired(chain, &holder)
                    .await
                    .unwrap_or(false)
            {
                continue;
            }
            held.retain(|_, holder| *holder != id);
            let _writer = self.state_writer.lock().await;
            let db = db.clone();
            tokio::task::spawn_blocking(move || {
                crate::wallet_db::send_release_reservations(&db, &id)
            })
            .await??;
        }
        Ok(held)
    }

    /// Refuse to sign the payment another send makes while nobody knows what
    /// became of that one: it was submitted, no node said it took it, and it
    /// has not settled. The network may take both, each on its own coins or
    /// nonce, and the recipient would be paid twice. Not when the two
    /// consume one resource, as a replacement and what it replaces do: only
    /// one of those can land. A Monero send with a signed cancel counts as
    /// unknown until one of the two settles.
    pub(super) async fn refuse_unresolved_repeat(
        &self,
        stored: &StoredSend,
        reservations: &[crate::send::reservation::Reservation],
    ) -> Result<(), SpectraBridgeError> {
        let db = self.bound_database().await?;
        let chain = stored.view.chain_id;
        let wallet = stored.view.wallet_id.clone();
        let mut unresolved = tokio::task::spawn_blocking(move || {
            crate::wallet_db::sends_of_unknown_outcome(&db, chain, &wallet)
        })
        .await??;
        unresolved.extend(
            self.cancelled_monero_sends(chain, &stored.view.wallet_id)
                .await?,
        );
        for earlier in unresolved {
            if earlier.view.id != stored.view.id
                && super::send_execution::same_payment(&earlier, stored)
                && !earlier
                    .reservations()?
                    .iter()
                    .any(|reservation| reservations.contains(reservation))
            {
                return Err(SpectraBridgeError::failed(
                    super::send_execution::UNRESOLVED,
                    [&earlier.view.id],
                ));
            }
        }
        Ok(())
    }

    /// [`Self::discard_send`], under the sender's lock a broadcast takes, so
    /// neither sees the other half done. Another process is held off by the
    /// revision: a broadcast stores its attempts over the revision it read
    /// before it sends anything, so one that finds the send gone sends
    /// nothing, and a discard that finds it moved on deletes nothing.
    pub(super) async fn discard_stored_send(&self, id: String) -> Result<(), SpectraBridgeError> {
        let Ok(initial) = self.load_send_artifact(id.clone()).await else {
            return self.discard_unreadable_send(id).await;
        };
        let chain = initial.view.chain_id;
        let _guard = self.lock_sender(chain, &initial.view.sender).await?;
        let stored = self.load_send_artifact(id.clone()).await?;
        let record = self.history_record(&id).await?;
        // A repaired neuron has no attempt of its own yet, and its record is
        // of the funding that is on chain.
        let submitted = !stored.view.attempts.is_empty()
            || record.is_some()
            || !stored.icp_staking_receipts.is_empty();
        let cannot_land = submitted
            && !stored.view.attempts.is_empty()
            && !matches!(stored.prepared, PreparedPayload::IcpStaking(_))
            && record.is_some_and(|record| record.status == TransactionStatus::Failed)
            && self.signed_send_expired(chain, &stored).await?;
        if submitted && !cannot_land {
            return Err(submitted_refusal());
        }
        let _writer = self.state_writer.lock().await;
        let db = self.bound_database().await?;
        tokio::task::spawn_blocking(move || {
            crate::wallet_db::send_discard(&db, &id, stored.view.revision, cannot_land)
        })
        .await??;
        Ok(())
    }

    /// [`Self::discard_send`] for one this build cannot read, which no
    /// broadcast of its own can be sending.
    async fn discard_unreadable_send(&self, id: String) -> Result<(), SpectraBridgeError> {
        let _writer = self.state_writer.lock().await;
        let db = self.bound_database().await?;
        let discarded = tokio::task::spawn_blocking(move || {
            crate::wallet_db::send_discard_unreadable(&db, &id)
        })
        .await??;
        if !discarded {
            return Err(submitted_refusal());
        }
        Ok(())
    }

    pub(super) async fn save_send_artifact(
        &self,
        stored: &StoredSend,
        reservations: &[crate::send::reservation::Reservation],
    ) -> Result<(), SpectraBridgeError> {
        let _writer = self.state_writer.lock().await;
        let state = self.app_state().await;
        super::send_execution::send_chain_for(
            &state,
            &stored.view.wallet_id,
            stored.view.chain_id,
        )?;
        let db = self.bound_database().await?;
        let stored = stored.clone();
        let reservations = reservations.to_vec();
        tokio::task::spawn_blocking(move || {
            crate::wallet_db::send_save(&db, &stored, &reservations)
        })
        .await??;
        Ok(())
    }
    async fn broadcast_send_owned(
        &self,
        id: String,
        endpoints: Vec<String>,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let initial = self.load_send_artifact(id.clone()).await?;
        let chain = initial.view.chain_id;
        let _guard = self.lock_sender(chain, &initial.view.sender).await?;
        let mut stored = self.load_send_artifact(id).await?;
        let submission = stored.submission.clone().ok_or_else(|| {
            SpectraBridgeError::failure("Transaction must be signed before broadcasting")
        })?;
        if endpoints.is_empty() {
            return Err(SpectraBridgeError::failure(
                "Select at least one broadcast endpoint",
            ));
        }
        let chain = stored.view.chain_id;
        let icp_staking = matches!(&stored.prepared, PreparedPayload::IcpStaking(_));
        let shielded = matches!(&stored.prepared, PreparedPayload::ZcashShielded(_));
        // The endpoints configured to take it, whether or not their networks
        // are checked yet: each one chosen is checked below.
        let (api, required) = broadcast_route(&stored.prepared);
        let configured: Vec<String> = match api {
            Some(api) => self.configured_api_endpoints(chain, api, required).await,
            None => self
                .configured_chain_endpoints(chain, required)
                .await
                .into_iter()
                .map(|endpoint| endpoint.url)
                .collect(),
        };
        let mut unique = std::collections::HashSet::new();
        // Validate every destination before submitting to any of them.
        for endpoint in &endpoints {
            if !configured.contains(endpoint) || !unique.insert(endpoint) {
                return Err(SpectraBridgeError::failure(
                    "Select distinct configured broadcast endpoints",
                ));
            }
            if shielded {
                let server = crate::api::endpoint::Endpoint {
                    api: EndpointApi::Lightwalletd,
                    url: endpoint.clone(),
                };
                self.network_checks.admit(chain, vec![server]).await?;
            } else if !icp_staking {
                self.validate_broadcast_endpoint(chain, endpoint).await?;
            }
        }
        if !stored.view.attempts.is_empty()
            && matches!(&stored.prepared, PreparedPayload::Substrate(_))
        {
            let record = self.history_record(&stored.view.id).await?.ok_or_else(|| {
                SpectraBridgeError::failure("Missing journaled submission record")
            })?;
            if record.status != TransactionStatus::Pending {
                return Err(SpectraBridgeError::failure(
                    "Substrate operation is already final; do not rebroadcast",
                ));
            }
            let hash = submission
                .transaction_hash
                .as_deref()
                .ok_or_else(|| SpectraBridgeError::failure("Missing committed extrinsic hash"))?;
            if let Some(outcome) = self.poll_substrate_send(chain, &record, hash).await? {
                self.apply_polled_pending_statuses(
                    chain,
                    vec![crate::store::ResolvedPendingStatus {
                        id: record.id.clone(),
                        status: crate::store::wallet_domain::TransactionStatus::executed(
                            outcome.succeeded,
                        ),
                        confirmations: None,
                        receipt_block_number: Some(
                            i64::try_from(outcome.block_number)
                                .map_err(SpectraBridgeError::failure)?,
                        ),
                        evm_receipt_cost: None,
                    }],
                    Some(vec![record]),
                )
                .await?;
                return Err(SpectraBridgeError::failure(if outcome.succeeded {
                    "Transaction is already confirmed"
                } else {
                    "Transaction execution failed; do not rebroadcast"
                }));
            }
            stored = self.load_send_artifact(stored.view.id.clone()).await?;
        }
        // An expired local signature may already have executed. Read the exact
        // committed hash before rejecting expiry or resubmitting saved bytes.
        // An absent result is still pending; failed reads never claim a refund.
        // A Bitcoin stake's transaction never expires, and Bitcoin takes the
        // same bytes again as the one transaction they are.
        if !stored.view.attempts.is_empty()
            && !icp_staking
            && !matches!(&stored.prepared, PreparedPayload::Babylon(_))
            && (stored.view.staking.is_some() && chain != Chain::Polkadot
                || matches!(
                    &stored.prepared,
                    PreparedPayload::Ton { .. }
                        | PreparedPayload::Aptos(_)
                        | PreparedPayload::Algorand(_)
                        | PreparedPayload::Filecoin(_)
                        | PreparedPayload::Starknet(_)
                        | PreparedPayload::Hedera(_)
                        | PreparedPayload::Sui(_)
                        | PreparedPayload::SuiMerge(_)
                        | PreparedPayload::Near { .. }
                        | PreparedPayload::NearFunctionCall(_)
                        | PreparedPayload::NearDeleteKey(_)
                ))
        {
            let crate::registry::PendingStatusPoll::TransactionStatus(api) =
                chain.pending_status_poll()
            else {
                return Err(SpectraBridgeError::failure(
                    "Missing exact transaction status reader",
                ));
            };
            let record = self.history_record(&stored.view.id).await?.ok_or_else(|| {
                SpectraBridgeError::failure("Missing journaled submission record")
            })?;
            match self
                .fetch_pending_transaction_status(chain, api, &record)
                .await?
            {
                crate::api::transaction_status::TransactionStatus::Pending => {}
                crate::api::transaction_status::TransactionStatus::Confirmed {
                    succeeded,
                    block,
                } => {
                    self.apply_polled_pending_statuses(
                        chain,
                        vec![crate::store::ResolvedPendingStatus {
                            id: record.id.clone(),
                            status: crate::store::wallet_domain::TransactionStatus::executed(
                                succeeded,
                            ),
                            confirmations: None,
                            receipt_block_number: block
                                .map(i64::try_from)
                                .transpose()
                                .map_err(SpectraBridgeError::failure)?,
                            evm_receipt_cost: None,
                        }],
                        Some(vec![record]),
                    )
                    .await?;
                    return Err(SpectraBridgeError::failure(if succeeded {
                        "Transaction is already confirmed"
                    } else {
                        "Transaction execution failed; do not rebroadcast"
                    }));
                }
            }
        }
        if let PreparedPayload::Substrate(transaction) = &stored.prepared {
            for endpoint in &endpoints {
                transaction
                    .validate_for_submission(
                        &SubstrateClient::new(Arc::new(vec![endpoint.clone()])),
                        chain,
                    )
                    .await?;
            }
        } else if !matches!(&stored.prepared, PreparedPayload::Babylon(_)) {
            // A Bitcoin stake's registration is read with its state below.
            self.validate_signed_expiry(chain, &stored).await?;
        }
        // NEAR bytes do not cap the gas price. Pending retries must still fit
        // the reviewed budget and current spendable balance after checking the
        // original transaction's execution result and reference block above.
        if stored.view.attempts.is_empty()
            || matches!(
                &stored.prepared,
                PreparedPayload::Near { .. }
                    | PreparedPayload::NearFunctionCall(_)
                    | PreparedPayload::NearDeleteKey(_)
            )
        {
            if stored.view.staking.is_some() {
                self.validate_staking_protocol_state(&stored).await?;
            } else {
                self.validate_prepared_protocol_state(chain, &stored)
                    .await?;
            }
        }
        let existing = self.history_record(&stored.view.id).await?;
        let mut history = match existing {
            Some(record) => {
                if record.status == TransactionStatus::Confirmed {
                    return Err(SpectraBridgeError::failure(
                        "Transaction is already confirmed",
                    ));
                }
                if let Some(reason) = super::send_records::replaced_reason(&record) {
                    return Err(SpectraBridgeError::failure(reason));
                }
                record
            }
            None => {
                self.begin_send_record(chain, &stored.request, &stored.view.sender)
                    .await?
            }
        };
        history.id = stored.view.id.clone();
        history.kind = stored.view.kind();
        match &stored.view.operation {
            // Of the token or collection whose approval goes, not of the coin
            // the call moves none of. As in a provider's row, a contract no
            // token list names is shown as itself.
            Some(crate::send::stages::WalletOperation::RevokeApproval { token, .. }) => {
                history.deployment_id =
                    crate::catalog::tokens::deployment_id_for(chain, Some(token));
                (history.symbol, history.asset_display_name) =
                    super::send_records::send_asset_names(
                        &self.app_state().await,
                        chain,
                        Some(token),
                    );
            }
            // A transfer like any other, of an asset that is one token: an
            // EVM indexer's row for it has this identity, and replaces this
            // one. An inscription's row stays beside the indexer's row of
            // the coin the transaction moves. A Cardano NFT's is the native
            // asset's own, as any token send's.
            Some(crate::send::stages::WalletOperation::TransferNft {
                contract,
                standard,
                token_id,
                collection,
                ..
            }) if chain.is_evm() || *standard == crate::registry::NftStandard::Ordinals => {
                history.deployment_id = Some(crate::catalog::tokens::nft_deployment_id(
                    chain, *standard, contract, token_id,
                ));
                history.asset_display_name =
                    crate::catalog::tokens::nft_display_name(collection, token_id);
                history.symbol = stored.view.symbol.clone();
            }
            _ => {}
        }
        history.created_at_unix = stored.view.created_at;
        if icp_staking {
            // A repaired neuron reuses its original history identity, while the
            // reviewed management revision has new ingress request IDs.
            history.status = TransactionStatus::Pending;
            history.failure_reason = None;
            history.transaction_hash = submission.transaction_hash.clone();
        } else if history.transaction_hash.is_none() {
            history.transaction_hash = submission.transaction_hash.clone();
        }
        history.nonce = submission
            .nonce
            .map(i64::try_from)
            .transpose()
            .map_err(|_| SpectraBridgeError::failure("Nonce exceeds history range"))?;
        // A Hedera endpoint is an address book, and any one of them leads to
        // the same reviewed nodes. Two walks over those side by side could
        // leave the transfer with two nodes, each of which is charged for
        // (`api::hedera_hapi`), so one book is read: the first chosen.
        let mut endpoints = endpoints;
        if matches!(&stored.prepared, PreparedPayload::Hedera(_)) {
            endpoints.truncate(1);
        }
        // Every selected endpoint gets the payload at once. Each attempt is
        // saved as uncertain, with the history record, before anything is
        // sent, so a crash mid-way never loses the record of a submission.
        let first = stored.view.attempts.len();
        let mut submissions = Vec::with_capacity(endpoints.len());
        for endpoint in endpoints {
            let api = if icp_staking {
                Some(EndpointApi::IcpReplica)
            } else if shielded {
                Some(EndpointApi::Lightwalletd)
            } else {
                self.endpoint_api(chain, &endpoint).await
            }
            .ok_or_else(|| {
                SpectraBridgeError::failure(
                    "Endpoint does not support broadcasts on the selected network",
                )
            })?;
            stored.view.attempts.push(BroadcastAttempt {
                endpoint: endpoint.clone(),
                attempted_at: crate::store::now_unix(),
                outcome: SubmissionOutcome::Uncertain,
                transaction_hash: None,
                detail: "Submission outcome unknown; retry only this signed payload".into(),
            });
            submissions.push((api, endpoint));
        }
        stored.view.selected_endpoints = submissions
            .iter()
            .map(|(_, endpoint)| endpoint.clone())
            .collect();
        stored.view.revision += 1;
        self.begin_submission(&stored, &history).await?;
        let submission = &submission;
        let artifact_id = &stored.view.id;
        let results =
            futures::future::join_all(submissions.into_iter().map(|(api, endpoint)| async move {
                match &submission.payload {
                    crate::send::payload::SignedPayload::IcpStaking(calls) => {
                        self.broadcast_icp_staking_at(&endpoint, artifact_id, calls)
                            .await
                    }
                    payload => {
                        self.broadcast_at(chain, api, Arc::new(vec![endpoint]), payload)
                            .await
                    }
                }
            }))
            .await;
        for (offset, result) in results.into_iter().enumerate() {
            let attempt = &mut stored.view.attempts[first + offset];
            match result {
                Ok(hash)
                    if submission.transaction_hash.as_ref().is_none_or(|expected| {
                        // Hex ids are one id in either case.
                        if chain.is_evm() || chain.mainnet_counterpart() == Chain::Cardano {
                            expected.eq_ignore_ascii_case(&hash)
                        } else {
                            expected == &hash
                        }
                    }) =>
                {
                    attempt.outcome = SubmissionOutcome::Accepted;
                    attempt.transaction_hash = Some(hash);
                    attempt.detail =
                        "Node accepted the transaction; on-chain confirmation is pending".into();
                    if icp_staking {
                        attempt.detail = "Every ICP funding and governance step has a verified execution receipt".into();
                    }
                }
                Ok(_) => {
                    attempt.detail =
                        "Node returned a different transaction identifier; submission is uncertain"
                            .into();
                }
                Err(error) => {
                    attempt.detail = error.to_string();
                }
            }
            let (level, message) = if attempt.outcome == SubmissionOutcome::Accepted {
                (
                    crate::service::DiagnosticLogLevel::Info,
                    format!("Broadcast accepted by {}.", attempt.endpoint),
                )
            } else {
                (
                    crate::service::DiagnosticLogLevel::Warning,
                    format!(
                        "Broadcast to {} uncertain: {}",
                        attempt.endpoint, attempt.detail
                    ),
                )
            };
            self.record_event(
                level,
                "Broadcast",
                message,
                Some(chain),
                submission.transaction_hash.clone(),
            )
            .await;
        }
        stored.view.revision += 1;
        self.save_send_artifact(&stored, &[]).await?;
        if let Some(accepted) = stored
            .view
            .attempts
            .get(first..)
            .unwrap_or_default()
            .iter()
            .find(|a| a.outcome == SubmissionOutcome::Accepted)
        {
            history.transaction_hash = accepted.transaction_hash.clone();
            history.failure_reason = None;
            // A send that had failed is in a node's hands again: pending, so
            // that the poll reads what comes of it.
            history.status = if icp_staking {
                TransactionStatus::Confirmed
            } else {
                TransactionStatus::Pending
            };
            let replacement = history.transaction_hash.clone();
            self.save_send_record(history).await?;
            // A send a node accepted outbids the wallet's others at its nonce.
            self.settle_nonce_sends(chain, None).await?;
            // The first time alone, so one the user removed stays removed.
            // The transaction is out either way.
            if let Some(crate::send::stages::WalletOperation::DeploySafe { safe, .. }) =
                &stored.view.operation
                && !stored.view.attempts[..first]
                    .iter()
                    .any(|attempt| attempt.outcome == SubmissionOutcome::Accepted)
                && let Err(error) = self.watch_deployed_safe(chain, safe).await
            {
                self.record_event(
                    crate::service::DiagnosticLogLevel::Warning,
                    "Broadcast",
                    format!("The new Safe {safe} is not watched: {error}"),
                    Some(chain),
                    None,
                )
                .await;
            }
            if let (
                Some(crate::send::stages::WalletOperation::ReplaceTransaction { replaced, .. }),
                Some(replacement),
            ) = (&stored.view.operation, replacement)
            {
                self.mark_replaced(&stored.view.wallet_id, chain, replaced, replacement)
                    .await?;
            }
        }
        Ok(stored.view)
    }
}

impl WalletService {
    async fn build_send_with_review(
        &self,
        mut request: crate::send::SendExecutionRequest,
        review: Option<SendArtifactReview>,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let chain = request.chain_id;
        request.memo = request
            .memo
            .as_ref()
            .map(|memo| memo.validated(chain))
            .transpose()?;
        crate::send::solana::parse_references(chain, &request.references)?;
        crate::send::scanned_payment::refuse_expired(
            request.expires_at,
            crate::store::now_unix() as u64,
        )?;
        super::send_execution::validate_execution_amount(chain, &request)?;
        let state = self.app_state().await;
        if let Some(contract) = &request.contract_address {
            let normalized =
                crate::catalog::tokens::normalize_token_identifier(Some(contract.clone()), chain);
            let tracked = state.token_preferences.iter().find(|p| {
                p.token.chain_id == chain
                    && crate::catalog::tokens::normalize_token_identifier(
                        Some(p.token.contract.clone()),
                        chain,
                    ) == normalized
            });
            let standard = crate::catalog::tokens::resolve_token_standard(
                chain,
                tracked
                    .and_then(|p| p.token.token_standard)
                    .or(request.token_standard),
                contract,
            )?;
            if request
                .token_standard
                .is_some_and(|requested| requested != standard)
            {
                return Err(SpectraBridgeError::invalid(
                    "requested token protocol differs from tracked deployment",
                ));
            }
            request.contract_address = Some(crate::catalog::tokens::validate_protocol_identifier(
                chain, standard, contract,
            )?);
            if !chain.sends_token_standard(standard) {
                return Err(SpectraBridgeError::refused(
                    "Sending %@ tokens is not supported on %@.",
                    [standard.to_string(), chain.chain_display_name().to_string()],
                ));
            }
            request.token_standard = Some(standard);
        }
        super::send_execution::send_chain_for(&state, &request.wallet_id, chain)?;
        let wallet = state
            .wallets
            .iter()
            .find(|w| w.id == request.wallet_id)
            .ok_or_else(|| SpectraBridgeError::failure("Wallet removed"))?;
        let sender = wallet
            .address_on(chain)
            .ok_or_else(|| SpectraBridgeError::failure("Wallet has no address on this network"))?
            .to_string();
        // Every recipient passes the network's address rule, the further
        // ones too: a stage's script parser reads forms the rule refuses,
        // as a P2SH address on a network that no longer pays one.
        for address in std::iter::once(&request.to_address)
            .chain(request.additional_payments.iter().map(|p| &p.address))
        {
            if !crate::send::flow::is_valid_send_address(chain, address.clone()) {
                return Err(SpectraBridgeError::failure(
                    "Invalid destination for selected network",
                ));
            }
            let token = request.contract_address.as_deref();
            crate::send::flow::refuse_lost_payment(chain, address, token)?;
        }
        let prepared = if chain.is_evm() {
            let mut overrides = request
                .evm_overrides
                .clone()
                .unwrap_or_default()
                .resolve(chain)?;
            match overrides.nonce {
                Some(nonce) => self.refuse_evm_nonce_gap(chain, &sender, nonce).await?,
                None => overrides.nonce = Some(self.next_send_nonce(chain, &sender).await?),
            }
            let token_decimals = match &request.contract_address {
                Some(contract) => {
                    let decimals = u32::from(
                        self.token_decimals(chain, contract, MetadataRead::Fresh)
                            .await?,
                    );
                    if request.token_decimals.is_some_and(|d| d != decimals) {
                        return Err(SpectraBridgeError::failure(
                            "Token decimals do not match the selected network",
                        ));
                    }
                    request.token_decimals = Some(decimals);
                    Some(decimals)
                }
                None => None,
            };
            let crate::send::evm::TransferCall { to, value, data } =
                crate::send::evm::transfer_call(
                    chain,
                    &request.to_address,
                    &request.amount_str,
                    request.contract_address.as_deref().zip(token_decimals),
                )?;
            let client = self.evm_build_client(chain).await?;
            PreparedPayload::Evm(
                crate::send::evm::prepare_transfer(&client, &sender, &to, value, &data, &overrides)
                    .await?,
            )
        } else {
            self.prepare_staged_protocol(chain, &mut request, &sender)
                .await?
        };
        if let PreparedPayload::Evm(transaction) = &prepared {
            let budget = transaction.maximum_fee_wei()?;
            if let Some(reviewed) = &request.fee_amount {
                let reviewed = crate::send::payload::wide_fee_units(
                    reviewed,
                    u32::from(chain.native_decimals()),
                )?;
                if budget > reviewed {
                    return Err(crate::send::error::SendError::invalid(
                        "Network fee changed; build and review again",
                    )
                    .into());
                }
            }
            self.validate_evm_funds(chain, &sender, transaction).await?;
        }
        let signing_payload_hex = hex::encode(match &prepared {
            PreparedPayload::Evm(p) => p.signing_payload()?,
            PreparedPayload::Icp(p) => hex::decode(&p.argument_hex)?,
            PreparedPayload::Substrate(p) => p.signing_payload()?,
            PreparedPayload::Solana(p) => p.message.clone(),
            PreparedPayload::Tron(p) => p.raw.clone(),
            PreparedPayload::Aptos(p) => p.message.clone(),
            PreparedPayload::Algorand(p) => p.bytes_to_sign()?,
            PreparedPayload::Vechain(p) => p.unsigned()?,
            PreparedPayload::Sui(p) => {
                let mut bytes = vec![0, 0, 0];
                bytes.extend(&p.bytes);
                bytes
            }
            _ => Vec::new(),
        });
        let mut review = match review {
            Some(review) => review,
            None => self.staged_send_review(&request).await?,
        };
        review.adopt_transfer_terms(prepared.transfer_terms(request.token_decimals));
        if let PreparedPayload::Tron(transfer) = &prepared
            && let Some(pool) = transfer.pool
        {
            review.warnings.push(ReviewWarning::SharedBandwidth {
                burn: crate::amount::decimal::from_units(
                    u128::from(pool.sun),
                    u32::from(chain.native_decimals()),
                ),
                covered: pool.covered,
            });
        }
        // A stage that prices its own payload writes that fee back into the
        // request, and it is the one the review states: the quote's figure
        // was read earlier, from another answer, and the digest a signature
        // approves has to bind what the transaction pays.
        if let (Some(shown), Some(priced)) = (&mut review.network_fee, &request.fee_amount)
            && shown.amount != *priced
        {
            shown.amount = priced.clone();
            shown.value = None;
            review.total = super::owned_send::send_total(
                chain.pays_own_fee(request.contract_address.as_deref()),
                &request.amount_str,
                Some(priced),
            );
        }
        if let PreparedPayload::AccountTransfer(transfer) = &prepared {
            let networks = transfer.valid_beside(chain);
            if !networks.is_empty() {
                review.warnings.push(ReviewWarning::Replayable { networks });
            }
            // An account transfer's fee is the prepared one, and what leaves
            // the wallet every payment and that fee. A rune's send pays its
            // recipient the rune and the least output that carries it.
            let decimals = u32::from(chain.native_decimals());
            review.network_fee = Some(NetworkFee {
                amount: crate::amount::decimal::from_units(u128::from(transfer.fee), decimals),
                bound: FeeBound::Exact,
                value: None,
                ceiling: None,
            });
            match (&request.contract_address, request.token_decimals) {
                (Some(_), Some(places)) => {
                    let sent = crate::amount::decimal::from_units(
                        crate::amount::input::parse_raw_amount(&request.amount_str, places)?,
                        places,
                    );
                    let carried = transfer.outputs.first().map_or(0, |(_, value)| *value);
                    review.adopt_transfer_terms(Some(crate::send::stages::AssetTransferTerms {
                        debited: sent.clone(),
                        received: sent,
                        fee: "0".into(),
                        hook_program: None,
                        carried_native: Some(crate::amount::decimal::from_units(
                            u128::from(carried),
                            decimals,
                        )),
                        recipient_registration: None,
                    }));
                }
                _ => {
                    let paid = transfer
                        .outputs
                        .iter()
                        .take(1 + request.additional_payments.len())
                        .try_fold(u128::from(transfer.fee), |sum, (_, value)| {
                            sum.checked_add(u128::from(*value))
                        })
                        .ok_or_else(|| SpectraBridgeError::invalid("payment total overflow"))?;
                    review.total = Some(crate::amount::decimal::from_units(paid, decimals));
                }
            }
        }
        if let PreparedPayload::Monero(transaction) = &prepared {
            // A Monero send's fee is the prepared one, and what leaves the
            // wallet every payment and that fee.
            let decimals = u32::from(chain.native_decimals());
            review.network_fee = Some(NetworkFee {
                amount: crate::amount::decimal::from_units(u128::from(transaction.fee), decimals),
                bound: FeeBound::Exact,
                value: None,
                ceiling: None,
            });
            let paid = transaction
                .payments
                .iter()
                .fold(u128::from(transaction.fee), |sum, payment| {
                    sum + u128::from(payment.amount)
                });
            review.total = Some(crate::amount::decimal::from_units(paid, decimals));
        }
        self.save_prepared_send(crate::send::stages::NewArtifact {
            sender,
            asset: request
                .contract_address
                .clone()
                .unwrap_or_else(|| chain.coin_symbol().into()),
            symbol: super::send_records::send_asset_names(
                &state,
                chain,
                request.contract_address.as_deref(),
            )
            .0,
            staking: None,
            operation: None,
            review,
            signing_payload_hex,
            request,
            prepared,
        })
        .await
    }
}

impl WalletService {
    async fn validate_evm_fee_budget(
        &self,
        chain: Chain,
        transaction: &crate::send::evm::PreparedEvmTransaction,
    ) -> Result<(), SpectraBridgeError> {
        let fees = EvmClient::new(
            self.endpoints_for(chain, &[EndpointCapability::Fee])
                .await?,
            chain.evm_chain_id()?,
        );
        let fresh_extra = fees
            .fetch_rollup_fee(&transaction.signing_payload()?, transaction.gas_limit)
            .await?;
        if fresh_extra > transaction.additional_fee_wei {
            return Err(crate::send::error::SendError::invalid(
                "Network fee changed; build and review again",
            )
            .into());
        }
        Ok(())
    }

    /// Refuses a transaction the sender cannot pay for. One server's word
    /// for a balance is enough: too high, and the network refuses the
    /// transaction or reverts the transfer, paying no more than was
    /// reviewed; too low, and nothing is sent.
    pub(super) async fn validate_evm_funds(
        &self,
        chain: Chain,
        sender: &str,
        transaction: &crate::send::evm::PreparedEvmTransaction,
    ) -> Result<(), SpectraBridgeError> {
        use crate::send::error::SendError;
        let client = EvmClient::new(
            self.endpoints_for(chain, &[EndpointCapability::Balance])
                .await?,
            chain.evm_chain_id()?,
        );
        let balance: u128 = client
            .fetch_balance(sender)
            .await?
            .balance_wei
            .parse()
            .map_err(|_| SendError::invalid("invalid EVM balance"))?;
        let needed = transaction
            .value_wei
            .checked_add(transaction.maximum_fee_wei()?)
            .ok_or_else(|| SendError::invalid("EVM amount plus fee overflow"))?;
        if balance < needed {
            return Err(SendError::insufficient_funds().into());
        }
        // Inspect the transaction's actual transfer, including a calldata override.
        // Other contract calls are simulated by eth_estimateGas and still need native gas.
        if transaction
            .data
            .starts_with(&crate::api::evm_json_rpc::SEL_TRANSFER)
        {
            if transaction.data.len() != 68
                || transaction.data[36..52].iter().any(|byte| *byte != 0)
            {
                return Err(SendError::invalid(
                    "ERC-20 transfer amount exceeds u128 or calldata is malformed",
                )
                .into());
            }
            let amount =
                u128::from_be_bytes(transaction.data[52..68].try_into().expect("ERC-20 amount"));
            let client = EvmClient::new(
                self.endpoints_for(chain, &[EndpointCapability::TokenBalance])
                    .await?,
                chain.evm_chain_id()?,
            );
            if client
                .fetch_erc20_balance_of(&transaction.to, sender)
                .await?
                < amount
            {
                return Err(SendError::insufficient_funds().into());
            }
        }
        Ok(())
    }
}
