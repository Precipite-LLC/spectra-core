//! Stellar: building, revalidating, signing and expiring its staged
//! transactions.
use super::protocols::{StagedAmount, require_reviewed_fee};
use super::*;
use crate::api::horizon::StellarPaymentState;
use crate::send::payload::SignedPayload;
use crate::send::payment_memo::PaymentMemo;
use crate::send::preview_types::SendPreview;
use base64::{Engine, engine::general_purpose::STANDARD};

/// How many seconds past a transaction's `maxTime` both this device's clock
/// and the last ledger a Horizon node has read must be before its word that
/// the transaction never landed closes the send: Horizon answers from
/// replicas, which can lag the one that stated the ledger.
const UNLANDED_MARGIN_SECS: u64 = 60;

/// Refuse a payment of `amount_stroops` lumens with `fee_stroops` that
/// stellar-core would fail or reject: one to an account that is not on the
/// network (`PAYMENT_NO_DESTINATION`, which charges the fee), and one the
/// sender's available balance (above its minimum balance and its offers'
/// selling liabilities) does not cover with the fee (`txINSUFFICIENT_BALANCE`,
/// or `PAYMENT_UNDERFUNDED`, which charges it).
fn validate_stellar_payment(
    state: &StellarPaymentState,
    destination: &str,
    amount_stroops: i64,
    fee_stroops: u64,
) -> Result<(), SpectraBridgeError> {
    crate::service::multisig::stellar::require_destination(
        destination,
        state.destination_exists.unwrap_or(false),
    )?;
    let spendable = match &state.sender {
        Some(sender) => sender.spendable_native(state.base_reserve)?,
        None => 0,
    };
    if i128::from(amount_stroops) + i128::from(fee_stroops) > i128::from(spendable) {
        return Err(crate::send::error::SendError::insufficient_funds().into());
    }
    Ok(())
}

/// A Stellar signer's 64-byte key and its public half, from a 32-byte seed
/// or a 64-byte keypair.
fn stellar_signing_key(
    private_key_hex: &str,
) -> Result<(zeroize::Zeroizing<[u8; 64]>, [u8; 32]), SpectraBridgeError> {
    let bytes = zeroize::Zeroizing::new(hex::decode(private_key_hex)?);
    if !matches!(bytes.len(), 32 | 64) {
        return Err(SpectraBridgeError::failure("Invalid Stellar signing key"));
    }
    let seed: &[u8; 32] = bytes[..32]
        .try_into()
        .map_err(|_| SpectraBridgeError::failure("Invalid Stellar seed"))?;
    let public = ed25519_dalek::SigningKey::from_bytes(seed)
        .verifying_key()
        .to_bytes();
    let mut key = zeroize::Zeroizing::new([0u8; 64]);
    key[..32].copy_from_slice(seed);
    key[32..].copy_from_slice(&public);
    Ok((key, public))
}

impl WalletService {
    /// A Stellar send's preview: the base fee, the account's available
    /// balance (above its minimum balance and its offers' selling
    /// liabilities, from the latest ledger) as spendable, and that less the
    /// fee as the maximum.
    pub(in crate::service) async fn preview_stellar_send(
        &self,
        chain: Chain,
        address: &str,
    ) -> Result<SendPreview, SpectraBridgeError> {
        let fee = self.native_fee_estimate(chain).await?.units;
        let state = HorizonClient::new(
            self.endpoints_for(chain, &[EndpointCapability::Verification])
                .await?,
        )
        .fetch_payment_state(address, None)
        .await?;
        let spendable = match &state.sender {
            Some(sender) => sender.spendable_native(state.base_reserve)?.unsigned_abs(),
            None => 0,
        };
        let units = |stroops: u128| {
            crate::amount::decimal::from_units(stroops, u32::from(chain.native_decimals()))
        };
        Ok(SendPreview {
            estimated_network_fee: units(fee),
            spendable_balance: units(u128::from(spendable)),
            max_sendable: units(u128::from(spendable).saturating_sub(fee)),
            ..Default::default()
        })
    }

    /// Refuse a payment of lumens the latest ledger, read now, would reject,
    /// as [`validate_stellar_payment`].
    async fn validate_stellar_payment_state(
        &self,
        chain: Chain,
        sender: &str,
        destination: &str,
        amount_stroops: i64,
        fee_stroops: u64,
    ) -> Result<(), SpectraBridgeError> {
        let state = HorizonClient::new(
            self.endpoints_for(chain, &[EndpointCapability::Verification])
                .await?,
        )
        .fetch_payment_state(sender, Some(destination))
        .await?;
        validate_stellar_payment(&state, destination, amount_stroops, fee_stroops)
    }

