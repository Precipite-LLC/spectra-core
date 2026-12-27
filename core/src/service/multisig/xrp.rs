//! An XRP Ledger account's signer list, the payments it authorizes and the
//! changes made to it.
//!
//! Every XRP wallet reads its account's policy. An ordinary send signs with
//! the account's master key, so it is refused before signing, saying why,
//! once that key is disabled. A session is a payment of XRP or of an issued
//! currency, or a `SignerListSet`, every field of which is fixed before the
//! first signature: its sequence the account's next, its fee the open
//! ledger's for the transaction and for every signer the list holds, and its
//! `LastLedgerSequence` the deadline for gathering signatures. The list is
//! read again before every signature and the submission; a session built
//! under another list, past its ledger, or whose sequence was used is
//! refused, and so is one whose fee passes the ceiling or that the ledger,
//! read again, would fail (when built, imported, signed and submitted). A
//! payment of an issued currency is planned as an ordinary send of one is,
//! at each of those points.
//!
//! An account without a list gets its first one signed by its own master
//! key, in a session of one signature; any later change is signed by the
//! list it replaces. A change is refused where it would leave no key that
//! signs for the account, or where the account does not hold the reserve
//! the list locks. The account's master key and its regular key sign alone
//! whatever its list says, which the review of a change warns of.
use super::signer_change::SignerSet;
use super::*;
use super::{
    MultisigAccount, MultisigOutput, MultisigPermission, MultisigPermissionChange,
    MultisigPolicyChange, MultisigScheme, MultisigSigner, MultisigSignerChange, MultisigSpend,
    SessionBody, SessionReview, StoredSession,
};
use crate::api::xrpl_json_rpc::XrpAccountPolicy;
use crate::api::xrpl_json_rpc::XrpSignerList;
use crate::api::xrpl_json_rpc::{MAX_FEE_DROPS, XrpPaymentState, XrpReserveState};
use crate::error::LocalizableMessage;
use crate::registry::xrpl_amount::IouValue;
use crate::send::payload::SignedPayload;
use crate::send::xrp::{IssuedAmount, PaymentAmount};
use crate::send::xrp_issued::PreparedXrpIssuedPayment;
use crate::send::xrp_multisig::{self as xrp, XrpAction, XrpSessionTransaction, XrpSignatures};
use crate::service::pending_status::UnlandedSend;
use crate::service::send_stage::xrp::SubmittedXrp;
use crate::store::state::WalletState;

/// The permission a signer list is shown as.
pub(super) const SIGNER_LIST: &str = "signer list";

/// The most signers a signer list holds.
pub(super) const MAX_SIGNERS: u32 = 32;

/// How long a session gathers signatures unless asked otherwise.
const DEFAULT_LIFETIME_SECS: u64 = 60 * 60;
/// What one ledger takes to close, about: how a lifetime in seconds
/// becomes a `LastLedgerSequence`.
const LEDGER_SECONDS: u64 = 4;

/// A session's content: who signed for the account when it was built or read
/// in, the ledger open then, and the transaction with the signatures
/// gathered, as a blob.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct XrpSession {
    /// `None` where the account has no list: its master key signs alone.
    pub list: Option<XrpSignerList>,
    pub keys: XrpOwnKeys,
    pub ledger: u32,
    pub blob: String,
}

/// The keys that sign for an account alone, whatever its signer list says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct XrpOwnKeys {
    pub master_disabled: bool,
    pub regular_key: Option<String>,
}

impl XrpOwnKeys {
    fn of(policy: &XrpAccountPolicy) -> Self {
        Self {
            master_disabled: policy.master_disabled,
            regular_key: policy.regular_key.clone(),
        }
    }
}

fn account_address(wallet: &WalletState) -> Result<String, SpectraBridgeError> {
    Ok(wallet
        .address_on(wallet.chain_id)
        .ok_or_else(|| SpectraBridgeError::failure("Wallet has no address on this network"))?
        .to_string())
}

fn signers(entries: &[(String, u64)], signed: &[String]) -> Vec<MultisigSigner> {
    entries
        .iter()
        .map(|(address, weight)| MultisigSigner {
            signer: address.clone(),
            weight: *weight,
            signed: signed.contains(address),
            wallet_id: None,
        })
        .collect()
}

/// A payment, which only a signer list signs in a session.
fn no_list() -> SpectraBridgeError {
    SpectraBridgeError::invalid("This account has no signer list: its own key signs for it alone.")
}

/// Neither a list nor the master key signs: only a regular key does, which
/// no wallet here holds as the account's.
fn no_signature_here() -> SpectraBridgeError {
    SpectraBridgeError::invalid(
        "The account's master key is disabled and it has no signer list: only its regular key signs for it, which Spectra does not sign with.",
    )
}

