//! A Stellar account's signers and thresholds, and what they sign together:
//! payments and changes of the signers themselves.
//!
//! Every Stellar wallet reads its account's signers. An ordinary send
//! signs with the account's master key, so it is refused before signing,
//! saying why, when that key's weight no longer meets the threshold the
//! operation needs: medium for a payment or a trustline, high for a merge.
//! A session is a payment of lumens or of an issued asset, or a change of
//! signers (`SetOptions`), whose sequence number is fixed when it is built
//! and whose time bounds are its deadline: each signer's signature is
//! gathered as data and checked against the account's keys, and the summed
//! weights against the threshold the operation needs, medium for a payment
//! and high for a change, before submission. The signers are read again
//! before every signature and the submission; a session built under other
//! signers, past its deadline or whose sequence was used is refused, and so
//! is one whose fee passes the ceiling or which the ledger, read again,
//! would reject or fail (when built, imported, signed and submitted).
//!
//! A change names the keys that are to sign and their weights, the
//! account's own among them or not. Signers no address names (a hash, a
//! pre-authorized transaction, a signed payload) are not part of what can
//! be asked for, so they stay as they are: the review says so of each, with
//! its weight, and a change that would leave them able to meet the payment
//! threshold without any of the keys named is refused.
use super::signer_change::{self, SignerSet};
use super::*;
use super::{
    MultisigAccount, MultisigOutput, MultisigPermission, MultisigPermissionChange,
    MultisigPolicyChange, MultisigScheme, MultisigSigner, MultisigSignerChange,
    MultisigSignerWeight, MultisigSpend, SessionBody, SessionReview, StoredSession,
};
use crate::api::horizon::MAX_BASE_FEE_STROOPS;
use crate::api::horizon::StellarAccountSigners;
use crate::api::horizon::StellarPaymentState;
use crate::api::horizon::StellarSigners;
use crate::error::LocalizableMessage;
use crate::registry::stellar_asset::StellarAsset;
use crate::send::payload::SignedPayload;
use crate::send::stellar::{StellarSetOptions, StellarSignature};
use crate::send::stellar_issued::PreparedStellarAssetPayment;
use crate::send::stellar_multisig::{
    self as stellar, OwnedMemo, StellarAction, StellarPayment, StellarProposal,
};
use crate::service::pending_status::UnlandedSend;
use crate::store::state::WalletState;

use base64::{Engine, engine::general_purpose::STANDARD};

/// The most keys that sign for an account: twenty signers and its master
/// key.
pub(super) const MAX_SIGNERS: u32 = 21;

/// The account's permissions, as its page and a change of its signers name
/// them.
const LOW: &str = "low threshold";
const MEDIUM: &str = "medium threshold (payments, trustlines)";
const HIGH: &str = "high threshold (signers, thresholds, merging)";

/// How long a session gathers signatures unless asked otherwise.
const DEFAULT_LIFETIME_SECS: u64 = 60 * 60;

/// A session's content: the account's signers as it held them, and the
/// envelope with the signatures gathered, base64.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StellarSession {
    pub signers: StellarSigners,
    pub envelope: String,
}

/// The operation an ordinary send's master key signs needs this threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::service) enum StellarThreshold {
    Medium,
    High,
}

/// A payment of lumens does not create its destination (`CREATE_ACCOUNT`
/// does, which core does not build): one to an account that is not on the
/// network fails there with `PAYMENT_NO_DESTINATION` and pays its fee, so it
/// is refused.
pub(in crate::service) fn require_destination(
    destination: &str,
    exists: bool,
) -> Result<(), SpectraBridgeError> {
    if exists {
        return Ok(());
    }
    Err(SpectraBridgeError::refused(
        "%@ is not on the network, and a payment does not create an account.",
        [destination],
    ))
}