    /// Recheck a prepared Stellar transaction against the chain.
    pub(super) async fn validate_stellar_state(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<(), SpectraBridgeError> {
        // So may a Stellar account's master key's weight, or its thresholds.
        let needs = match &stored.prepared {
            PreparedPayload::StellarAccountMerge { .. } => {
                crate::service::multisig::stellar::StellarThreshold::High
            }
            _ => crate::service::multisig::stellar::StellarThreshold::Medium,
        };
        self.validate_stellar_master_key(chain, &stored.view.sender, needs)
            .await?;
        if matches!(
            stored.prepared,
            PreparedPayload::Stellar { .. } | PreparedPayload::StellarAssetPayment(_)
        ) {
            self.require_payment_memo(chain, &stored.view.recipient, stored.request.memo.as_ref())
                .await?;
        }
        match &stored.prepared {
            // The sender's balance or minimum balance, or whether the
            // destination exists, may have changed since the review.
            PreparedPayload::Stellar {
                fee_stroops,
                amount_stroops,
                ..
            } => {
                self.validate_stellar_payment_state(
                    chain,
                    &stored.view.sender,
                    &stored.view.recipient,
                    *amount_stroops,
                    *fee_stroops,
                )
                .await?;
            }
            PreparedPayload::StellarAssetPayment(prepared) => {
                let fresh = crate::send::stellar_issued::PreparedStellarAssetPayment::plan(
                    &HorizonClient::new(
                        self.endpoints_for(
                            chain,
                            &[
                                EndpointCapability::Verification,
                                EndpointCapability::TokenBalance,
                            ],
                        )
                        .await?,
                    ),
                    &stored.view.sender,
                    &stored.view.recipient,
                    &prepared.asset,
                    prepared.amount_stroops,
                    prepared.fee_stroops,
                )
                .await?;
                if !fresh.same_payment(prepared) {
                    return Err(SpectraBridgeError::failure(
                        "The asset payment changed; build and review again",
                    ));
                }
            }
            PreparedPayload::StellarChangeTrust(prepared) => {
                let (fresh, _) = crate::send::stellar_issued::PreparedStellarChangeTrust::plan(
                    &HorizonClient::new(
                        self.endpoints_for(chain, &[EndpointCapability::Verification])
                            .await?,
                    ),
                    &stored.view.sender,
                    &prepared.asset,
                    prepared.removes(),
                    prepared.fee_stroops,
                )
                .await?;
                if !fresh.same_change(prepared) {
                    return Err(SpectraBridgeError::failure(
                        "The trust line changed; build and review again",
                    ));
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) async fn prepare_stellar(
        &self,
        chain: Chain,
        request: &mut crate::send::SendExecutionRequest,
        sender: &str,
        staged: StagedAmount,
    ) -> Result<PreparedPayload, SpectraBridgeError> {
        let StagedAmount { eps, amount, .. } = staged;
        let to = request.to_address.as_str();
        let payload = match chain.mainnet_counterpart() {
            Chain::Stellar if request.contract_address.is_some() => {
                self.validate_stellar_master_key(
                    chain,
                    sender,
                    crate::service::multisig::stellar::StellarThreshold::Medium,
                )
                .await?;
                PreparedPayload::StellarAssetPayment(
                    crate::send::stellar_issued::PreparedStellarAssetPayment::plan(
                        &HorizonClient::new(
                            self.endpoints_for(
                                chain,
                                &[
                                    EndpointCapability::Verification,
                                    EndpointCapability::TokenBalance,
                                ],
                            )
                            .await?,
                        ),
                        sender,
                        to,
                        request.contract_address.as_deref().unwrap_or_default(),
                        i64::try_from(amount)
                            .map_err(|_| SpectraBridgeError::failure("Amount too large"))?,
                        HorizonClient::new(
                            self.endpoints_for(chain, &[EndpointCapability::Fee])
                                .await?,
                        )
                        .fetch_base_fee()
                        .await?,
                    )
                    .await?,
                )
            }
            Chain::Stellar => {
                self.validate_stellar_master_key(
                    chain,
                    sender,
                    crate::service::multisig::stellar::StellarThreshold::Medium,
                )
                .await?;
                let client = HorizonClient::new(eps);
                let fee_stroops = HorizonClient::new(
                    self.endpoints_for(chain, &[EndpointCapability::Fee])
                        .await?,
                )
                .fetch_base_fee()
                .await?;
                let amount_stroops = i64::try_from(amount)
                    .map_err(|_| SpectraBridgeError::failure("Amount too large"))?;
                self.validate_stellar_payment_state(chain, sender, to, amount_stroops, fee_stroops)
                    .await?;
                PreparedPayload::Stellar {
                    sequence: client
                        .fetch_sequence(sender)
                        .await?
                        .checked_add(1)
                        .ok_or_else(|| SpectraBridgeError::failure("Sequence exhausted"))?,
                    fee_stroops,
                    amount_stroops,
                }
            }
            _ => {
                return Err(SpectraBridgeError::failure("Not a Stellar network"));
            }
        };
        // The fee read here is the one the payment carries, so it is the
        // one the review states.
        let fee_stroops = match &payload {
            PreparedPayload::Stellar { fee_stroops, .. } => *fee_stroops,
            PreparedPayload::StellarAssetPayment(payment) => payment.fee_stroops,
            _ => return Err(SpectraBridgeError::failure("Not a Stellar payment")),
        };
        require_reviewed_fee(chain, request, u128::from(fee_stroops))?;
        request.fee_amount = Some(crate::amount::decimal::from_units(
            u128::from(fee_stroops),
            u32::from(chain.native_decimals()),
        ));
        Ok(payload)
    }

    pub(super) async fn sign_staged_stellar(
        &self,
        chain: Chain,
        stored: &StoredSend,
        signer: &crate::service::send_identity::ResolvedSendIdentity,
    ) -> Result<(SignedPayload, Option<String>), SpectraBridgeError> {
        let sequence = match &stored.prepared {
            PreparedPayload::Stellar { sequence, .. }
            | PreparedPayload::StellarAccountMerge { sequence, .. } => *sequence,
            PreparedPayload::StellarAssetPayment(prepared) => prepared.sequence,
            PreparedPayload::StellarChangeTrust(prepared) => prepared.sequence,
            _ => return Err(SpectraBridgeError::failure("Not a Stellar transaction")),
        };
        // The transaction takes the account's next sequence, so nothing may
        // have been sent from it since the review. A merge checks every
        // prerequisite again: the account or its destination may have
        // changed too.
        let unchanged = if let PreparedPayload::StellarAccountMerge { .. } = &stored.prepared {
            let (fresh, ..) = self
                .account_closing(
                    chain,
                    &stored.view.sender,
                    &stored.view.recipient,
                    stored.request.memo.is_some(),
                )
                .await?;
            matches!(fresh, PreparedPayload::StellarAccountMerge { sequence: s, .. } if s == sequence)
        } else {
            HorizonClient::new(
                self.endpoints_for(chain, &[EndpointCapability::Verification])
                    .await?,
            )
            .fetch_sequence(&stored.view.sender)
            .await?
            .checked_add(1)
                == Some(sequence)
        };
        if !unchanged {
            return Err(SpectraBridgeError::failure(
                "Stellar sequence changed; build and review again",
            ));
        }
        let (key, public) = stellar_signing_key(&signer.private_key_hex)?;
        let passphrase = chain.stellar_network_passphrase()?.as_bytes();
        let memo = || PaymentMemo::stellar(stored.request.memo.as_ref());
        let max_time =
            crate::store::now_unix() as u64 + crate::send::stellar::TRANSACTION_LIFETIME_SECS;
        let signed = match &stored.prepared {
            PreparedPayload::Stellar {
                fee_stroops,
                amount_stroops,
                ..
            } => crate::send::stellar::build_signed_payment_xdr(
                &stored.view.sender,
                &stored.view.recipient,
                memo()?,
                None,
                *amount_stroops,
                *fee_stroops,
                sequence,
                max_time,
                passphrase,
                &key,
                &public,
            )?,
            PreparedPayload::StellarAssetPayment(prepared) => {
                crate::send::stellar::build_signed_payment_xdr(
                    &stored.view.sender,
                    &stored.view.recipient,
                    memo()?,
                    Some(&prepared.asset()?),
                    prepared.amount_stroops,
                    prepared.fee_stroops,
                    sequence,
                    max_time,
                    passphrase,
                    &key,
                    &public,
                )?
            }
            PreparedPayload::StellarChangeTrust(prepared) => {
                crate::send::stellar::build_signed_change_trust_xdr(
                    &stored.view.sender,
                    &prepared.asset()?,
                    prepared.limit_stroops,
                    prepared.fee_stroops,
                    sequence,
                    max_time,
                    passphrase,
                    &key,
                    &public,
                )?
            }
            PreparedPayload::StellarAccountMerge { fee_stroops, .. } => {
                crate::send::stellar::build_signed_account_merge_xdr(
                    &stored.view.sender,
                    &stored.view.recipient,
                    memo()?,
                    *fee_stroops,
                    sequence,
                    max_time,
                    passphrase,
                    &key,
                    &public,
                )?
            }
            _ => unreachable!("the sequence match above refused every other payload"),
        };
        // The id Horizon will know it by, from the bytes signed: a node's
        // answer naming another is not taken.
        Ok((
            SignedPayload::Base64(STANDARD.encode(signed.envelope)),
            Some(hex::encode(signed.hash)),
        ))
    }

    /// Whether a signed transaction that a status read did not find landed:
    /// once its `maxTime` is [`UNLANDED_MARGIN_SECS`] behind this device's
    /// clock, a verified Horizon node that has read a ledger closed that far
    /// past it has the transaction, or holds the account short of the
    /// transaction's sequence ([`HorizonClient::fetch_expiry`]). Open until
    /// then, for a node that cannot say, and where another transaction took
    /// the sequence or the account is gone.
    pub(in crate::service) async fn stellar_unlanded(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<crate::service::pending_status::UnlandedSend, SpectraBridgeError> {
        use crate::service::pending_status::UnlandedSend;
        let sequence = match &stored.prepared {
            PreparedPayload::Stellar { sequence, .. }
            | PreparedPayload::StellarAccountMerge { sequence, .. } => *sequence,
            PreparedPayload::StellarAssetPayment(prepared) => prepared.sequence,
            PreparedPayload::StellarChangeTrust(prepared) => prepared.sequence,
            _ => return Ok(UnlandedSend::Open),
        };
        let Some(crate::send::payload::PreparedSubmission {
            payload: SignedPayload::Base64(envelope),
            transaction_hash: Some(hash),
            ..
        }) = &stored.submission
        else {
            return Ok(UnlandedSend::Open);
        };
        let envelope = STANDARD
            .decode(envelope)
            .map_err(|_| SpectraBridgeError::failure("Malformed signed transaction"))?;
        let max_time = crate::send::stellar::max_time(&envelope)?;
        self.stellar_expired(chain, &stored.view.sender, hash, sequence, max_time)
            .await
    }

    /// [`Self::stellar_unlanded`], of a transaction with no stored send, as
    /// a multisig session's is.
    pub(in crate::service) async fn stellar_expired(
        &self,
        chain: Chain,
        account: &str,
        hash: &str,
        sequence: u64,
        max_time: u64,
    ) -> Result<crate::service::pending_status::UnlandedSend, SpectraBridgeError> {
        use crate::api::horizon::StellarExpiry;
        use crate::service::pending_status::UnlandedSend;
        let closes = max_time.saturating_add(UNLANDED_MARGIN_SECS);
        if crate::store::now_unix() < closes as f64 {
            return Ok(UnlandedSend::Open);
        }
        let expiry = HorizonClient::new(
            self.endpoints_for(chain, &[EndpointCapability::Verification])
                .await?,
        )
        .fetch_expiry(account, hash, sequence, closes)
        .await?;
        Ok(match expiry {
            StellarExpiry::Expired => UnlandedSend::Expired,
            StellarExpiry::Landed(status) => UnlandedSend::Landed(status),
        })
    }

    /// Whether a signed Stellar transaction's time bounds have passed.
    pub(super) fn stellar_signature_expired(
        &self,
        stored: &StoredSend,
    ) -> Result<bool, SpectraBridgeError> {
        let Some(crate::send::payload::PreparedSubmission {
            payload: SignedPayload::Base64(envelope),
            ..
        }) = &stored.submission
        else {
            return Ok(false);
        };
        let envelope = STANDARD
            .decode(envelope)
            .map_err(|_| SpectraBridgeError::failure("Malformed signed transaction"))?;
        Ok(crate::store::now_unix() > crate::send::stellar::max_time(&envelope)? as f64)
    }
}

#[cfg(test)]
#[path = "../tests/send_stage_stellar.rs"]
mod tests;