/// The `LastLedgerSequence` about `lifetime_secs` after the ledger `from`.
fn last_ledger(from: u32, lifetime_secs: Option<u64>) -> Result<u32, SpectraBridgeError> {
    let lifetime = lifetime_secs.unwrap_or(DEFAULT_LIFETIME_SECS).max(1);
    u64::from(from)
        .checked_add(lifetime.div_ceil(LEDGER_SECONDS))
        .and_then(|last| u32::try_from(last).ok())
        .ok_or_else(|| SpectraBridgeError::invalid("The deadline is past the ledger's range."))
}

/// The open ledger the policy was read at, which a deadline counts from.
fn ledger(policy: &XrpAccountPolicy) -> Result<u32, SpectraBridgeError> {
    policy
        .ledger
        .ok_or_else(|| SpectraBridgeError::failure("The node did not say which ledger it read"))
}

/// The account's next sequence, as the node read it.
fn sequence(policy: &XrpAccountPolicy) -> Result<u32, SpectraBridgeError> {
    policy
        .sequence
        .ok_or_else(|| SpectraBridgeError::failure("The node gave no valid account sequence"))
}

fn decoded(
    session: &XrpSession,
) -> Result<(XrpSessionTransaction, XrpSignatures), SpectraBridgeError> {
    Ok(xrp::decode(&hex::decode(&session.blob)?)?)
}

/// A session's whole fee, refused above [`MAX_FEE_DROPS`], the most one
/// transaction pays whether one key signs it or a list. rippled charges a
/// multi-signed transaction one base fee and one more for each signature it
/// carries (`Transactor::calculateBaseFee`), scaled to the open ledger's
/// level, and destroys it whatever the payment does. A list of 32 at the
/// reference fee of 10 drops costs 330 drops, so the ceiling is passed only
/// above about 60,000 drops a signature. A blob another signer wrote carries
/// a fee of its own and is held to the same ceiling.
fn require_fee(fee_drops: u64) -> Result<(), SpectraBridgeError> {
    if fee_drops > MAX_FEE_DROPS {
        return Err(SpectraBridgeError::refused(
            "The transaction's fee is %@ drops, above the %@ drops Spectra pays at most.",
            [fee_drops, MAX_FEE_DROPS],
        ));
    }
    Ok(())
}

/// The fee of a transaction `list` signs, or the master key alone without
/// one, at the open ledger's fee. Every signer on the list may sign, each
/// valid signature is submitted, and the fee is fixed before the first, so
/// it pays for the whole list: one paid for fewer is refused
/// (`telINSUF_FEE_P`) once more signatures than that are gathered.
fn session_fee(
    policy: &XrpAccountPolicy,
    list: Option<&XrpSignerList>,
) -> Result<u64, SpectraBridgeError> {
    let fee_drops = policy
        .fee_drops
        .ok_or_else(|| SpectraBridgeError::failure("No fee available for this chain"))?
        .checked_mul(list.map_or(1, |list| list.entries.len() as u64 + 1))
        .ok_or_else(|| SpectraBridgeError::invalid("Fee overflow"))?;
    require_fee(fee_drops)?;
    Ok(fee_drops)
}

/// Refuse a payment of `amount_drops` XRP with `fee_drops` to
/// `destination` that rippled would fail while charging the fee, from one
/// read of the validated ledger: one that cannot create its destination
/// (`tecNO_DST_INSUF_XRP`), and one the account's balance above its reserve
/// does not cover with the fee (`tecUNFUNDED_PAYMENT`).
fn require_funds(
    chain: Chain,
    state: &XrpPaymentState,
    destination: &str,
    amount_drops: u64,
    fee_drops: u64,
) -> Result<(), SpectraBridgeError> {
    crate::service::send_stage::xrp::require_creatable(chain, state, destination, amount_drops)?;
    if u128::from(amount_drops) + u128::from(fee_drops) > state.sender.spendable() {
        return Err(crate::send::error::SendError::insufficient_funds().into());
    }
    Ok(())
}

/// A session of `action` from the account as `policy` holds it, unsigned,
/// and its transaction.
fn new_session(
    address: &str,
    policy: &XrpAccountPolicy,
    list: Option<XrpSignerList>,
    action: XrpAction,
    fee_drops: u64,
    expires_in_secs: Option<u64>,
) -> Result<(XrpSession, XrpSessionTransaction), SpectraBridgeError> {
    let ledger = ledger(policy)?;
    let transaction = XrpSessionTransaction {
        account: crate::send::xrp::account_id(address)?,
        action,
        fee_drops,
        sequence: sequence(policy)?,
        last_ledger_sequence: last_ledger(ledger, expires_in_secs)?,
    };
    let session = XrpSession {
        list,
        keys: XrpOwnKeys::of(policy),
        ledger,
        blob: hex::encode_upper(transaction.blob(&XrpSignatures::List(Vec::new()))?),
    };
    Ok((session, transaction))
}