/// A payment of `amount_stroops` lumens with `fee_stroops` that the
/// sender's available balance (above its minimum balance and what its open
/// offers sell) does not cover is rejected (`txINSUFFICIENT_BALANCE`) or
/// fails and pays its fee (`PAYMENT_UNDERFUNDED`), so it is refused. A
/// sender not on the network has nothing to spend.
pub(in crate::service) fn require_funds(
    state: &StellarPaymentState,
    amount_stroops: i64,
    fee_stroops: u64,
) -> Result<(), SpectraBridgeError> {
    let spendable = match &state.sender {
        Some(sender) => sender.spendable_native(state.base_reserve)?,
        None => 0,
    };
    if i128::from(amount_stroops) + i128::from(fee_stroops) > i128::from(spendable) {
        return Err(crate::send::error::SendError::insufficient_funds().into());
    }
    Ok(())
}

/// A session's fee, refused above what a transaction built here bids:
/// [`MAX_BASE_FEE_STROOPS`] for each of its operations. The fee is the most
/// stellar-core charges (its base fee times the operations), whatever the
/// signatures; an envelope another signer wrote states its own.
fn require_fee(proposal: &StellarProposal) -> Result<(), SpectraBridgeError> {
    let ceiling = MAX_BASE_FEE_STROOPS.saturating_mul(proposal.operations() as u64);
    if u64::from(proposal.fee) > ceiling {
        return Err(SpectraBridgeError::refused(
            "The transaction's fee is %@ stroops, above the %@ stroops Spectra bids at most.",
            [u64::from(proposal.fee), ceiling],
        ));
    }
    Ok(())
}

/// A change from `before` to `after` that adds more signers than the
/// account's available balance, less the fee, holds base reserves for fails
/// and pays its fee (`SET_OPTIONS_LOW_RESERVE`), so it is refused. The
/// signers it removes free theirs first, unless some of the account's
/// entries are sponsored for it: which ones is not read, and a sponsored
/// one frees nothing.
fn require_reserve(
    state: &StellarPaymentState,
    account: &str,
    before: &StellarSigners,
    after: &StellarSigners,
    fee: u64,
) -> Result<(), SpectraBridgeError> {
    let gone = |from: &StellarSigners, to: &StellarSigners| {
        from.keys
            .iter()
            .filter(|(key, _)| key != account && to.weight_of(key) == 0)
            .count() as u64
    };
    let (spendable, freed) = match &state.sender {
        Some(sender) if sender.sponsored == 0 => (
            sender.spendable_native(state.base_reserve)?,
            gone(before, after),
        ),
        Some(sender) => (sender.spendable_native(state.base_reserve)?, 0),
        None => (0, 0),
    };
    let reserves = u128::from(gone(after, before).saturating_sub(freed));
    let needed = reserves * u128::from(state.base_reserve) + u128::from(fee);
    if u128::try_from(spendable).unwrap_or(0) < needed {
        return Err(crate::send::error::SendError::InsufficientFunds(
            "Insufficient XLM for the new signers' reserve and the network fee".into(),
        )
        .into());
    }
    Ok(())
}

/// What `account`'s signers `before` become with `set` and its medium
/// threshold and `high`, and the operations that make them so. The low
/// threshold stays, but never above the medium one, which would hold a
/// payment to it.
fn change_to(
    account: &str,
    before: &StellarSigners,
    set: &SignerSet,
    high: u64,
) -> Result<(StellarSigners, Vec<StellarSetOptions>), SpectraBridgeError> {
    let after = StellarSigners {
        keys: set.signers.clone(),
        other: before.other.clone(),
        low: before.low.min(set.threshold),
        medium: set.threshold,
        high,
    };
    let beside = after.keys.iter().filter(|(key, _)| key != account).count() + after.other.len();
    if beside > crate::api::horizon::MAX_SIGNERS {
        return Err(SpectraBridgeError::refused(
            "The account takes at most %@ signers besides its own key, the hashes and pre-authorized transactions among them included.",
            [crate::api::horizon::MAX_SIGNERS],
        ));
    }
    let unnamed: u64 = after.other.iter().map(|(_, weight)| *weight).sum();
    if unnamed >= after.medium {
        return Err(SpectraBridgeError::refused(
            "The account's signers that are hashes or pre-authorized transactions stay, and weigh %@ together: with a threshold of %@ they could pay from the account without any of the signers named. Set a higher threshold.",
            [unnamed, after.medium],
        ));
    }
    let operations = stellar::signer_operations(account, before, &after)?;
    if operations.is_empty() {
        return Err(SpectraBridgeError::invalid(
            "The account already has these signers and this threshold.",
        ));
    }
    Ok((after, operations))
}

/// The signers `operations` leave of `account`'s signers `before`, held to
/// what a change built here is: refused unless those signers, asked for
/// here, give the same operations.
fn changed_signers(
    account: &str,
    before: &StellarSigners,
    operations: &[StellarSetOptions],
    chain: Chain,
) -> Result<StellarSigners, SpectraBridgeError> {
    let read = stellar::signers_after(account, before, operations);
    let unread = || {
        SpectraBridgeError::invalid(
            "The change of signers is not as Spectra writes one for the account's signers now.",
        )
    };
    let rules = MultisigScheme::StellarSigners
        .signer_rules()
        .ok_or_else(unread)?;
    let set = signer_change::checked(
        chain,
        &rules,
        &MultisigSignerChange {
            permission: None,
            signers: read
                .keys
                .iter()
                .map(|(signer, weight)| MultisigSignerWeight {
                    signer: signer.clone(),
                    weight: *weight,
                })
                .collect(),
            threshold: read.medium,
            high_threshold: Some(read.high),
            expires_in_secs: None,
        },
    )?
    .ok_or_else(unread)?;
    let (after, expected) = change_to(account, before, &set, read.high)?;
    if after != read || expected != operations {
        return Err(unread());
    }
    Ok(after)
}

/// A change from `before` to `after` as its signers review it: the
/// account's three permissions, and what else to know of it. Signers no
/// address names are none of the rows: no one here holds a key to them, and
/// counted there they would seem keys that can be lost.
fn policy_change(
    wallet: &WalletState,
    account: &str,
    before: &StellarSigners,
    after: &StellarSigners,
) -> MultisigPolicyChange {
    let set = |signers: &StellarSigners, threshold: u64| SignerSet {
        signers: signers.keys.clone(),
        threshold,
    };
    let permission = |name: &str, threshold: fn(&StellarSigners) -> u64| {
        MultisigPermissionChange::between(
            name.to_string(),
            Some(&set(before, threshold(before))),
            Some(&set(after, threshold(after))),
        )
    };
    let mut warnings: Vec<LocalizableMessage> = after
        .other
        .iter()
        .map(|(key, weight)| {
            LocalizableMessage::new(
                "Signer %@ is a hash or a pre-authorized transaction: it stays, and still counts %@ toward the thresholds.",
                [key.clone(), weight.to_string()],
            )
        })
        .collect();
    let own = after.weight_of(account);
    if own >= after.change_threshold() {
        warnings.push(
            "The account's own key alone could still pay from the account and change its signers."
                .into(),
        );
    } else if own >= after.payment_threshold() {
        warnings.push("The account's own key alone could still pay from the account.".into());
    } else if !wallet.is_watch_only() && before.weight_of(account) >= before.payment_threshold() {
        warnings.push(
            "This wallet's key alone will no longer pay from the account: its Multisig page does, with the signers' signatures."
                .into(),
        );
    }
    MultisigPolicyChange {
        permissions: vec![
            permission(LOW, |signers| signers.low),
            permission(MEDIUM, |signers| signers.medium),
            permission(HIGH, |signers| signers.high),
        ],
        warnings,
    }
}

fn account_address(wallet: &WalletState) -> Result<String, SpectraBridgeError> {
    Ok(wallet
        .address_on(wallet.chain_id)
        .ok_or_else(|| SpectraBridgeError::failure("Wallet has no address on this network"))?
        .to_string())
}

fn signer_views(signers: &StellarSigners, signed: &[String]) -> Vec<MultisigSigner> {
    signers
        .keys
        .iter()
        .chain(&signers.other)
        .map(|(key, weight)| MultisigSigner {
            signer: key.clone(),
            weight: *weight,
            signed: signed.contains(key),
            wallet_id: None,
        })
        .collect()
}