/// A signer list as `SignerListSet` names it, `None` where it removes it.
fn set_after(
    quorum: u32,
    entries: &[([u8; 20], u16)],
) -> Result<Option<SignerSet>, SpectraBridgeError> {
    if quorum == 0 {
        return Ok(None);
    }
    Ok(Some(SignerSet {
        signers: entries
            .iter()
            .map(|(account, weight)| {
                Ok((
                    crate::derivation::xrp::address_of_account_id(account)?,
                    u64::from(*weight),
                ))
            })
            .collect::<Result<_, SpectraBridgeError>>()?,
        threshold: u64::from(quorum),
    }))
}

/// Refuse a change that makes `after` the list of the account the session
/// was built for, where nothing changes, where the account would sign for
/// itself through its list, and where no key would sign for it afterwards
/// (rippled's `tecNO_ALTERNATIVE_KEY`).
fn require_change(
    address: &str,
    session: &XrpSession,
    after: Option<&SignerSet>,
) -> Result<(), SpectraBridgeError> {
    let Some(after) = after else {
        if session.list.is_none() {
            return Err(SpectraBridgeError::invalid(
                "The account has no signer list to remove.",
            ));
        }
        if session.keys.master_disabled && session.keys.regular_key.is_none() {
            return Err(SpectraBridgeError::invalid(
                "The account's master key is disabled and it has no regular key: without its signer list no one could sign for it.",
            ));
        }
        return Ok(());
    };
    if after.signers.iter().any(|(signer, _)| signer == address) {
        return Err(SpectraBridgeError::invalid(
            "An account cannot be a signer on its own signer list.",
        ));
    }
    let held = |list: &XrpSignerList| {
        list.quorum == after.threshold
            && list.entries.len() == after.signers.len()
            && after
                .signers
                .iter()
                .all(|(signer, weight)| list.weight_of(signer) == *weight)
    };
    if session.list.as_ref().is_some_and(held) {
        return Err(SpectraBridgeError::invalid(
            "The account already has these signers and this threshold.",
        ));
    }
    Ok(())
}

/// Refuse a `SignerListSet` with `fee_drops` the account's balance does not
/// cover, from one read of the validated ledger: the fee, and for one that
/// leaves the account a list also the reserve it is to hold, an owner
/// reserve more where it `adds` its first list (`tecINSUFFICIENT_RESERVE`,
/// which charges the fee). Removing a list only frees a reserve.
fn require_list_reserve(
    chain: Chain,
    state: &XrpReserveState,
    fee_drops: u64,
    after: Option<&SignerSet>,
    adds: bool,
) -> Result<(), SpectraBridgeError> {
    let (balance, fee) = (u128::from(state.balance_drops), u128::from(fee_drops));
    if after.is_none() {
        return if balance < fee {
            Err(SpectraBridgeError::invalid(
                "Insufficient XRP for the network fee",
            ))
        } else {
            Ok(())
        };
    }
    let added = if adds { state.reserve_increment } else { 0 };
    let needed = state.reserve() + u128::from(added) + fee;
    if balance < needed {
        return Err(SpectraBridgeError::refused(
            "The account needs %@ %@ to keep a signer list: its reserve with the list, and the network fee.",
            [
                crate::amount::decimal::from_units(needed, u32::from(chain.native_decimals())),
                chain.coin_symbol().to_string(),
            ],
        ));
    }
    Ok(())
}

/// What a session's transaction makes of the account's signers, beside the
/// list and the keys the session was built under.
fn policy_change(session: &XrpSession, after: Option<&SignerSet>) -> MultisigPolicyChange {
    let before = session.list.as_ref().map(|list| SignerSet {
        signers: list.entries.clone(),
        threshold: list.quorum,
    });
    let mut warnings = Vec::new();
    if after.is_none() {
        warnings.push(LocalizableMessage::sentence(
            "With its signer list removed, only the account's own keys sign for it.",
        ));
    }
    if !session.keys.master_disabled {
        warnings.push(LocalizableMessage::sentence(
            "The account's master key still signs for it alone.",
        ));
    }
    if let Some(regular) = &session.keys.regular_key {
        warnings.push(LocalizableMessage::new(
            "The account's regular key, %@, still signs for it alone.",
            [regular],
        ));
    }
    MultisigPolicyChange {
        permissions: vec![MultisigPermissionChange::between(
            SIGNER_LIST.into(),
            before.as_ref(),
            after,
        )],
        warnings,
    }
}