fn decoded(
    session: &StellarSession,
) -> Result<(StellarProposal, Vec<StellarSignature>), SpectraBridgeError> {
    let bytes = STANDARD
        .decode(session.envelope.trim())
        .map_err(|_| SpectraBridgeError::invalid("Not a Stellar transaction envelope."))?;
    Ok(stellar::decode(&bytes)?)
}

/// The weight `proposal` needs of `signers`: the high threshold for a change
/// of them, the medium one for a payment.
fn needed_weight(proposal: &StellarProposal, signers: &StellarSigners) -> u64 {
    match &proposal.action {
        StellarAction::Payment(_) => signers.payment_threshold(),
        StellarAction::SignerChange(_) => signers.change_threshold(),
    }
}

pub(super) fn review(
    wallet: &WalletState,
    session: &StellarSession,
) -> Result<SessionReview, SpectraBridgeError> {
    let chain = wallet.chain_id;
    let passphrase = chain.stellar_network_passphrase()?;
    let (proposal, signatures) = decoded(session)?;
    let account = account_address(wallet)?;
    if stellar::address_of(&proposal.source) != account {
        return Err(SpectraBridgeError::invalid(
            "This transaction spends another account.",
        ));
    }
    let (signed, weight) =
        stellar::signed_weight(&proposal, passphrase, &session.signers, &signatures)?;
    let threshold = needed_weight(&proposal, &session.signers);
    let (outputs, change) = match &proposal.action {
        StellarAction::Payment(payment) => {
            let output = MultisigOutput {
                address: stellar::address_of(&payment.destination),
                value: payment.stroops.to_string(),
                is_change: false,
                data: None,
                asset: payment.asset.as_ref().map(StellarAsset::identifier),
                memo: proposal.memo.as_ref().map(OwnedMemo::text),
                ..Default::default()
            };
            (vec![output], None)
        }
        StellarAction::SignerChange(operations) => {
            let after = changed_signers(&account, &session.signers, operations, chain)?;
            let change = policy_change(wallet, &account, &session.signers, &after);
            (Vec::new(), Some(change))
        }
    };
    let hash = hex::encode(proposal.hash(passphrase)?);
    // What is handed on and submitted carries the signatures that meet the
    // threshold and no more.
    let needed = stellar::needed_signatures(&signed, &session.signers, &signatures, threshold);
    Ok(SessionReview {
        change,
        transaction_id: hash.clone(),
        digest: hash,
        threshold,
        signers: signer_views(&session.signers, &signed),
        inputs: Vec::new(),
        outputs,
        fee: proposal.fee.to_string(),
        sequence: Some(proposal.sequence.to_string()),
        expires_at: Some(proposal.max_time),
        expires_at_height: None,
        complete: weight >= threshold,
        data: STANDARD.encode(proposal.envelope(needed)?),
    })
}

impl WalletService {
    async fn stellar_signers(
        &self,
        chain: Chain,
        address: &str,
    ) -> Result<Option<StellarAccountSigners>, SpectraBridgeError> {
        let endpoints = self
            .endpoints_for(chain, &[EndpointCapability::Verification])
            .await?;
        Ok(HorizonClient::new(endpoints)
            .fetch_account_signers(address)
            .await?)
    }

    /// The account's signers and sequence, refused where it is not on the
    /// network.
    async fn stellar_account_signers(
        &self,
        wallet: &WalletState,
    ) -> Result<StellarAccountSigners, SpectraBridgeError> {
        self.stellar_signers(wallet.chain_id, &account_address(wallet)?)
            .await?
            .ok_or_else(|| SpectraBridgeError::invalid("This account is not on the network yet."))
    }