/// An issued currency's payment as an output: its value in the places
/// Spectra keeps of one, refused where the ledger's own amount has more, and
/// what the issuer's transfer fee takes with it.
fn issued_output(
    amount: &IssuedAmount,
    send_max: Option<&IssuedAmount>,
) -> Result<MultisigOutput, SpectraBridgeError> {
    let places = crate::registry::TokenStandard::TrustLineToken
        .fixed_decimals()
        .ok_or_else(|| SpectraBridgeError::failure("no places for an issued currency"))?;
    let units = amount
        .value
        .to_units(places)
        .filter(|units| {
            IouValue::parse(&crate::amount::decimal::from_units(*units, places))
                == Some(amount.value)
        })
        .ok_or_else(|| {
            SpectraBridgeError::refused(
                "The amount is too large, or has more than the %@ decimal places Spectra reads of an XRP Ledger token.",
                [places],
            )
        })?;
    Ok(MultisigOutput {
        value: units.to_string(),
        asset: Some(amount.issue.identifier()),
        warnings: send_max
            .map(|most| {
                LocalizableMessage::new(
                    "Up to %@ of the token leaves the account: its issuer takes a fee on each transfer.",
                    [most.value.to_decimal()],
                )
            })
            .into_iter()
            .collect(),
        ..Default::default()
    })
}

pub(super) fn review(
    wallet: &WalletState,
    session: &XrpSession,
) -> Result<SessionReview, SpectraBridgeError> {
    let address = account_address(wallet)?;
    let (transaction, read) = decoded(session)?;
    if transaction.account != crate::send::xrp::account_id(&address)? {
        return Err(SpectraBridgeError::invalid(
            "This transaction spends another account.",
        ));
    }
    let list = session.list.as_ref();
    let (signed, weight) = xrp::signed_weight(&transaction, list, &read)?;
    let (threshold, signers) = match list {
        Some(list) => (list.quorum, signers(&list.entries, &signed)),
        None => (1, signers(&[(address, 1)], &signed)),
    };
    let (outputs, change) = match &transaction.action {
        XrpAction::Payment {
            destination,
            destination_tag,
            amount,
            send_max,
        } => {
            if list.is_none() {
                return Err(no_list());
            }
            let paid = match amount {
                PaymentAmount::Drops(drops) => MultisigOutput {
                    value: drops.to_string(),
                    ..Default::default()
                },
                PaymentAmount::Issued(amount) => issued_output(amount, send_max.as_ref())?,
            };
            let output = MultisigOutput {
                address: crate::derivation::xrp::address_of_account_id(destination)?,
                memo: destination_tag.map(|tag| tag.to_string()),
                ..paid
            };
            (vec![output], None)
        }
        XrpAction::SignerList { quorum, entries } => {
            let after = set_after(*quorum, entries)?;
            (Vec::new(), Some(policy_change(session, after.as_ref())))
        }
    };
    let blob = transaction.blob(&read)?;
    Ok(SessionReview {
        change,
        transaction_id: hex::encode_upper(crate::send::xrp::transaction_hash(&blob)),
        digest: hex::encode(transaction.digest()?),
        threshold,
        signers,
        inputs: Vec::new(),
        outputs,
        fee: transaction.fee_drops.to_string(),
        sequence: Some(transaction.sequence.to_string()),
        expires_at: None,
        expires_at_height: Some(u64::from(transaction.last_ledger_sequence)),
        complete: weight >= threshold,
        data: hex::encode_upper(blob),
    })
}

/// The signatures of both copies of one transaction, each signer once.
fn joined(held: XrpSignatures, read: &XrpSignatures) -> XrpSignatures {
    match (held, read) {
        (XrpSignatures::List(signers), XrpSignatures::Master(_)) if signers.is_empty() => {
            read.clone()
        }
        (XrpSignatures::List(mut signers), XrpSignatures::List(more)) => {
            for signer in more {
                if signers.iter().all(|known| known.account != signer.account) {
                    signers.push(signer.clone());
                }
            }
            XrpSignatures::List(signers)
        }
        (held, _) => held,
    }
}

impl WalletService {
    async fn xrp_policy(
        &self,
        chain: Chain,
        address: &str,
    ) -> Result<XrpAccountPolicy, SpectraBridgeError> {
        let endpoints = self
            .endpoints_for(chain, &[EndpointCapability::Verification])
            .await?;
        Ok(XrplClient::new(endpoints)
            .fetch_account_policy(address, false)
            .await?)
    }

    /// The account's policy with the open ledger's fee, which a session is
    /// built from.
    async fn xrp_policy_and_fee(
        &self,
        chain: Chain,
        address: &str,
    ) -> Result<XrpAccountPolicy, SpectraBridgeError> {
        let endpoints = self
            .endpoints_for(chain, &[EndpointCapability::Verification])
            .await?;
        Ok(XrplClient::new(endpoints)
            .fetch_account_policy(address, true)
            .await?)
    }

    /// A payment of `amount` of `asset`, planned as an ordinary send of it
    /// is: refused for a missing, frozen, unauthorized or full trust line on
    /// either side, and for a balance short of the amount and the issuer's
    /// transfer fee.
    async fn plan_xrp_token(
        &self,
        wallet: &WalletState,
        to: &str,
        asset: &str,
        amount: &str,
        fee_drops: u64,
    ) -> Result<PreparedXrpIssuedPayment, SpectraBridgeError> {
        let endpoints = self
            .endpoints_for(
                wallet.chain_id,
                &[
                    EndpointCapability::Verification,
                    EndpointCapability::TokenBalance,
                ],
            )
            .await?;
        Ok(PreparedXrpIssuedPayment::plan(
            &XrplClient::new(endpoints),
            &account_address(wallet)?,
            to,
            asset,
            amount,
            fee_drops,
        )
        .await?)
    }

    /// Refuse a session's transaction the ledger, as it holds the account
    /// now, would not take or would fail while charging its fee: a fee above
    /// the ceiling; a payment whose destination asks for a tag it lacks, that
    /// [`require_funds`] refuses, or, of an issued currency, that the wallet
    /// does not track or whose plan ([`Self::plan_xrp_token`]) is another
    /// now; a change [`require_change`] or [`require_list_reserve`] refuses.
    /// A session built under one balance can be signed and submitted under
    /// another, and a blob another signer wrote was checked by nobody here.
    async fn xrp_takes(
        &self,
        wallet: &WalletState,
        session: &XrpSession,
        transaction: &XrpSessionTransaction,
    ) -> Result<(), SpectraBridgeError> {
        let fee_drops = transaction.fee_drops;
        require_fee(fee_drops)?;
        let chain = wallet.chain_id;
        let address = account_address(wallet)?;
        let client = XrplClient::new(
            self.endpoints_for(chain, &[EndpointCapability::Verification])
                .await?,
        );
        let (destination, amount, send_max) = match &transaction.action {
            XrpAction::SignerList { quorum, entries } => {
                let after = set_after(*quorum, entries)?;
                require_change(&address, session, after.as_ref())?;
                return require_list_reserve(
                    chain,
                    &client.fetch_reserve_state(&address).await?,
                    fee_drops,
                    after.as_ref(),
                    session.list.is_none(),
                );
            }
            XrpAction::Payment {
                destination,
                destination_tag,
                amount,
                send_max,
            } => {
                let to = crate::derivation::xrp::address_of_account_id(destination)?;
                if destination_tag.is_none() {
                    self.require_payment_memo(chain, &to, None).await?;
                }
                (to, amount, send_max)
            }
        };
        let amount = match amount {
            PaymentAmount::Drops(drops) => {
                let state = client.fetch_payment_state(&address, &destination).await?;
                return require_funds(chain, &state, &destination, *drops, fee_drops);
            }
            PaymentAmount::Issued(amount) => amount,
        };
        let asset = amount.issue.identifier();
        let tracked = crate::store::token_preferences::tracked_token(
            &*self.wallet_state.read().await,
            chain,
            &asset,
        )
        .is_some();
        if !tracked {
            return Err(SpectraBridgeError::refused(
                "%@ on %@ is not a token this wallet tracks",
                [asset.as_str(), chain.chain_display_name()],
            ));
        }
        let paid = amount.value.to_decimal();
        let (planned, most) = self
            .plan_xrp_token(wallet, &destination, &asset, &paid, fee_drops)
            .await?
            .amounts()?;
        if planned != *amount || most != *send_max {
            return Err(SpectraBridgeError::invalid(
                "The token's issuer fee changed; build and review again",
            ));
        }
        Ok(())
    }

    /// Before an ordinary send builds or signs: the account's master key,
    /// which the wallet holds, still signs for it.
    pub(in crate::service) async fn validate_xrp_master_key(
        &self,
        chain: Chain,
        sender: &str,
    ) -> Result<(), SpectraBridgeError> {
        if self.xrp_policy(chain, sender).await?.master_disabled {
            return Err(SpectraBridgeError::invalid(
                "This account's master key is disabled, so this wallet's key no longer signs for it. Spend from it through its signers' Multisig page.",
            ));
        }
        Ok(())
    }