    /// Refuse a session's transaction as the ledger holds the account now:
    /// its fee above the ceiling, and a payment ([`Self::stellar_payable`])
    /// or a change of signers ([`require_reserve`]) it would reject or fail.
    /// A session built under one balance can be signed and submitted under
    /// another, and an envelope another signer wrote was checked by nobody
    /// here.
    async fn stellar_applicable(
        &self,
        wallet: &WalletState,
        signers: &StellarSigners,
        proposal: &StellarProposal,
    ) -> Result<(), SpectraBridgeError> {
        require_fee(proposal)?;
        match &proposal.action {
            StellarAction::Payment(payment) => {
                self.stellar_payable(wallet, payment, proposal).await
            }
            StellarAction::SignerChange(operations) => {
                let account = account_address(wallet)?;
                let after = stellar::signers_after(&account, signers, operations);
                let state = HorizonClient::new(
                    self.endpoints_for(wallet.chain_id, &[EndpointCapability::Verification])
                        .await?,
                )
                .fetch_payment_state(&account, None)
                .await?;
                require_reserve(&state, &account, signers, &after, u64::from(proposal.fee))
            }
        }
    }

    /// Refuse `payment` where its destination asks for a memo it lacks, and
    /// as a single-key send of the same is: one of lumens to an account not
    /// on the network or beyond the available balance with its fee
    /// ([`require_funds`]); one of an issued asset the account or the
    /// destination has no authorized trustline with the balance or room for
    /// ([`PreparedStellarAssetPayment::plan`]).
    async fn stellar_payable(
        &self,
        wallet: &WalletState,
        payment: &StellarPayment,
        proposal: &StellarProposal,
    ) -> Result<(), SpectraBridgeError> {
        let chain = wallet.chain_id;
        let account = account_address(wallet)?;
        let to = stellar::address_of(&payment.destination);
        let fee = u64::from(proposal.fee);
        if proposal.memo.is_none() {
            self.require_payment_memo(chain, &to, None).await?;
        }
        let Some(asset) = &payment.asset else {
            let state = HorizonClient::new(
                self.endpoints_for(chain, &[EndpointCapability::Verification])
                    .await?,
            )
            .fetch_payment_state(&account, Some(&to))
            .await?;
            require_destination(&to, state.destination_exists.unwrap_or(false))?;
            return require_funds(&state, payment.stroops, fee);
        };
        let horizon = HorizonClient::new(
            self.endpoints_for(
                chain,
                &[
                    EndpointCapability::Verification,
                    EndpointCapability::TokenBalance,
                ],
            )
            .await?,
        );
        PreparedStellarAssetPayment::plan(
            &horizon,
            &account,
            &to,
            &asset.identifier(),
            payment.stroops,
            fee,
        )
        .await?;
        Ok(())
    }

    /// Before an ordinary send builds or signs: the account's master key,
    /// which the wallet holds, still meets the threshold its operation
    /// needs alone.
    pub(in crate::service) async fn validate_stellar_master_key(
        &self,
        chain: Chain,
        sender: &str,
        needs: StellarThreshold,
    ) -> Result<(), SpectraBridgeError> {
        let Some(account) = self.stellar_signers(chain, sender).await? else {
            return Ok(());
        };
        let signers = &account.signers;
        let threshold = match needs {
            StellarThreshold::Medium => signers.payment_threshold(),
            StellarThreshold::High => signers.change_threshold(),
        };
        let weight = signers.weight_of(sender);
        if weight < threshold {
            return Err(SpectraBridgeError::refused(
                "This wallet's key cannot send from the account alone: the operation needs weight %@ and the key holds %@. Spend from it through its signers' Multisig page.",
                [threshold, weight],
            ));
        }
        Ok(())
    }