    pub(super) async fn xrp_account(
        &self,
        wallet: &WalletState,
    ) -> Result<MultisigAccount, SpectraBridgeError> {
        let address = account_address(wallet)?;
        let policy = self.xrp_policy(wallet.chain_id, &address).await?;
        let alone = |name: &str, signer: &str| MultisigPermission {
            name: name.to_string(),
            threshold: 1,
            signers: vec![MultisigSigner {
                signer: signer.to_string(),
                weight: 1,
                signed: false,
                wallet_id: None,
            }],
            covers: Vec::new(),
        };
        let mut permissions = Vec::new();
        if !policy.master_disabled {
            permissions.push(alone("master key", &address));
        }
        if let Some(regular) = &policy.regular_key {
            permissions.push(alone("regular key", regular));
        }
        if let Some(list) = &policy.signer_list {
            permissions.push(MultisigPermission {
                name: SIGNER_LIST.into(),
                threshold: list.quorum,
                signers: signers(&list.entries, &[]),
                covers: Vec::new(),
            });
        }
        let mut warnings = Vec::new();
        if policy.master_disabled && !wallet.is_watch_only() {
            warnings.push(
                "The account's master key is disabled: this wallet's key no longer signs for it."
                    .into(),
            );
        }
        Ok(MultisigAccount {
            wallet_id: wallet.id.clone(),
            chain: wallet.chain_id,
            scheme: MultisigScheme::XrplSignerList,
            address,
            permissions,
            warnings,
            submission: MultisigScheme::XrplSignerList.submission(),
            pays_tokens: MultisigScheme::XrplSignerList.pays_tokens(wallet.chain_id),
            signer_rules: MultisigScheme::XrplSignerList.signer_rules(),
            signer_sets: Vec::new(),
            signer_wallet_ids: Vec::new(),
        })
    }

    /// A payment of XRP, or of the issued currency `spend` names, the
    /// account's signer list authorizes, gathering signatures until about
    /// `spend.expires_in_secs` from now.
    pub(super) async fn create_xrp(
        &self,
        wallet: &WalletState,
        spend: &MultisigSpend,
    ) -> Result<SessionBody, SpectraBridgeError> {
        let chain = wallet.chain_id;
        let address = account_address(wallet)?;
        let to = spend.to_address.trim();
        if !crate::send::flow::is_valid_send_address(chain, to.to_string()) {
            return Err(SpectraBridgeError::refused(
                "Not an address on %@: %@",
                [chain.chain_display_name(), to],
            ));
        }
        self.require_payment_memo(chain, to, spend.memo.as_ref())
            .await?;
        let token = self.spend_token(wallet, spend).await?;
        let policy = self.xrp_policy_and_fee(chain, &address).await?;
        let list = policy.signer_list.clone().ok_or_else(no_list)?;
        let fee_drops = session_fee(&policy, Some(&list))?;
        let (amount, send_max) = match token {
            Some(token) => {
                let (amount, most) = self
                    .plan_xrp_token(wallet, to, &token.contract, spend.amount.trim(), fee_drops)
                    .await?
                    .amounts()?;
                (PaymentAmount::Issued(amount), most)
            }
            None => {
                let amount_drops = crate::amount::decimal::to_units(
                    spend.amount.trim(),
                    u32::from(chain.native_decimals()),
                )
                .and_then(|units| u64::try_from(units).ok())
                .filter(|units| *units > 0)
                .ok_or_else(|| SpectraBridgeError::invalid("Invalid amount"))?;
                crate::send::xrp::validate_drops(u128::from(amount_drops))?;
                let state = XrplClient::new(
                    self.endpoints_for(chain, &[EndpointCapability::Verification])
                        .await?,
                )
                .fetch_payment_state(&address, to)
                .await?;
                require_funds(chain, &state, to, amount_drops, fee_drops)?;
                (PaymentAmount::Drops(amount_drops), None)
            }
        };
        let action = XrpAction::Payment {
            destination: crate::send::xrp::account_id(to)?,
            destination_tag: crate::send::payment_memo::PaymentMemo::destination_tag(
                spend.memo.as_ref(),
            )?,
            amount,
            send_max,
        };
        let (session, _) = new_session(
            &address,
            &policy,
            Some(list),
            action,
            fee_drops,
            spend.expires_in_secs,
        )?;
        Ok(SessionBody::Xrp(session))
    }