    pub(super) async fn stellar_account(
        &self,
        wallet: &WalletState,
    ) -> Result<MultisigAccount, SpectraBridgeError> {
        let address = account_address(wallet)?;
        let account = self.stellar_account_signers(wallet).await?;
        let signers = &account.signers;
        let permission = |name: &str, threshold: u64| MultisigPermission {
            name: name.to_string(),
            threshold,
            signers: signer_views(signers, &[]),
            covers: Vec::new(),
        };
        let mut warnings = Vec::new();
        for (key, _) in &signers.other {
            warnings.push(crate::error::LocalizableMessage::new(
                "Signer %@ is a hash or a pre-authorized transaction: it counts toward the thresholds, but no wallet here signs as it.",
                [key],
            ));
        }
        if !wallet.is_watch_only() && signers.weight_of(&address) < signers.payment_threshold() {
            warnings.push(
                "This wallet's key alone no longer meets the threshold a payment needs.".into(),
            );
        }
        Ok(MultisigAccount {
            wallet_id: wallet.id.clone(),
            chain: wallet.chain_id,
            scheme: MultisigScheme::StellarSigners,
            address,
            permissions: vec![
                permission(LOW, signers.low),
                permission(MEDIUM, signers.medium),
                permission(HIGH, signers.high),
            ],
            warnings,
            submission: MultisigScheme::StellarSigners.submission(),
            pays_tokens: MultisigScheme::StellarSigners.pays_tokens(),
            signer_rules: MultisigScheme::StellarSigners.signer_rules(),
            signer_sets: Vec::new(),
            signer_wallet_ids: Vec::new(),
        })
    }

    /// `action` at the account's next sequence, bidding the network's base
    /// fee for each operation and valid until `lifetime` from now, refused
    /// where the ledger now would not take it.
    async fn stellar_session(
        &self,
        wallet: &WalletState,
        account: StellarAccountSigners,
        lifetime: Option<u64>,
        memo: Option<OwnedMemo>,
        action: StellarAction,
    ) -> Result<SessionBody, SpectraBridgeError> {
        let mut proposal = StellarProposal {
            source: crate::derivation::stellar::decode_stellar_address(&account_address(wallet)?)?,
            fee: 0,
            sequence: account
                .sequence
                .checked_add(1)
                .ok_or_else(|| SpectraBridgeError::failure("Sequence exhausted"))?,
            max_time: (crate::store::now_unix() as u64)
                .saturating_add(lifetime.unwrap_or(DEFAULT_LIFETIME_SECS).max(1)),
            memo,
            action,
        };
        let base_fee = HorizonClient::new(
            self.endpoints_for(wallet.chain_id, &[EndpointCapability::Verification])
                .await?,
        )
        .fetch_base_fee()
        .await?;
        proposal.fee = base_fee
            .checked_mul(proposal.operations() as u64)
            .and_then(|fee| u32::try_from(fee).ok())
            .ok_or_else(|| SpectraBridgeError::invalid("Fee overflow"))?;
        self.stellar_applicable(wallet, &account.signers, &proposal)
            .await?;
        Ok(SessionBody::Stellar(StellarSession {
            signers: account.signers,
            envelope: STANDARD.encode(proposal.envelope(&[])?),
        }))
    }

    /// A payment of lumens, or of the asset `spend` names, one of the
    /// wallet's token list, at the account's next sequence and valid until
    /// `spend.expires_in_secs` from now.
    pub(super) async fn create_stellar(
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
        let token = self.spend_token(wallet, spend).await?;
        let decimals = match &token {
            Some(token) => token.decimals,
            None => u32::from(chain.native_decimals()),
        };
        let stroops = crate::amount::decimal::to_units(spend.amount.trim(), decimals)
            .and_then(|units| i64::try_from(units).ok())
            .filter(|units| *units > 0)
            .ok_or_else(|| SpectraBridgeError::invalid("Invalid amount"))?;
        let payment = StellarPayment {
            destination: crate::derivation::stellar::decode_stellar_address(to)?,
            asset: token
                .map(|token| StellarAsset::parse(&token.contract))
                .transpose()?,
            stroops,
        };
        let memo = OwnedMemo::of(crate::send::payment_memo::PaymentMemo::stellar(
            spend.memo.as_ref(),
        )?);
        let account = self.stellar_account_signers(wallet).await?;
        self.stellar_session(
            wallet,
            account,
            spend.expires_in_secs,
            memo,
            StellarAction::Payment(payment),
        )
        .await
    }