    /// A session making `set` the account's signer list, or removing it:
    /// signed by the list the account has, or by its master key where it has
    /// none.
    pub(super) async fn create_xrp_change(
        &self,
        wallet: &WalletState,
        change: &MultisigSignerChange,
        set: Option<SignerSet>,
    ) -> Result<SessionBody, SpectraBridgeError> {
        if let Some(name) = &change.permission
            && name != SIGNER_LIST
        {
            return Err(SpectraBridgeError::refused(
                "The account has no permission named %@ to change.",
                [name],
            ));
        }
        let address = account_address(wallet)?;
        let policy = self.xrp_policy_and_fee(wallet.chain_id, &address).await?;
        if !policy.exists {
            return Err(SpectraBridgeError::invalid(
                "This wallet's account does not exist on the network yet",
            ));
        }
        let list = policy.signer_list.clone();
        if list.is_none() && policy.master_disabled {
            return Err(no_signature_here());
        }
        let fee_drops = session_fee(&policy, list.as_ref())?;
        let set = set.unwrap_or_default();
        let entries = set
            .signers
            .iter()
            .map(|(signer, weight)| {
                Ok((
                    crate::send::xrp::account_id(signer)?,
                    u16::try_from(*weight).map_err(SpectraBridgeError::invalid)?,
                ))
            })
            .collect::<Result<Vec<_>, SpectraBridgeError>>()?;
        let action = XrpAction::SignerList {
            quorum: u32::try_from(set.threshold).map_err(SpectraBridgeError::invalid)?,
            entries,
        };
        let (session, transaction) = new_session(
            &address,
            &policy,
            list,
            action,
            fee_drops,
            change.expires_in_secs,
        )?;
        self.xrp_takes(wallet, &session, &transaction).await?;
        Ok(SessionBody::Xrp(session))
    }

    /// A blob another signer wrote: refused unless it is this account's,
    /// each signature its list's as the list is now, or its master key's
    /// where it has none, and the ledger now would take it
    /// ([`Self::xrp_takes`]). A copy of a transaction an open session holds
    /// joins it.
    pub(super) async fn import_xrp(
        &self,
        wallet: &WalletState,
        open: Vec<StoredSession>,
        data: &str,
    ) -> Result<StoredSession, SpectraBridgeError> {
        let blob = hex::decode(data.trim())
            .map_err(|_| SpectraBridgeError::invalid("Not an XRP transaction blob."))?;
        let (transaction, read) = xrp::decode(&blob)?;
        let policy = self
            .xrp_policy(wallet.chain_id, &account_address(wallet)?)
            .await?;
        let incoming = XrpSession {
            keys: XrpOwnKeys::of(&policy),
            ledger: ledger(&policy)?,
            list: policy.signer_list,
            blob: hex::encode_upper(&blob),
        };
        review(wallet, &incoming)?;
        if incoming.list.is_none() && incoming.keys.master_disabled {
            return Err(no_signature_here());
        }
        self.xrp_takes(wallet, &incoming, &transaction).await?;
        for mut stored in open {
            let SessionBody::Xrp(held) = &stored.body else {
                continue;
            };
            let (held_transaction, signatures) = decoded(held)?;
            if held_transaction != transaction {
                continue;
            }
            let merged = XrpSession {
                blob: hex::encode_upper(transaction.blob(&joined(signatures, &read))?),
                ..held.clone()
            };
            review(wallet, &merged)?;
            stored.body = SessionBody::Xrp(merged);
            return Ok(stored);
        }
        Ok(StoredSession::new(wallet, SessionBody::Xrp(incoming)))
    }

    /// The account's policy now, refused unless the session's list is still
    /// the account's, its sequence not yet used and its ledger not passed;
    /// for a change of the list, also unless the keys reviewed beside it are
    /// still the account's.
    async fn xrp_unchanged(
        &self,
        wallet: &WalletState,
        session: &XrpSession,
    ) -> Result<XrpAccountPolicy, SpectraBridgeError> {
        let (transaction, _) = decoded(session)?;
        let policy = self
            .xrp_policy(wallet.chain_id, &account_address(wallet)?)
            .await?;
        if policy.signer_list != session.list {
            return Err(SpectraBridgeError::invalid(
                "The account's signer list changed since this session was built; build it again.",
            ));
        }
        if matches!(transaction.action, XrpAction::SignerList { .. })
            && XrpOwnKeys::of(&policy) != session.keys
        {
            return Err(SpectraBridgeError::invalid(
                "The account's master or regular key changed since this session was built; build it again.",
            ));
        }
        if sequence(&policy)? != transaction.sequence {
            return Err(SpectraBridgeError::invalid(
                "The account's sequence moved on: another transaction used this one's. Build it again.",
            ));
        }
        if ledger(&policy)? > transaction.last_ledger_sequence {
            return Err(SpectraBridgeError::invalid(
                "The transaction's last ledger has passed; build it again.",
            ));
        }
        Ok(policy)
    }