    /// A session making `set` the account's signers, its threshold the one a
    /// payment needs and `change.high_threshold` the one the next change
    /// does.
    pub(super) async fn create_stellar_change(
        &self,
        wallet: &WalletState,
        change: &MultisigSignerChange,
        set: Option<SignerSet>,
    ) -> Result<SessionBody, SpectraBridgeError> {
        // The three permissions are thresholds over one set of signers.
        if let Some(name) = change.permission.as_deref()
            && ![LOW, MEDIUM, HIGH].contains(&name)
        {
            return Err(SpectraBridgeError::refused(
                "The account has no permission named %@ to change.",
                [name],
            ));
        }
        let set = set
            .ok_or_else(|| SpectraBridgeError::invalid("The account needs at least one signer."))?;
        let address = account_address(wallet)?;
        let account = self.stellar_account_signers(wallet).await?;
        let (_, operations) = change_to(
            &address,
            &account.signers,
            &set,
            change.high_threshold.unwrap_or(change.threshold),
        )?;
        self.stellar_session(
            wallet,
            account,
            change.expires_in_secs,
            None,
            StellarAction::SignerChange(operations),
        )
        .await
    }

    /// An envelope another signer wrote: refused unless it is this
    /// account's, each signature one of its signers' as they are now, and the
    /// ledger now would take it ([`Self::stellar_applicable`]). A copy of a
    /// transaction an open session holds joins it.
    pub(super) async fn import_stellar(
        &self,
        wallet: &WalletState,
        open: Vec<StoredSession>,
        data: &str,
    ) -> Result<StoredSession, SpectraBridgeError> {
        let account = self.stellar_account_signers(wallet).await?;
        let incoming = StellarSession {
            signers: account.signers,
            envelope: data.trim().to_string(),
        };
        review(wallet, &incoming)?;
        let (proposal, read) = decoded(&incoming)?;
        self.stellar_applicable(wallet, &incoming.signers, &proposal)
            .await?;
        let passphrase = wallet.chain_id.stellar_network_passphrase()?;
        for mut stored in open {
            let SessionBody::Stellar(held) = &stored.body else {
                continue;
            };
            let (held_proposal, mut signatures) = decoded(held)?;
            if held_proposal != proposal {
                continue;
            }
            let (known, _) =
                stellar::signed_weight(&proposal, passphrase, &held.signers, &signatures)?;
            for signature in read {
                let (signer, _) = stellar::signed_weight(
                    &proposal,
                    passphrase,
                    &held.signers,
                    std::slice::from_ref(&signature),
                )?;
                if !known.contains(&signer[0]) && !signatures.contains(&signature) {
                    signatures.push(signature);
                }
            }
            let merged = StellarSession {
                signers: held.signers.clone(),
                envelope: STANDARD.encode(proposal.envelope(&signatures)?),
            };
            review(wallet, &merged)?;
            stored.body = SessionBody::Stellar(merged);
            return Ok(stored);
        }
        Ok(StoredSession::new(wallet, SessionBody::Stellar(incoming)))
    }

    /// The account now, refused unless its signers and thresholds are the
    /// session's, its sequence is the one before the transaction's and the
    /// deadline has not passed.
    async fn stellar_unchanged(
        &self,
        wallet: &WalletState,
        session: &StellarSession,
    ) -> Result<(), SpectraBridgeError> {
        let (proposal, _) = decoded(session)?;
        if crate::store::now_unix() as u64 >= proposal.max_time {
            return Err(SpectraBridgeError::invalid(
                "The transaction's deadline has passed; build it again.",
            ));
        }
        let account = self.stellar_account_signers(wallet).await?;
        if account.signers != session.signers {
            return Err(SpectraBridgeError::invalid(
                "The account's signers or thresholds changed since this session was built; build it again.",
            ));
        }
        if account.sequence.checked_add(1) != Some(proposal.sequence) {
            return Err(SpectraBridgeError::invalid(
                "The account's sequence moved on: another transaction used this one's. Build it again.",
            ));
        }
        Ok(())
    }

    /// Sign the session as `signer_wallet_id`, one of the account's keys,
    /// once the ledger now would take its transaction.
    pub(super) async fn sign_stellar(
        &self,
        wallet: &WalletState,
        stored: &mut StoredSession,
        signer_wallet_id: Option<String>,
        password: Option<zeroize::Zeroizing<String>>,
    ) -> Result<(), SpectraBridgeError> {
        let SessionBody::Stellar(session) = &stored.body else {
            return Err(SpectraBridgeError::failure("not a Stellar session"));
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
        self.stellar_unchanged(wallet, session).await?;
        let (proposal, mut signatures) = decoded(session)?;
        self.stellar_applicable(wallet, &session.signers, &proposal)
            .await?;
        let identity = self
            .resolve_send_identity(
                wallet.chain_id,
                &signer_wallet_id,
                password.as_deref().map(String::as_str),
            )
            .await?;
        if session.signers.weight_of(&identity.from_address) == 0 {
            return Err(SpectraBridgeError::refused(
                "%@ is not one of the account's signers.",
                [signer.name.as_str()],
            ));
        }
        let passphrase = wallet.chain_id.stellar_network_passphrase()?;
        let (signed, _) =
            stellar::signed_weight(&proposal, passphrase, &session.signers, &signatures)?;
        if signed.contains(&identity.from_address) {
            return Err(SpectraBridgeError::invalid(
                "This signer already signed the session.",
            ));
        }
        let bytes = zeroize::Zeroizing::new(hex::decode(identity.private_key_hex.as_str())?);
        let seed: &[u8; 32] = bytes
            .get(..32)
            .and_then(|seed| seed.try_into().ok())
            .ok_or_else(|| SpectraBridgeError::failure("Invalid Stellar seed"))?;
        let signature = stellar::sign(&proposal, passphrase, seed)?;
        signatures.push(signature);
        let (signed, _) =
            stellar::signed_weight(&proposal, passphrase, &session.signers, &signatures)?;
        if !signed.contains(&identity.from_address) {
            return Err(SpectraBridgeError::failure("signature does not verify"));
        }
        stored.body = SessionBody::Stellar(StellarSession {
            signers: session.signers.clone(),
            envelope: STANDARD.encode(proposal.envelope(&signatures)?),
        });
        Ok(())
    }

    /// The session's transaction and its hash, once its signers' weights
    /// meet the threshold it needs, its signers unchanged, its sequence
    /// unused, its deadline not passed and the ledger now taking it.
    pub(super) async fn finished_stellar(
        &self,
        wallet: &WalletState,
        session: &StellarSession,
    ) -> Result<(SignedPayload, String), SpectraBridgeError> {
        self.stellar_unchanged(wallet, session).await?;
        self.stellar_applicable(wallet, &session.signers, &decoded(session)?.0)
            .await?;
        let reviewed = review(wallet, session)?;
        if !reviewed.complete {
            return Err(SpectraBridgeError::invalid(
                "The signers' weights do not yet meet the threshold.",
            ));
        }
        Ok((
            SignedPayload::Base64(reviewed.data),
            reviewed.transaction_id,
        ))
    }

    /// Whether the session's transaction, submitted as `id`, can no longer
    /// land ([`Self::stellar_expired`]).
    pub(super) async fn stellar_session_unlanded(
        &self,
        wallet: &WalletState,
        session: &StellarSession,
        id: &str,
    ) -> Result<UnlandedSend, SpectraBridgeError> {
        if review(wallet, session)?.transaction_id != id {
            return Ok(UnlandedSend::Open);
        }
        let (proposal, _) = decoded(session)?;
        let sequence = u64::try_from(proposal.sequence)
            .map_err(|_| SpectraBridgeError::failure("Invalid Stellar sequence number"))?;
        self.stellar_expired(
            wallet.chain_id,
            &account_address(wallet)?,
            id,
            sequence,
            proposal.max_time,
        )
        .await
    }
}

#[cfg(test)]
#[path = "../tests/multisig_stellar.rs"]
mod tests;