    /// Sign the session as `signer_wallet_id`, an account on the list, or
    /// the account itself where it has none, with its master key, once the
    /// ledger now would take its transaction.
    pub(super) async fn sign_xrp(
        &self,
        wallet: &WalletState,
        stored: &mut StoredSession,
        signer_wallet_id: Option<String>,
        password: Option<zeroize::Zeroizing<String>>,
    ) -> Result<(), SpectraBridgeError> {
        let SessionBody::Xrp(session) = &stored.body else {
            return Err(SpectraBridgeError::failure("not an XRP session"));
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
        self.xrp_unchanged(wallet, session).await?;
        let (transaction, signatures) = decoded(session)?;
        self.xrp_takes(wallet, session, &transaction).await?;
        let identity = self
            .resolve_send_identity(
                wallet.chain_id,
                &signer_wallet_id,
                password.as_deref().map(String::as_str),
            )
            .await?;
        let own = crate::send::xrp::account_id(&identity.from_address)?;
        match &session.list {
            Some(list) if list.weight_of(&identity.from_address) == 0 => {
                return Err(SpectraBridgeError::refused(
                    "%@ is not on the account's signer list.",
                    [signer.name.as_str()],
                ));
            }
            None if own != transaction.account => {
                return Err(SpectraBridgeError::refused(
                    "%@ cannot sign this: the account has no signer list yet, so only its own key does.",
                    [signer.name.as_str()],
                ));
            }
            _ => {}
        }
        if self
            .xrp_policy(wallet.chain_id, &identity.from_address)
            .await?
            .master_disabled
        {
            return Err(SpectraBridgeError::refused(
                "%@'s master key is disabled, so it cannot sign as a signer.",
                [signer.name.as_str()],
            ));
        }
        let mut signers = match signatures {
            XrpSignatures::List(signers) => signers,
            XrpSignatures::Master(signer) => vec![signer],
        };
        if signers.iter().any(|known| known.account == own) {
            return Err(SpectraBridgeError::invalid(
                "This signer already signed the session.",
            ));
        }
        let key = identity.private_key()?;
        let (signed, valid) = if session.list.is_some() {
            let signed = xrp::sign(&transaction, &key)?;
            let valid = xrp::verify(&transaction, &signed);
            (signed, valid)
        } else {
            let signed = xrp::sign_as_master(&transaction, &key)?;
            let valid = xrp::verify_as_master(&transaction, &signed);
            (signed, valid)
        };
        if signed.account != own || !valid {
            return Err(SpectraBridgeError::failure("signature does not verify"));
        }
        let signatures = if session.list.is_some() {
            signers.push(signed);
            XrpSignatures::List(signers)
        } else {
            XrpSignatures::Master(signed)
        };
        let signed = XrpSession {
            blob: hex::encode_upper(transaction.blob(&signatures)?),
            ..session.clone()
        };
        stored.body = SessionBody::Xrp(signed);
        Ok(())
    }

    /// The session's transaction and its id, once its signers' weights meet
    /// the quorum, or the account's own key signed where it has no list, its
    /// list unchanged, its sequence unused, its ledger not passed, the ledger
    /// now taking its transaction, and no signer's master key disabled since
    /// it signed.
    pub(super) async fn finished_xrp(
        &self,
        wallet: &WalletState,
        session: &XrpSession,
    ) -> Result<(SignedPayload, String), SpectraBridgeError> {
        self.xrp_unchanged(wallet, session).await?;
        self.xrp_takes(wallet, session, &decoded(session)?.0)
            .await?;
        let reviewed = review(wallet, session)?;
        if !reviewed.complete {
            return Err(SpectraBridgeError::invalid(if session.list.is_some() {
                "The signers' weights do not yet meet the list's quorum."
            } else {
                "The account's own key has not signed the session yet."
            }));
        }
        for signer in reviewed.signers.iter().filter(|signer| signer.signed) {
            if self
                .xrp_policy(wallet.chain_id, &signer.signer)
                .await?
                .master_disabled
            {
                return Err(SpectraBridgeError::refused(
                    "%@'s master key is disabled since it signed; its signature no longer counts.",
                    [signer.signer.as_str()],
                ));
            }
        }
        Ok((SignedPayload::Hex(reviewed.data), reviewed.transaction_id))
    }

    /// Whether the session's transaction, submitted as `id`, can no longer
    /// land ([`Self::xrp_expired`]).
    pub(super) async fn xrp_session_unlanded(
        &self,
        wallet: &WalletState,
        created_at: f64,
        session: &XrpSession,
        id: &str,
    ) -> Result<UnlandedSend, SpectraBridgeError> {
        if review(wallet, session)?.transaction_id != id {
            return Ok(UnlandedSend::Open);
        }
        let (transaction, _) = decoded(session)?;
        self.xrp_expired(
            wallet.chain_id,
            SubmittedXrp {
                account: &account_address(wallet)?,
                id,
                sequence: transaction.sequence,
                created_at,
                first: session.ledger,
                last: transaction.last_ledger_sequence,
            },
        )
        .await
    }
}

#[cfg(test)]
#[path = "../tests/multisig_xrp.rs"]
mod tests;
