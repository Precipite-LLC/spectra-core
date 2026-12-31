//! A multisig account's sessions: a spend its signers sign, built here or
//! read from another signer or coordinator, kept until it is submitted or
//! discarded. Every scheme keeps what Bitcoin's PSBTs keep: a policy core
//! reads or derives itself, a review digest each signature is given for,
//! signatures verified before they count, and the session itself in
//! `multisig_sessions`, so a restart loses nothing. No scheme needs a
//! coordination service: what one signer hands the next is the session's
//! data, as a PSBT is.
//!
//! What a session shows is reviewed again from its stored transaction and
//! signatures each time, against the policy it was built under; where that
//! policy lives on the network, it is read again before a signature or a
//! submission, and a session built under another one is refused. Where
//! approvals are transactions, what came of those in flight is read from
//! the network when a session is listed, read or signed. A session that
//! cannot be read or reviewed is listed with why (`problem`) and nothing
//! else of its content, and is only discarded: every other action on it is
//! refused.
//!
//! Each scheme's own rules sit in its child module; this module owns the
//! records, the storage and the dispatch.
use super::pending_status::UnlandedSend;
use super::*;
use crate::send::stages::ReviewWarning;
use crate::store::state::WalletState;
use crate::wallet_db::MultisigSessionRow;

mod aptos;
mod cardano;
mod control;
mod psbt;
mod safe;
mod signer_change;
pub(super) mod stellar;
mod substrate;
mod sui;
mod ton;
mod tron;
mod xrp;

pub use self::signer_change::{
    MultisigPermissionChange, MultisigPolicyChange, MultisigSignerChange, MultisigSignerRules,
    MultisigSignerWeight, MultisigSignerWeightChange,
};

/// The wallet's address on its network.
fn account_address(wallet: &WalletState) -> Result<String, SpectraBridgeError> {
    Ok(wallet
        .address_on(wallet.chain_id)
        .ok_or_else(|| SpectraBridgeError::failure("Wallet has no address on this network"))?
        .to_string())
}

/// How an account's signatures combine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, uniffi::Enum)]
#[serde(rename_all = "camelCase")]
pub enum MultisigScheme {
    /// A `sortedmulti` account on a UTXO network: P2WSH on Bitcoin and
    /// Litecoin, spent through PSBTs (BIP-174); P2SH on Bitcoin Cash,
    /// through BCHN's PSBTs, and on Dogecoin, through partially signed
    /// transactions as Dogecoin Core passes them.
    SortedMulti,
    /// A Safe contract on an EVM network: its owners sign a `SafeTx`, and
    /// one of them executes it.
    Safe,
    /// A Tron account's owner and active permissions: weighted keys sign a
    /// transaction naming the permission that covers it.
    TronPermissions,
    /// An XRP Ledger account's signer list: weighted accounts sign a
    /// transaction whose every field was fixed first.
    XrplSignerList,
    /// A Stellar account's weighted signers and its low, medium and high
    /// thresholds: every signature travels in the envelope.
    StellarSigners,
    /// A Sui multisig address: weighted keys whose signatures combine into
    /// one `MultiSig` signature.
    SuiMultisig,
    /// An Aptos MultiKey account: a number of its keys sign, under one
    /// authenticator.
    AptosMultiKey,
    /// A Cardano native script: its cosigners' keys witness a spend that
    /// carries the script.
    CardanoNativeScript,
    /// A Substrate multisig (`pallet-multisig`): its signatories approve a
    /// call on chain, each from its own account, and the approval that meets
    /// the threshold executes it.
    SubstrateMultisig,
    /// TON's multisig v2 contract: its signers propose and approve an order
    /// on chain, each from its own wallet, and the approval that meets the
    /// threshold executes it.
    TonMultisig,
}

impl MultisigScheme {
    /// The scheme a wallet spends through, or `None` for a wallet that is
    /// one key's alone.
    pub(crate) fn of(wallet: &WalletState) -> Option<Self> {
        let chain = wallet.chain_id;
        // An account whose address derives from a policy spends through the
        // scheme of the policy's form, which the registry names per chain.
        if wallet.multisig_policy.is_some() {
            use crate::derivation::setup::WalletSecretFormat as Format;
            return match chain.multisig_policy_format()? {
                Format::MultisigDescriptor => Some(Self::SortedMulti),
                Format::SuiMultisigPublicKey => Some(Self::SuiMultisig),
                Format::AptosMultiKey => Some(Self::AptosMultiKey),
                Format::CardanoNativeScript => Some(Self::CardanoNativeScript),
                Format::SubstrateMultisig => Some(Self::SubstrateMultisig),
                _ => None,
            };
        }
        // A key's own address is never a contract: a Safe is watched.
        if chain.is_evm() && wallet.is_watch_only() {
            return Some(Self::Safe);
        }
        // Nor is a key's TON wallet a multisig: a multisig is watched.
        if chain.mainnet_counterpart() == Chain::Ton && wallet.is_watch_only() {
            return Some(Self::TonMultisig);
        }
        // Any Tron account has permissions, its own key's or several.
        if chain.mainnet_counterpart() == Chain::Tron {
            return Some(Self::TronPermissions);
        }
        // So has any XRP account, a signer list or its own key.
        if chain.mainnet_counterpart() == Chain::Xrp {
            return Some(Self::XrplSignerList);
        }
        // And any Stellar account, signers or its master key.
        if chain.mainnet_counterpart() == Chain::Stellar {
            return Some(Self::StellarSigners);
        }
        None
    }
}

/// One of the keys or accounts an account's policy names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct MultisigSigner {
    /// How the network names it: an address, a public key, or a cosigner's
    /// key fingerprint.
    pub signer: String,
    /// What its signature counts toward the threshold.
    pub weight: u64,
    /// The session carries its valid signature (or, where approvals are
    /// transactions, its approval is on the network). Always `false` in a
    /// policy.
    pub signed: bool,
    /// The wallet on this device that holds it and can sign as it, if any.
    pub wallet_id: Option<String>,
}

/// One coin a UTXO session spends, or one native asset held with it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct MultisigInput {
    /// `txid:vout`.
    pub outpoint: String,
    pub address: String,
    /// In the smallest unit of `asset`, or of the network's coin.
    pub value: String,
    /// How many signers' valid signatures it carries.
    pub signatures: u32,
    /// The native asset this row counts, by its id; `None` for the coin's
    /// own value. A coin holding assets has a row for each.
    pub asset: Option<String>,
    /// As in [`MultisigOutput`].
    pub symbol: Option<String>,
    /// As in [`MultisigOutput`].
    pub decimals: Option<u32>,
    /// As in [`MultisigOutput`].
    pub amount: Option<String>,
}

/// What a session pays: a payment, change back to the account, an allowance,
/// or a call.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct MultisigOutput {
    /// Who is paid; an allowance's spender; the contract of a call core does
    /// not decode.
    pub address: String,
    /// In the smallest unit of `asset`, or of the network's coin.
    pub value: String,
    /// Change back to the account.
    pub is_change: bool,
    /// Call data the transaction carries, hex: to the token `asset` where
    /// core decoded a token call, else to `address`. `None` for a plain
    /// payment.
    pub data: Option<String>,
    /// The token paid, by its contract or id; `None` for the network's own
    /// coin.
    pub asset: Option<String>,
    /// The destination tag or memo the payment carries.
    pub memo: Option<String>,
    /// The symbol of the network's coin, or of `asset` as the wallet's token
    /// list gives it; `None` for one the list lacks, whose own word for its
    /// symbol is never taken.
    pub symbol: Option<String>,
    /// The decimals `amount` is read with; `None` with `symbol`.
    pub decimals: Option<u32>,
    /// `value` as an exact decimal of the coin or token; `None` where its
    /// decimals are not known, and `value` is all there is to show.
    pub amount: Option<String>,
    /// Nothing is paid: `address` may take up to `value` of `asset` from the
    /// account later.
    pub is_allowance: bool,
    /// The allowance is effectively without limit, as in
    /// [`TokenApproval::unlimited`].
    pub unlimited: bool,
    /// When the allowance ends, in unix seconds. `None` where it has no end
    /// of its own, or ends at once, which a warning says.
    pub expires_at: Option<u64>,
    /// What a signer should know of this before signing.
    pub warnings: Vec<crate::error::LocalizableMessage>,
}

/// A session as a signer reviews it; or, with a `problem`, one that cannot
/// be reviewed, whose every reviewed field is empty.
#[derive(Debug, Clone, PartialEq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct MultisigSession {
    pub id: String,
    pub wallet_id: String,
    pub chain: Chain,
    pub scheme: MultisigScheme,
    /// When it was built or read here, in unix seconds; `None` only where
    /// its stored form no longer says.
    pub created_at: Option<u64>,
    /// Why the session cannot be reviewed. It then says nothing of what it
    /// spends, takes no signature, and can only be discarded. `None` for
    /// every session that can be reviewed.
    pub problem: Option<crate::error::LocalizableMessage>,
    /// What came of an approval sent from this device, or what the session
    /// waits for, where approvals are transactions: kept until the next
    /// approval goes out. That the session was submitted and what became of
    /// it is not known, or that its transaction failed. That a Safe already
    /// ran another transaction at the session's nonce, or runs earlier ones
    /// first. `None` where there is nothing to say.
    pub notice: Option<crate::error::LocalizableMessage>,
    /// Whether a signer can sign it now. `false` once it is submitted, while
    /// the approval that executes it is out, once its operation ended, while
    /// what became of its submission is not known, once its Safe used its
    /// nonce, and where it has a `problem`.
    pub takes_signatures: bool,
    /// The transaction's id on its network: fixed before anyone signs,
    /// except on the XRP Ledger, where it covers the signatures gathered.
    pub transaction_id: String,
    /// What a signature is given for: the transaction, and what is shown of
    /// its inputs and outputs. Signing names it, and a session that no longer
    /// has it is refused.
    pub review_digest: String,
    pub threshold: u64,
    pub signers: Vec<MultisigSigner>,
    /// The summed weight of the signers who signed.
    pub signed_weight: u64,
    /// The coins a UTXO session spends, and the native assets in them; empty
    /// on an account network.
    pub inputs: Vec<MultisigInput>,
    pub outputs: Vec<MultisigOutput>,
    /// What the transaction makes of the account's signers, where it changes
    /// them; `None` for a payment. It is part of what `review_digest` names,
    /// but for which of the signers' wallets are on this device.
    pub change: Option<MultisigPolicyChange>,
    /// The fee the transaction pays, in the network's smallest unit; on a
    /// Substrate multisig, the next approval's, paid by its signatory; on a
    /// TON multisig, the most the multisig pays to send the order's
    /// transfer. "0" for a Safe, whose executing owner's transaction states
    /// its own.
    pub fee: String,
    /// What a signer should know of the whole before signing, by a
    /// single-key review's rules: that the transaction is valid on another
    /// network too, and that `fee` is out of proportion to what is paid. The
    /// first is by the blocks this device's indexer names, the second at
    /// today's prices, so neither is part of what `review_digest` names.
    pub warnings: Vec<ReviewWarning>,
    /// What the next signature reserves from its signer until the operation
    /// ends, in the network's smallest unit: a Substrate multisig's first
    /// approval reserves the pallet's deposit. `None` where it reserves
    /// nothing.
    pub deposit: Option<String>,
    /// What the next signature attaches from its signer's own wallet, in the
    /// network's smallest unit, that wallet's network fee coming on top: a
    /// TON multisig's proposal, what it does not spend then staying with the
    /// multisig, or an approval, whose rest comes back. `None` where a
    /// signature attaches nothing or none is taken.
    pub attached: Option<String>,
    /// The account sequence, nonce or order number the transaction takes.
    pub sequence: Option<String>,
    /// When the network stops accepting it, in unix seconds.
    pub expires_at: Option<u64>,
    /// The last ledger, slot, block or epoch that may include it, where the
    /// network bounds it so rather than by time.
    pub expires_at_height: Option<u64>,
    /// Enough signers signed for the network to accept it.
    pub complete: bool,
    /// The wallet on this device that can cancel the transfer now
    /// (`build_multisig_cancellation`): that of the signatory whose approval
    /// came first, on a Substrate multisig whose approvals are pending.
    pub canceller_wallet_id: Option<String>,
    /// What to hand the next signer.
    pub data: String,
    pub submitted_txid: Option<String>,
}

/// One set of signers and the threshold they meet together.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct MultisigPermission {
    /// What the network calls it.
    pub name: String,
    pub threshold: u64,
    pub signers: Vec<MultisigSigner>,
    /// What it authorizes, where the network limits it.
    pub covers: Vec<String>,
}

/// How a session's signatures reach the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, uniffi::Enum)]
#[serde(rename_all = "camelCase")]
pub enum MultisigSubmission {
    /// Once enough signers signed, the finished transaction is submitted as
    /// it is.
    AsIs,
    /// Once enough signers signed, one of them executes it in a transaction
    /// of its own, paying its fee (a Safe): built by
    /// `build_safe_execution`, and signed and broadcast as any send is.
    ByExecutor,
    /// Each signature is an approval its signer submits; the one that meets
    /// the threshold executes the transfer, and nothing is left to submit.
    ByApproval,
}

/// A multisig account's policy, as core read or derived it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct MultisigAccount {
    pub wallet_id: String,
    pub chain: Chain,
    pub scheme: MultisigScheme,
    pub address: String,
    pub permissions: Vec<MultisigPermission>,
    /// What can move or block the account's funds beside its signers.
    pub warnings: Vec<crate::error::LocalizableMessage>,
    pub submission: MultisigSubmission,
    /// A session can pay a token of the wallet's list, and not the network's
    /// coin alone.
    pub pays_tokens: bool,
    /// What a change of the account's signers is held to; `None` where they
    /// are not changed here: where the policy derives the account, another
    /// policy is another account.
    pub signer_rules: Option<MultisigSignerRules>,
    /// The signer sets a session can change, each as the change that leaves
    /// it as it is: what a front end lets be edited. Empty where
    /// `signer_rules` is `None`.
    pub signer_sets: Vec<MultisigSignerChange>,
    /// The wallets on this device that may sign for it: the account wallet
    /// itself where it holds a cosigner's phrase, else wallets of the
    /// signers' own.
    pub signer_wallet_ids: Vec<String>,
}

impl MultisigScheme {
    pub(crate) fn submission(self) -> MultisigSubmission {
        match self {
            Self::Safe => MultisigSubmission::ByExecutor,
            Self::SubstrateMultisig | Self::TonMultisig => MultisigSubmission::ByApproval,
            _ => MultisigSubmission::AsIs,
        }
    }

    /// Whether its sessions pay tokens on `chain`: wherever there are any,
    /// but for a UTXO account's, which pay Bitcoin Cash's CashTokens and on
    /// another network the coin alone.
    pub(crate) fn pays_tokens(self, chain: Chain) -> bool {
        chain.hosts_tokens() && (self != Self::SortedMulti || chain.carries_cash_tokens())
    }

    /// What its network holds a signer set to, where a session changes one.
    pub(crate) fn signer_rules(self) -> Option<MultisigSignerRules> {
        let rules = |max_signers, max_weight| MultisigSignerRules {
            max_signers,
            max_weight,
            has_high_threshold: false,
            removable: false,
        };
        Some(match self {
            Self::Safe => rules(self::safe::MAX_OWNERS, 1),
            Self::TronPermissions => rules(self::tron::MAX_KEYS, u64::from(u32::MAX)),
            Self::XrplSignerList => MultisigSignerRules {
                removable: true,
                ..rules(self::xrp::MAX_SIGNERS, u64::from(u16::MAX))
            },
            Self::StellarSigners => MultisigSignerRules {
                has_high_threshold: true,
                ..rules(self::stellar::MAX_SIGNERS, u64::from(u8::MAX))
            },
            Self::TonMultisig => rules(self::ton::MAX_SIGNERS, 1),
            _ => return None,
        })
    }
}

/// What a network holds a new account of `scheme` to, for a front end that
/// sets one up; `None` where core changes no signers of its accounts.
#[uniffi::export]
pub fn multisig_signer_rules(scheme: MultisigScheme) -> Option<MultisigSignerRules> {
    scheme.signer_rules()
}

/// A payment a session spends from the account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct MultisigSpend {
    pub to_address: String,
    /// In the coin or token paid, as a decimal.
    pub amount: String,
    /// The token paid, by its contract or id, one of the wallet's token list
    /// ([`MultisigAccount::pays_tokens`]); `None` for the network's coin.
    pub asset: Option<String>,
    /// A UTXO network's fee rate in its unit per virtual byte; `None` takes
    /// the network's.
    pub fee_rate: Option<String>,
    /// How long signatures may be gathered, in seconds, where the network
    /// bounds it; `None` takes the scheme's default.
    pub expires_in_secs: Option<u64>,
    /// A destination tag or memo, where the network's payments carry one.
    pub memo: Option<crate::send::payment_memo::PaymentMemo>,
}

/// A session's scheme-specific content: the transaction and the
/// signatures gathered for it, nothing derived from them.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "scheme", rename_all = "camelCase")]
pub(crate) enum SessionBody {
    Psbt { psbt: String },
    P2sh(crate::send::p2sh_multisig::P2shSpend),
    Safe(Box<self::safe::SafeSession>),
    Tron(self::tron::TronSession),
    Xrp(self::xrp::XrpSession),
    Stellar(self::stellar::StellarSession),
    Sui(self::sui::SuiSession),
    Aptos(self::aptos::AptosSession),
    Cardano(self::cardano::CardanoSession),
    Substrate(self::substrate::SubstrateSession),
    Ton(self::ton::TonSession),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StoredSession {
    pub id: String,
    pub wallet_id: String,
    pub chain: Chain,
    pub created_at: f64,
    /// What it was submitted as. A Safe's is never stored: it is read from
    /// the sends that execute it ([`WalletService::read_sessions`]).
    pub submitted_txid: Option<String>,
    /// It was submitted, no node said it took it, and its history record has
    /// not settled: read with it, never stored.
    #[serde(skip)]
    pub unresolved: bool,
    /// Its history record says the submission failed: read with it, never
    /// stored.
    #[serde(skip)]
    pub failed: bool,
    /// The timepoints of its operations this device submitted a cancellation
    /// of, which has not failed: read with it, never stored.
    #[serde(skip)]
    pub cancellations: Vec<String>,
    /// The nonce the session's Safe runs next, where it was read: never
    /// stored.
    #[serde(skip)]
    pub next_nonce: Option<u64>,
    /// The block the newest coin a UTXO session spends was confirmed in, as
    /// this device's indexer named it when the session was built or opened,
    /// never as a cosigner wrote it. `None` where the indexer does not list
    /// every one of them, where the network's servers do not agree on it
    /// ([`WalletService::agreed_newest_block`]), and for what is opened
    /// where no other network shares the account's coins.
    pub newest_input: Option<u64>,
    pub body: SessionBody,
}

impl StoredSession {
    pub(crate) fn new(wallet: &WalletState, body: SessionBody) -> Self {
        Self {
            id: crate::store::new_id(),
            wallet_id: wallet.id.clone(),
            chain: wallet.chain_id,
            created_at: crate::wallet_db::now_secs() as f64,
            submitted_txid: None,
            unresolved: false,
            failed: false,
            cancellations: Vec::new(),
            next_nonce: None,
            newest_input: None,
            body,
        }
    }

    /// Why it takes no signature while it is `unresolved`.
    fn unresolved_notice(&self) -> crate::error::LocalizableMessage {
        match self.body {
            SessionBody::Ton(_) => self::ton::unresolved(),
            _ => unresolved(),
        }
    }
}

/// A stored session no longer read: its row's id, and what its payload still
/// says.
#[derive(Debug)]
struct UnreadableSession {
    id: String,
    created_at: Option<u64>,
    submitted_txid: Option<String>,
}

/// Why a session of an unresolved submission takes no signature, its own
/// or a copy's: its transaction's id covers the signatures, so with another
/// it would be a second transaction, and the record would follow neither.
fn unresolved() -> crate::error::LocalizableMessage {
    crate::error::LocalizableMessage::sentence(
        "This session was submitted and what became of it is not known yet. It takes no more signatures; submit it again as it is.",
    )
}

/// What is said of a session whose transaction failed or expired.
fn failed() -> crate::error::LocalizableMessage {
    crate::error::LocalizableMessage::sentence(
        "This session's transaction failed, so its payment was not made. Build a new session to pay.",
    )
}

/// Why a stored session whose shape is no longer read takes no action.
fn unreadable() -> crate::error::LocalizableMessage {
    crate::error::LocalizableMessage::sentence(
        "This transaction was stored in a form this version cannot read; it can only be discarded.",
    )
}

fn read_stored(row: MultisigSessionRow) -> Result<StoredSession, UnreadableSession> {
    match serde_json::from_str::<StoredSession>(&row.payload) {
        Ok(stored) => Ok(StoredSession {
            id: row.id,
            wallet_id: row.wallet_id,
            ..stored
        }),
        Err(error) => {
            tracing::warn!(session = %row.id, %error, "multisig session unreadable");
            let stored: serde_json::Value = serde_json::from_str(&row.payload).unwrap_or_default();
            Err(UnreadableSession {
                id: row.id,
                created_at: stored["created_at"].as_f64().map(|at| at as u64),
                submitted_txid: stored["submitted_txid"].as_str().map(str::to_string),
            })
        }
    }
}

/// The symbol and decimals of `asset` on `chain`, the network's coin where
/// there is none: a token's are its row's in the wallet's token list, and
/// one the list lacks has none.
fn asset_unit(
    state: &crate::store::state::ResidentState,
    chain: Chain,
    asset: Option<&str>,
) -> Option<(String, u32)> {
    match asset {
        None => Some((
            chain.coin_symbol().to_string(),
            u32::from(chain.native_decimals()),
        )),
        Some(asset) => crate::store::token_preferences::tracked_token(state, chain, asset)
            .map(|entry| (entry.token.symbol.clone(), entry.token.decimals)),
    }
}

/// Say each amount in its coin or token, and warn of a token paid that the
/// wallet's list lacks.
fn name_amounts(
    state: &crate::store::state::ResidentState,
    chain: Chain,
    inputs: &mut [MultisigInput],
    outputs: &mut [MultisigOutput],
) {
    let amount = crate::amount::decimal::from_unit_digits;
    for input in inputs {
        if let Some((symbol, decimals)) = asset_unit(state, chain, input.asset.as_deref()) {
            input.amount = amount(&input.value, decimals);
            input.symbol = Some(symbol);
            input.decimals = Some(decimals);
        }
    }
    for output in outputs {
        match (
            asset_unit(state, chain, output.asset.as_deref()),
            &output.asset,
        ) {
            (Some((symbol, decimals)), _) => {
                output.amount = amount(&output.value, decimals);
                output.symbol = Some(symbol);
                output.decimals = Some(decimals);
            }
            (None, Some(asset)) if !output.is_change => {
                output.warnings.push(crate::error::LocalizableMessage::new(
                    "%@ is not a token this wallet tracks: its amount is in its smallest unit, and what it is or does is not known here.",
                    [asset],
                ));
            }
            _ => {}
        }
    }
}

/// What a signature is given for: the scheme's own digest of the
/// transaction, with everything shown of what it spends and pays. A token's
/// symbol and decimals come from the wallet's list, which the transaction
/// does not hold: a session whose list changed since is reviewed again. The
/// signatures on an input are no part of it.
fn shown_digest(
    digest: &str,
    inputs: &[MultisigInput],
    outputs: &[MultisigOutput],
    change: Option<&MultisigPolicyChange>,
) -> Result<String, SpectraBridgeError> {
    use sha2::Digest as _;
    let spent: Vec<MultisigInput> = inputs
        .iter()
        .map(|input| MultisigInput {
            signatures: 0,
            ..input.clone()
        })
        .collect();
    Ok(hex::encode(sha2::Sha256::digest(serde_json::to_vec(&(
        digest, spent, outputs, change,
    ))?)))
}

/// A session of `wallet` that cannot be reviewed: what is known without a
/// review, and why.
fn unreviewed(
    wallet: &WalletState,
    scheme: MultisigScheme,
    id: String,
    created_at: Option<u64>,
    submitted_txid: Option<String>,
    problem: crate::error::LocalizableMessage,
) -> MultisigSession {
    MultisigSession {
        id,
        wallet_id: wallet.id.clone(),
        chain: wallet.chain_id,
        scheme,
        created_at,
        problem: Some(problem),
        notice: None,
        takes_signatures: false,
        transaction_id: String::new(),
        review_digest: String::new(),
        threshold: 0,
        signers: Vec::new(),
        signed_weight: 0,
        inputs: Vec::new(),
        outputs: Vec::new(),
        change: None,
        fee: String::new(),
        warnings: Vec::new(),
        deposit: None,
        attached: None,
        sequence: None,
        expires_at: None,
        expires_at_height: None,
        complete: false,
        canceller_wallet_id: None,
        data: String::new(),
        submitted_txid,
    }
}

/// What a scheme's review of a session says, before the session's identity
/// is put around it.
pub(crate) struct SessionReview {
    pub transaction_id: String,
    pub digest: String,
    pub threshold: u64,
    /// Every signer of the policy, `signed` for those whose valid signature
    /// the session carries.
    pub signers: Vec<MultisigSigner>,
    pub inputs: Vec<MultisigInput>,
    pub outputs: Vec<MultisigOutput>,
    /// What it makes of the account's signers, without the wallets that hold
    /// them and without the warnings every change has
    /// ([`MultisigPolicyChange::warn_of_lockout`]).
    pub change: Option<MultisigPolicyChange>,
    pub fee: String,
    pub sequence: Option<String>,
    pub expires_at: Option<u64>,
    pub expires_at_height: Option<u64>,
    pub complete: bool,
    pub data: String,
}

/// The signer's weight summed over those who signed.
pub(crate) fn signed_weight(signers: &[MultisigSigner]) -> u64 {
    signers
        .iter()
        .filter(|signer| signer.signed)
        .map(|signer| signer.weight)
        .sum()
}

/// A send of `chain`'s coin from `wallet_id` to `to`, its amount to be set.
pub(super) fn coin_request(
    wallet_id: &str,
    chain: Chain,
    to: String,
) -> crate::send::SendExecutionRequest {
    crate::send::SendExecutionRequest {
        chain_id: chain,
        wallet_id: wallet_id.into(),
        to_address: to,
        amount_str: String::new(),
        contract_address: None,
        token_standard: None,
        token_decimals: None,
        fee_rate_svb: None,
        fee_sat: None,
        gas_budget: None,
        fee_amount: None,
        evm_overrides: None,
        memo: None,
        coins: Vec::new(),
        additional_payments: Vec::new(),
        fee_priority: None,
        expires_at: None,
        references: Vec::new(),
    }
}

/// What a session pays: `outputs` less its change and its allowances.
fn paid(outputs: &[MultisigOutput]) -> impl Iterator<Item = &MultisigOutput> {
    outputs
        .iter()
        .filter(|output| !output.is_change && !output.is_allowance)
}

/// What a session pays, as the send that would pay it. `None` where it pays
/// nothing, more than one asset, or an amount whose decimals are not known.
fn payment_request(
    wallet: &WalletState,
    outputs: &[MultisigOutput],
) -> Option<crate::send::SendExecutionRequest> {
    let mut paid = paid(outputs);
    let first = paid.next()?;
    let mut request = coin_request(&wallet.id, wallet.chain_id, first.address.clone());
    request.amount_str = first.amount.clone()?;
    request.contract_address = first.asset.clone();
    request.additional_payments = paid
        .map(|output| {
            Some(crate::send::SendPayment {
                address: output.address.clone(),
                amount: output
                    .amount
                    .clone()
                    .filter(|_| output.asset == first.asset)?,
                memo: None,
            })
        })
        .collect::<Option<_>>()?;
    Some(request)
}

/// What the history record of a session's submission says it pays: what
/// [`payment_request`] reads, or the first output alone where that is
/// nothing it can name, as of a transfer between the account's own
/// addresses. A token the wallet's list lacks is recorded by its id and in
/// its smallest unit, as its review states it: a signer who does not track it
/// still submits the session. A change of signers pays nothing, to the
/// account itself.
fn recorded_payment(
    wallet: &WalletState,
    outputs: &[MultisigOutput],
) -> Option<crate::send::SendExecutionRequest> {
    if outputs.is_empty() {
        let own = wallet.address_on(wallet.chain_id)?;
        let mut request = coin_request(&wallet.id, wallet.chain_id, own.to_string());
        request.amount_str = "0".into();
        return Some(request);
    }
    payment_request(wallet, outputs).or_else(|| {
        let output = paid(outputs).next().or_else(|| outputs.first())?;
        let mut request = coin_request(&wallet.id, wallet.chain_id, output.address.clone());
        request.amount_str = output
            .amount
            .clone()
            .unwrap_or_else(|| output.value.clone());
        request.contract_address = output.asset.clone();
        Some(request)
    })
}

/// Refused where nothing of a payment comes back
/// ([`crate::send::flow::refuse_lost_payment`]), whoever proposed it.
fn refuse_lost_payments(
    chain: Chain,
    outputs: &[MultisigOutput],
) -> Result<(), SpectraBridgeError> {
    for output in paid(outputs) {
        crate::send::flow::refuse_lost_payment(chain, &output.address, output.asset.as_deref())?;
    }
    Ok(())
}

/// The warning that `fee`, in the coin's smallest unit, is out of proportion
/// to what a session pays, as a single-key review gives it. A token the
/// wallet's list lacks has no symbol, and no amount or price to compare
/// either: its own warning says so, and there is none of the fee.
fn fee_warning(
    state: &crate::store::state::ResidentState,
    wallet: &WalletState,
    outputs: &[MultisigOutput],
    fee: &str,
) -> Option<ReviewWarning> {
    let fee = crate::amount::decimal::from_unit_digits(
        fee,
        u32::from(wallet.chain_id.native_decimals()),
    )?;
    let request = payment_request(wallet, outputs)?;
    let symbol = paid(outputs).next()?.symbol.as_deref()?;
    let values = super::send_preflight::review_values(state, &request, &fee);
    ReviewWarning::high_fee(&request, symbol, &fee, &values)
}

impl WalletService {
    async fn multisig_wallet(
        &self,
        wallet_id: &str,
    ) -> Result<(WalletState, MultisigScheme), SpectraBridgeError> {
        let wallet = self.stored_wallet(wallet_id).await?;
        let scheme = MultisigScheme::of(&wallet)
            .ok_or_else(|| SpectraBridgeError::invalid("This wallet is not a multisig account."))?;
        Ok((wallet, scheme))
    }

    async fn multisig_row(&self, id: &str) -> Result<MultisigSessionRow, SpectraBridgeError> {
        self.multisig_row_at(id)
            .await?
            .ok_or_else(|| SpectraBridgeError::invalid("No such multisig session"))
    }

    /// The session `id`'s row, `None` where `id` is no session's.
    async fn multisig_row_at(
        &self,
        id: &str,
    ) -> Result<Option<MultisigSessionRow>, SpectraBridgeError> {
        let db = self.bound_database().await?;
        let id = id.to_string();
        Ok(
            tokio::task::spawn_blocking(move || crate::wallet_db::multisig_session_load(&db, &id))
                .await
                .map_err(SpectraBridgeError::failure)??,
        )
    }

    /// The session, for an action on it: refused where it cannot be read.
    async fn multisig_load(&self, id: &str) -> Result<StoredSession, SpectraBridgeError> {
        self.read_session(self.multisig_row(id).await?)
            .await?
            .map_err(|_| SpectraBridgeError::InvalidInput {
                reason: unreadable(),
            })
    }

    async fn read_session(
        &self,
        row: MultisigSessionRow,
    ) -> Result<Result<StoredSession, UnreadableSession>, SpectraBridgeError> {
        let mut read = self.read_sessions(vec![row]).await?;
        read.pop()
            .ok_or_else(|| SpectraBridgeError::failure("a session was not read"))
    }

    /// `rows` as stored, each with what became of its submission: a Safe's
    /// from the sends that execute it, a Substrate session's from the
    /// session itself, which follows its approvals, beside the send that
    /// cancels them, and every other's from its submission's history record.
    async fn read_sessions(
        &self,
        rows: Vec<MultisigSessionRow>,
    ) -> Result<Vec<Result<StoredSession, UnreadableSession>>, SpectraBridgeError> {
        use crate::store::persistence_models::TransactionFailure;
        use crate::store::wallet_domain::TransactionStatus;
        let mut sessions: Vec<_> = rows.into_iter().map(read_stored).collect();
        let executions = if sessions
            .iter()
            .flatten()
            .any(|stored| matches!(stored.body, SessionBody::Safe(_)))
        {
            self.safe_executions().await?
        } else {
            HashMap::new()
        };
        let cancellations = if sessions
            .iter()
            .flatten()
            .any(|stored| matches!(stored.body, SessionBody::Substrate(_)))
        {
            self.multisig_cancellations().await?
        } else {
            Vec::new()
        };
        for stored in sessions.iter_mut().flatten() {
            match &stored.body {
                SessionBody::Safe(session) => {
                    let wallet = self.stored_wallet(&stored.wallet_id).await?;
                    stored.submitted_txid = self::safe::transaction_id(&wallet, session)
                        .ok()
                        .and_then(|id| executions.get(&id).cloned());
                }
                SessionBody::Substrate(_) => {
                    stored.cancellations = cancellations
                        .iter()
                        .filter(|(id, _)| *id == stored.id)
                        .map(|(_, timepoint)| timepoint.clone())
                        .collect();
                }
                _ => {
                    if let Some(record) = self.history_record(&stored.id).await? {
                        stored.failed = record.status == TransactionStatus::Failed;
                        stored.unresolved = record.status == TransactionStatus::Pending
                            && record.failure_reason
                                == Some(TransactionFailure::SubmissionOutcomeUnknown);
                        if !stored.unresolved {
                            stored.submitted_txid = record.transaction_hash;
                        }
                        // An order whose execution failed is its signers' to
                        // approve again.
                        if stored.failed
                            && let SessionBody::Ton(session) = &mut stored.body
                        {
                            self::ton::reopen(session);
                            stored.submitted_txid = None;
                        }
                    }
                }
            }
        }
        Ok(sessions)
    }

    /// The cancellations this device submitted, each by the session and the
    /// timepoint of the operation it ends: on their way, or done. One that
    /// failed cancelled nothing.
    async fn multisig_cancellations(&self) -> Result<Vec<(String, String)>, SpectraBridgeError> {
        let db = self.bound_database().await?;
        let sends =
            tokio::task::spawn_blocking(move || crate::wallet_db::multisig_cancellations(&db))
                .await??;
        let mut cancellations = Vec::new();
        for send in sends {
            let failed = self.history_record(&send.id).await?.is_some_and(|record| {
                record.status == crate::store::wallet_domain::TransactionStatus::Failed
            });
            if !failed {
                cancellations.push((send.session_id, send.timepoint));
            }
        }
        Ok(cancellations)
    }

    /// Refused while no server of `chain` would be sent a transaction, for
    /// what [`Self::broadcast_raw`] would refuse the last of them for.
    async fn require_broadcast_server(&self, chain: Chain) -> Result<(), SpectraBridgeError> {
        let endpoints = self
            .chain_endpoints(chain, &[EndpointCapability::Broadcast])
            .await?;
        let mut refusal = SpectraBridgeError::from(crate::api::error::ApiError::NoEndpoint);
        for endpoint in endpoints {
            match self.validate_broadcast_endpoint(chain, &endpoint.url).await {
                Ok(()) => return Ok(()),
                Err(error) => refusal = error,
            }
        }
        Err(refusal)
    }

    /// Submit a finished transaction, known as `id`, with the history record
    /// that follows it, whose id is the session's: stored before anything is
    /// sent, so a submission that nobody answers is not lost, and not where
    /// no server would be sent it. Sent again, it is the same transaction
    /// under the same record.
    async fn submit_recorded(
        &self,
        wallet: &WalletState,
        reviewed: &MultisigSession,
        payload: crate::send::payload::SignedPayload,
        id: String,
    ) -> Result<String, SpectraBridgeError> {
        use crate::store::persistence_models::TransactionFailure;
        use crate::store::wallet_domain::TransactionStatus;
        self.require_broadcast_server(wallet.chain_id).await?;
        let mut record = match self.history_record(&reviewed.id).await? {
            Some(record) => record,
            None => {
                let request = recorded_payment(wallet, &reviewed.outputs)
                    .ok_or_else(|| SpectraBridgeError::failure("The session pays nothing"))?;
                let source = wallet.address_on(wallet.chain_id).ok_or_else(|| {
                    SpectraBridgeError::failure("Wallet has no address on this network")
                })?;
                let mut record = self
                    .begin_send_record(wallet.chain_id, &request, source)
                    .await?;
                if reviewed.change.is_some() {
                    record.kind = crate::store::wallet_domain::TransactionKind::ChangeSigners;
                }
                record
            }
        };
        record.id = reviewed.id.clone();
        record.transaction_hash = Some(id.clone());
        record.status = TransactionStatus::Pending;
        record.failure_reason = Some(TransactionFailure::SubmissionOutcomeUnknown);
        self.save_send_record(record.clone()).await?;
        // An earlier transaction of the session's that failed ended its poll.
        self.status_trackers.write().await.remove(&record.id);
        let accepted = self.broadcast_raw(wallet.chain_id, payload).await?;
        if !accepted.eq_ignore_ascii_case(&id) {
            return Err(SpectraBridgeError::failure(
                "The network accepted another transaction id than the session's",
            ));
        }
        record.failure_reason = None;
        self.save_send_record(record).await?;
        Ok(id)
    }

    /// What `record`'s session proves of its transaction, once a status read
    /// did not find it: `None` where `record` is no session's. Open where
    /// the session's own transaction is not the one `record` follows.
    pub(super) async fn multisig_unlanded(
        &self,
        chain: Chain,
        record: &crate::store::persistence_models::TransactionRecord,
    ) -> Result<Option<UnlandedSend>, SpectraBridgeError> {
        let Some(row) = self.multisig_row_at(&record.id).await? else {
            return Ok(None);
        };
        let (Ok(stored), Some(hash)) = (read_stored(row), &record.transaction_hash) else {
            return Ok(Some(UnlandedSend::Open));
        };
        if stored.chain != chain || record.wallet_id.as_ref() != Some(&stored.wallet_id) {
            return Ok(Some(UnlandedSend::Open));
        }
        let wallet = self.stored_wallet(&stored.wallet_id).await?;
        Ok(Some(match &stored.body {
            SessionBody::Xrp(session) => {
                self.xrp_session_unlanded(&wallet, stored.created_at, session, hash)
                    .await?
            }
            SessionBody::Aptos(session) => {
                self.aptos_session_unlanded(&wallet, session, hash).await?
            }
            SessionBody::Stellar(session) => {
                self.stellar_session_unlanded(&wallet, session, hash)
                    .await?
            }
            SessionBody::Tron(session) => {
                self.tron_session_unlanded(&wallet, session, hash).await?
            }
            SessionBody::Cardano(session) => {
                self.cardano_session_unlanded(&wallet, session, hash)
                    .await?
            }
            SessionBody::Substrate(session) => self::substrate::unlanded(session, hash),
            SessionBody::Ton(session) => self.ton_session_unlanded(&wallet, session, hash).await?,
            SessionBody::Sui(session) => self.sui_session_unlanded(&wallet, session, hash).await?,
            // Nothing bounds when a Bitcoin-family transaction may land, and
            // a Safe's is its executor's send.
            SessionBody::Psbt { .. } | SessionBody::P2sh(_) | SessionBody::Safe(_) => {
                UnlandedSend::Open
            }
        }))
    }

    /// What became of the approval `hash` that executes the Substrate
    /// session `id`'s transfer, as refreshing the session reads it: `None`
    /// where `id` is no session's, and inside that while the approval is
    /// out, and where it never landed ([`Self::multisig_unlanded`]).
    pub(super) async fn multisig_execution_outcome(
        &self,
        id: &str,
        hash: &str,
    ) -> Result<
        Option<Option<crate::api::substrate_json_rpc::SubstrateFinalizedOutcome>>,
        SpectraBridgeError,
    > {
        let Some(row) = self.multisig_row_at(id).await? else {
            return Ok(None);
        };
        let mut stored = read_stored(row).map_err(|_| SpectraBridgeError::InvalidInput {
            reason: unreadable(),
        })?;
        let wallet = self.stored_wallet(&stored.wallet_id).await?;
        self.multisig_refresh(&wallet, &mut stored).await?;
        Ok(Some(match &stored.body {
            SessionBody::Substrate(session) => self::substrate::outcome(session, hash),
            _ => None,
        }))
    }

    async fn multisig_save(&self, stored: &StoredSession) -> Result<(), SpectraBridgeError> {
        let db = self.bound_database().await?;
        let payload = serde_json::to_string(stored)?;
        let (id, wallet_id) = (stored.id.clone(), stored.wallet_id.clone());
        tokio::task::spawn_blocking(move || {
            crate::wallet_db::multisig_session_save(&db, &id, &wallet_id, &payload)
        })
        .await
        .map_err(SpectraBridgeError::failure)??;
        Ok(())
    }

    /// The wallet's sessions, oldest first, each as read, or as what is known
    /// of one that cannot be read.
    async fn multisig_stored_for_wallet(
        &self,
        wallet_id: &str,
    ) -> Result<Vec<Result<StoredSession, UnreadableSession>>, SpectraBridgeError> {
        let db = self.bound_database().await?;
        let wallet_id = wallet_id.to_string();
        let rows = tokio::task::spawn_blocking(move || {
            crate::wallet_db::multisig_sessions_for_wallet(&db, &wallet_id)
        })
        .await
        .map_err(SpectraBridgeError::failure)??;
        self.read_sessions(rows).await
    }

    /// Read from the network what came of a session's approvals in flight,
    /// where its scheme submits approvals as transactions; what changed is
    /// saved. Why an approval sent nothing, or did not count, is returned
    /// when this read is the one that found it.
    async fn multisig_refresh(
        &self,
        wallet: &WalletState,
        stored: &mut StoredSession,
    ) -> Result<Option<SpectraBridgeError>, SpectraBridgeError> {
        match &stored.body {
            SessionBody::Substrate(_) => self.refresh_substrate(wallet, stored).await,
            _ => Ok(None),
        }
    }

    /// `stored` refreshed, for a read that shows it: a refresh the network
    /// does not answer leaves the session as stored.
    async fn multisig_refreshed(&self, wallet: &WalletState, stored: &mut StoredSession) {
        if let Err(error) = self.multisig_refresh(wallet, stored).await {
            tracing::warn!(session = %stored.id, %error, "multisig session not refreshed");
        }
    }

    /// The nonce `wallet`'s Safe runs next, read once for those of its
    /// `sessions` still open. A Safe that cannot be read leaves them as
    /// stored.
    async fn read_next_nonce(
        &self,
        wallet: &WalletState,
        sessions: &mut [Result<StoredSession, UnreadableSession>],
    ) {
        if !sessions.iter().flatten().any(|stored| {
            matches!(stored.body, SessionBody::Safe(_)) && stored.submitted_txid.is_none()
        }) {
            return;
        }
        match self.safe_next_nonce(wallet).await {
            Ok(next) => {
                for stored in sessions.iter_mut().flatten() {
                    stored.next_nonce = Some(next);
                }
            }
            Err(error) => tracing::warn!(wallet = %wallet.id, %error, "Safe's nonce not read"),
        }
    }

    /// `stored`, refreshed, as a signer reviews it, or with why it cannot be
    /// reviewed.
    async fn multisig_shown(
        &self,
        wallet: &WalletState,
        scheme: MultisigScheme,
        stored: Result<StoredSession, UnreadableSession>,
    ) -> MultisigSession {
        let mut stored = match stored {
            Ok(stored) => stored,
            Err(named) => {
                return unreviewed(
                    wallet,
                    scheme,
                    named.id,
                    named.created_at,
                    named.submitted_txid,
                    unreadable(),
                );
            }
        };
        self.multisig_refreshed(wallet, &mut stored).await;
        match self.multisig_view(wallet, &stored).await {
            Ok(view) => view,
            Err(error) => {
                tracing::warn!(session = %stored.id, %error, "multisig session cannot be reviewed");
                let problem = match error {
                    SpectraBridgeError::InvalidInput { reason }
                    | SpectraBridgeError::Failure { reason } => reason,
                    // A parser's own words are for the log.
                    _ => crate::error::LocalizableMessage::sentence(
                        "This transaction cannot be reviewed; it can only be discarded.",
                    ),
                };
                unreviewed(
                    wallet,
                    scheme,
                    stored.id,
                    Some(stored.created_at as u64),
                    stored.submitted_txid,
                    problem,
                )
            }
        }
    }

    /// The open sessions of `wallet_id`: not yet submitted. One that cannot
    /// be read can never be signed, submitted or finalized, so what it would
    /// spend is free, and it is not among them.
    async fn multisig_open_sessions(
        &self,
        wallet_id: &str,
    ) -> Result<Vec<StoredSession>, SpectraBridgeError> {
        Ok(self
            .multisig_stored_for_wallet(wallet_id)
            .await?
            .into_iter()
            .flatten()
            .filter(|stored| stored.submitted_txid.is_none())
            .collect())
    }

    /// `stored` as a signer reviews it: the scheme's review, with each
    /// signer this device holds named by its wallet.
    async fn multisig_view(
        &self,
        wallet: &WalletState,
        stored: &StoredSession,
    ) -> Result<MultisigSession, SpectraBridgeError> {
        let (scheme, mut review) = match &stored.body {
            SessionBody::Psbt { psbt } => (
                MultisigScheme::SortedMulti,
                self::psbt::review(wallet, psbt, self.tracked_places(wallet).await?)?,
            ),
            SessionBody::P2sh(spend) => (
                MultisigScheme::SortedMulti,
                self::psbt::review_p2sh(wallet, spend, self.tracked_places(wallet).await?)?,
            ),
            SessionBody::Safe(session) => {
                (MultisigScheme::Safe, self::safe::review(wallet, session)?)
            }
            SessionBody::Tron(session) => (
                MultisigScheme::TronPermissions,
                self::tron::review(wallet, session)?,
            ),
            SessionBody::Xrp(session) => (
                MultisigScheme::XrplSignerList,
                self::xrp::review(wallet, session)?,
            ),
            SessionBody::Stellar(session) => (
                MultisigScheme::StellarSigners,
                self::stellar::review(wallet, session)?,
            ),
            SessionBody::Sui(session) => (
                MultisigScheme::SuiMultisig,
                self::sui::review(wallet, session)?,
            ),
            SessionBody::Aptos(session) => (
                MultisigScheme::AptosMultiKey,
                self::aptos::review(wallet, session)?,
            ),
            SessionBody::Cardano(session) => (
                MultisigScheme::CardanoNativeScript,
                self::cardano::review(wallet, session)?,
            ),
            SessionBody::Substrate(session) => (
                MultisigScheme::SubstrateMultisig,
                self::substrate::review(wallet, session)?,
            ),
            SessionBody::Ton(session) => (
                MultisigScheme::TonMultisig,
                self::ton::review(wallet, session)?,
            ),
        };
        let warnings = {
            let state = self.wallet_state.read().await;
            name_amounts(
                &state,
                stored.chain,
                &mut review.inputs,
                &mut review.outputs,
            );
            fee_warning(&state, wallet, &review.outputs, &review.fee)
        };
        // Before this device's own wallets are named among the signers, which
        // another signer's device names otherwise.
        let review_digest = shown_digest(
            &review.digest,
            &review.inputs,
            &review.outputs,
            review.change.as_ref(),
        )?;
        let mut signers = review.signers;
        self.name_signer_wallets(wallet, scheme, &mut signers).await;
        let mut change = review.change;
        if let Some(change) = &mut change {
            for signer in change
                .permissions
                .iter_mut()
                .flat_map(|permission| &mut permission.signers)
            {
                signer.wallet_id = self
                    .signer_wallet(wallet.chain_id, scheme, &signer.signer)
                    .await;
            }
            change.warn_of_lockout();
        }
        let open = stored.submitted_txid.is_none();
        let (notice, takes_signatures) = match &stored.body {
            SessionBody::Substrate(session) if open => (
                self::substrate::notice(session, &stored.cancellations),
                self::substrate::takes_approvals(session, &stored.cancellations),
            ),
            SessionBody::Safe(session) if open => self::safe::queued(session, stored.next_nonce),
            _ if stored.unresolved => (Some(stored.unresolved_notice()), false),
            SessionBody::Ton(_) if stored.failed => (Some(self::ton::failed()), open),
            _ if stored.failed => (Some(failed()), false),
            _ => (None, open),
        };
        let canceller = match &stored.body {
            SessionBody::Substrate(session) if open => {
                self::substrate::canceller(session, &stored.cancellations)
            }
            _ => None,
        };
        let canceller_wallet_id = signers
            .iter()
            .find(|signer| Some(signer.signer.as_str()) == canceller)
            .and_then(|signer| signer.wallet_id.clone());
        Ok(MultisigSession {
            id: stored.id.clone(),
            wallet_id: stored.wallet_id.clone(),
            chain: stored.chain,
            scheme,
            created_at: Some(stored.created_at as u64),
            problem: None,
            notice,
            takes_signatures,
            transaction_id: review.transaction_id,
            review_digest,
            threshold: review.threshold,
            signed_weight: signed_weight(&signers),
            signers,
            inputs: review.inputs,
            outputs: review.outputs,
            change,
            fee: review.fee,
            warnings: self::psbt::replayable(stored)
                .into_iter()
                .chain(warnings)
                .collect(),
            deposit: match &stored.body {
                SessionBody::Substrate(session) => self::substrate::deposit(session),
                _ => None,
            },
            attached: match &stored.body {
                SessionBody::Ton(session) if takes_signatures => {
                    Some(self::ton::attached(session).to_string())
                }
                _ => None,
            },
            sequence: review.sequence,
            expires_at: review.expires_at,
            expires_at_height: review.expires_at_height,
            complete: review.complete,
            canceller_wallet_id,
            data: review.data,
            submitted_txid: stored.submitted_txid.clone(),
        })
    }

    /// Name the wallet on this device that holds each signer, where one
    /// does: a wallet with keys, on the account's network, at the signer's
    /// address.
    async fn name_signer_wallets(
        &self,
        account: &WalletState,
        scheme: MultisigScheme,
        signers: &mut [MultisigSigner],
    ) {
        for signer in signers.iter_mut() {
            signer.wallet_id = self
                .signer_wallet(account.chain_id, scheme, &signer.signer)
                .await;
        }
    }

    /// The wallet on this device that signs as `signer` on `chain`. The
    /// account's own is one, where its key is among its signers.
    async fn signer_wallet(
        &self,
        chain: Chain,
        scheme: MultisigScheme,
        signer: &str,
    ) -> Option<String> {
        let address = signer_address(scheme, chain, signer)?;
        let address = crate::send::flow::account_spelling(chain, &address);
        self.wallet_state
            .read()
            .await
            .wallets
            .iter()
            .filter(|wallet| !wallet.is_watch_only())
            .find(|wallet| {
                wallet.chain_id == chain
                    && wallet.address_on(chain).is_some_and(|own| {
                        crate::send::flow::account_spelling(chain, own) == address
                    })
            })
            .map(|wallet| wallet.id.clone())
    }

    /// The token `spend` pays, as the wallet's token list has it, `None` for
    /// the network's coin; refused where the list lacks it, and where what
    /// is paid would be lost with it.
    async fn spend_token(
        &self,
        wallet: &WalletState,
        spend: &MultisigSpend,
    ) -> Result<Option<crate::catalog::tokens::TokenDeploymentEntry>, SpectraBridgeError> {
        let Some(asset) = spend.asset.as_deref().map(str::trim) else {
            return Ok(None);
        };
        let chain = wallet.chain_id;
        crate::send::flow::refuse_lost_payment(chain, spend.to_address.trim(), Some(asset))?;
        let state = self.wallet_state.read().await;
        crate::store::token_preferences::tracked_token(&state, chain, asset)
            .map(|entry| Some(entry.token.clone()))
            .ok_or_else(|| {
                SpectraBridgeError::refused(
                    "%@ on %@ is not a token this wallet tracks",
                    [asset, chain.chain_display_name()],
                )
            })
    }

    /// The token `spend` pays ([`Self::spend_token`]), and how much, in its
    /// smallest unit or in the network's coin's. Refused where the network
    /// states other decimals for the token than the wallet's list, which the
    /// amount is scaled by.
    async fn spent_units(
        &self,
        wallet: &WalletState,
        spend: &MultisigSpend,
    ) -> Result<(Option<crate::catalog::tokens::TokenDeploymentEntry>, u128), SpectraBridgeError>
    {
        let chain = wallet.chain_id;
        let token = self.spend_token(wallet, spend).await?;
        let decimals = token
            .as_ref()
            .map_or(u32::from(chain.native_decimals()), |token| token.decimals);
        let units = crate::amount::decimal::to_units(spend.amount.trim(), decimals)
            .filter(|units| *units > 0)
            .ok_or_else(|| SpectraBridgeError::invalid("Invalid amount"))?;
        if let Some(token) = &token {
            let stated = self
                .token_decimals(chain, &token.contract, crate::service::MetadataRead::Fresh)
                .await?;
            if u32::from(stated) != token.decimals {
                return Err(SpectraBridgeError::failure(
                    "Token decimals do not match the selected network",
                ));
            }
        }
        Ok((token, units))
    }
}

/// The address a signer signs from, for the schemes whose signers are
/// accounts or keys of their own; `None` where a signer is a cosigner key
/// the account wallet itself holds.
fn signer_address(scheme: MultisigScheme, _chain: Chain, signer: &str) -> Option<String> {
    match scheme {
        MultisigScheme::SortedMulti | MultisigScheme::CardanoNativeScript => None,
        MultisigScheme::Safe
        | MultisigScheme::TronPermissions
        | MultisigScheme::XrplSignerList
        | MultisigScheme::StellarSigners
        | MultisigScheme::SubstrateMultisig
        | MultisigScheme::TonMultisig => Some(signer.to_string()),
        MultisigScheme::SuiMultisig => self::sui::member_address(signer),
        MultisigScheme::AptosMultiKey => self::aptos::member_address(signer),
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl WalletService {
    /// The account's policy: its signers, their weights and thresholds,
    /// read from the network where the network keeps it.
    pub async fn multisig_account(
        &self,
        wallet_id: String,
    ) -> Result<MultisigAccount, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let (wallet, scheme) = this.multisig_wallet(&wallet_id).await?;
            let mut account = match scheme {
                MultisigScheme::SortedMulti => self::psbt::account(&wallet)?,
                MultisigScheme::Safe => this.safe_account(&wallet).await?,
                MultisigScheme::TronPermissions => this.tron_account(&wallet).await?,
                MultisigScheme::XrplSignerList => this.xrp_account(&wallet).await?,
                MultisigScheme::StellarSigners => this.stellar_account(&wallet).await?,
                MultisigScheme::SuiMultisig => self::sui::account(&wallet)?,
                MultisigScheme::AptosMultiKey => self::aptos::account(&wallet)?,
                MultisigScheme::CardanoNativeScript => self::cardano::account(&wallet)?,
                MultisigScheme::SubstrateMultisig => self::substrate::account(&wallet)?,
                MultisigScheme::TonMultisig => this.ton_account(&wallet).await?,
            };
            account.signer_sets = signer_change::editable(scheme, &account.permissions);
            for permission in &mut account.permissions {
                this.name_signer_wallets(&wallet, scheme, &mut permission.signers)
                    .await;
            }
            account.signer_wallet_ids = match scheme {
                MultisigScheme::SortedMulti => {
                    if matches!(
                        wallet.signing,
                        crate::store::state::WalletSigning::SeedPhrase { .. }
                    ) {
                        vec![wallet.id.clone()]
                    } else {
                        Vec::new()
                    }
                }
                // A cosigner's CIP-1854 key is found in any phrase wallet.
                MultisigScheme::CardanoNativeScript => this
                    .wallet_state
                    .read()
                    .await
                    .wallets
                    .iter()
                    .filter(|other| {
                        other.chain_id == wallet.chain_id
                            && matches!(
                                other.signing,
                                crate::store::state::WalletSigning::SeedPhrase { .. }
                            )
                    })
                    .map(|other| other.id.clone())
                    .collect(),
                _ => {
                    let mut ids: Vec<String> = account
                        .permissions
                        .iter()
                        .flat_map(|permission| &permission.signers)
                        .filter_map(|signer| signer.wallet_id.clone())
                        .collect();
                    ids.dedup();
                    ids.sort();
                    ids.dedup();
                    ids
                }
            };
            Ok(account)
        })
        .await
    }

    /// A session paying `spend` from the account, for its signers to sign.
    /// Refused to an address no one can spend from, and to the account's own
    /// unless it has many: paying one of them is how it consolidates coins.
    pub async fn create_multisig(
        &self,
        wallet_id: String,
        spend: MultisigSpend,
    ) -> Result<MultisigSession, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let this = &this;
            let (wallet, scheme) = this.multisig_wallet(&wallet_id).await?;
            // A memo only where the network's payments carry one.
            let mut spend = spend;
            spend.memo = spend
                .memo
                .as_ref()
                .map(|memo| memo.validated(wallet.chain_id))
                .transpose()?;
            let (chain, to) = (wallet.chain_id, spend.to_address.trim());
            crate::send::flow::refuse_unspendable(chain, to)?;
            if spend.asset.is_some() && !scheme.pays_tokens(chain) {
                return Err(SpectraBridgeError::refused(
                    "A multisig account on %@ pays only the network's own coin.",
                    [chain.chain_display_name()],
                ));
            }
            if scheme != MultisigScheme::SortedMulti
                && wallet
                    .address_on(chain)
                    .is_some_and(|own| crate::send::flow::names_one_account(chain, own, to))
            {
                return Err(SpectraBridgeError::invalid(
                    "The recipient is this wallet's own address.",
                ));
            }
            let mut newest_input = None;
            let body = match scheme {
                MultisigScheme::SortedMulti => {
                    let (body, newest) = this.create_psbt(&wallet, &spend).await?;
                    newest_input = newest;
                    body
                }
                MultisigScheme::Safe => this.create_safe(&wallet, &spend).await?,
                MultisigScheme::TronPermissions => this.create_tron(&wallet, &spend).await?,
                MultisigScheme::XrplSignerList => this.create_xrp(&wallet, &spend).await?,
                MultisigScheme::StellarSigners => this.create_stellar(&wallet, &spend).await?,
                MultisigScheme::SuiMultisig => this.create_sui(&wallet, &spend).await?,
                MultisigScheme::AptosMultiKey => this.create_aptos(&wallet, &spend).await?,
                MultisigScheme::CardanoNativeScript => this.create_cardano(&wallet, &spend).await?,
                MultisigScheme::SubstrateMultisig => {
                    let open = this.multisig_open_sessions(&wallet_id).await?;
                    this.create_substrate(&wallet, &spend, &open).await?
                }
                MultisigScheme::TonMultisig => this.create_ton(&wallet, &spend).await?,
            };
            let stored = StoredSession {
                newest_input,
                ..StoredSession::new(&wallet, body)
            };
            let view = this.multisig_view(&wallet, &stored).await?;
            this.multisig_save(&stored).await?;
            Ok(view)
        })
        .await
    }

    /// A session changing who signs for the account, for its signers of now
    /// to sign, or its own key where it has no others yet. Refused where no
    /// one could sign for the account afterwards, and where nothing would
    /// change.
    pub async fn create_multisig_signer_change(
        &self,
        wallet_id: String,
        change: MultisigSignerChange,
    ) -> Result<MultisigSession, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let this = &this;
            let (wallet, scheme) = this.multisig_wallet(&wallet_id).await?;
            let rules = scheme.signer_rules().ok_or_else(|| {
                SpectraBridgeError::invalid(
                    "This account's address is derived from its signers: other signers make another account. Move the funds there instead.",
                )
            })?;
            let set = self::signer_change::checked(wallet.chain_id, &rules, &change)?;
            let body = match scheme {
                MultisigScheme::Safe => this.create_safe_change(&wallet, &change, set).await?,
                MultisigScheme::TronPermissions => {
                    this.create_tron_change(&wallet, &change, set).await?
                }
                MultisigScheme::XrplSignerList => {
                    this.create_xrp_change(&wallet, &change, set).await?
                }
                MultisigScheme::StellarSigners => {
                    this.create_stellar_change(&wallet, &change, set).await?
                }
                MultisigScheme::TonMultisig => {
                    this.create_ton_change(&wallet, &change, set).await?
                }
                _ => return Err(SpectraBridgeError::failure("no signer change here")),
            };
            let stored = StoredSession::new(&wallet, body);
            let view = this.multisig_view(&wallet, &stored).await?;
            this.multisig_save(&stored).await?;
            Ok(view)
        })
        .await
    }

    /// Read a session another signer or coordinator wrote, refused unless
    /// it is this account's, and where what it pays would be lost. A copy of
    /// a transaction an open session holds joins it, its signatures with the
    /// session's.
    pub async fn import_multisig(
        &self,
        wallet_id: String,
        data: String,
    ) -> Result<MultisigSession, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let this = &this;
            let (wallet, scheme) = this.multisig_wallet(&wallet_id).await?;
            let open = this.multisig_open_sessions(&wallet_id).await?;
            let stored = match scheme {
                MultisigScheme::SortedMulti
                    if wallet.chain_id.utxo_multisig_script()
                        == Some(crate::derivation::multisig::UtxoMultisigScript::Sh) =>
                {
                    this.import_p2sh(&wallet, open, data.trim()).await?
                }
                MultisigScheme::SortedMulti => self::psbt::import(&wallet, open, data.trim())?,
                MultisigScheme::Safe => this.import_safe(&wallet, open, data.trim()).await?,
                MultisigScheme::TronPermissions => {
                    this.import_tron(&wallet, open, data.trim()).await?
                }
                MultisigScheme::XrplSignerList => {
                    this.import_xrp(&wallet, open, data.trim()).await?
                }
                MultisigScheme::StellarSigners => {
                    this.import_stellar(&wallet, open, data.trim()).await?
                }
                MultisigScheme::SuiMultisig => this.import_sui(&wallet, open, data.trim()).await?,
                MultisigScheme::AptosMultiKey => this.import_aptos(&wallet, open, data.trim())?,
                MultisigScheme::CardanoNativeScript => {
                    this.import_cardano(&wallet, open, data.trim()).await?
                }
                MultisigScheme::SubstrateMultisig => {
                    this.import_substrate(&wallet, open, data.trim()).await?
                }
                MultisigScheme::TonMultisig => this.import_ton(&wallet, open, data.trim()).await?,
            };
            // A copy that joined a session which takes no more signatures.
            if stored.unresolved {
                return Err(SpectraBridgeError::InvalidInput {
                    reason: stored.unresolved_notice(),
                });
            }
            let view = this.multisig_view(&wallet, &stored).await?;
            refuse_lost_payments(wallet.chain_id, &view.outputs)?;
            this.multisig_save(&stored).await?;
            Ok(view)
        })
        .await
    }

    /// Sign session `session_id`, once it is still the one reviewed
    /// (`review_digest`): as the account's own cosigner key where the
    /// scheme keeps cosigner keys in the account wallet, or as
    /// `signer_wallet_id`, one of the policy's signers, elsewhere.
    /// `password` unlocks whichever wallet signs.
    pub async fn sign_multisig(
        &self,
        session_id: String,
        review_digest: String,
        signer_wallet_id: Option<String>,
        password: Option<String>,
    ) -> Result<MultisigSession, SpectraBridgeError> {
        let password = password.map(zeroize::Zeroizing::new);
        let this = self.clone();
        crate::service::worker::run(async move {
            let this = &this;
            let mut stored = this.multisig_load(&session_id).await?;
            if stored.submitted_txid.is_some() {
                return Err(SpectraBridgeError::invalid(
                    "This session was already submitted.",
                ));
            }
            let (wallet, scheme) = this.multisig_wallet(&stored.wallet_id).await?;
            // What came of an approval in flight decides what this one is.
            if let Some(notice) = this.multisig_refresh(&wallet, &mut stored).await? {
                return Err(notice);
            }
            if stored.submitted_txid.is_some() {
                return Err(SpectraBridgeError::invalid(
                    "This session was already submitted.",
                ));
            }
            if stored.unresolved {
                return Err(SpectraBridgeError::InvalidInput {
                    reason: stored.unresolved_notice(),
                });
            }
            let reviewed = this.multisig_view(&wallet, &stored).await?;
            if reviewed.review_digest != review_digest.trim() {
                return Err(SpectraBridgeError::invalid(
                    "The session is not the one reviewed; review it again.",
                ));
            }
            refuse_lost_payments(wallet.chain_id, &reviewed.outputs)?;
            match scheme {
                MultisigScheme::SortedMulti => {
                    if signer_wallet_id.is_some_and(|id| id != wallet.id) {
                        return Err(SpectraBridgeError::invalid(
                            "A cosigner signs with the phrase added to the multisig wallet itself.",
                        ));
                    }
                    this.sign_psbt(&wallet, &mut stored, password).await?;
                }
                MultisigScheme::Safe => {
                    this.sign_safe(&wallet, &mut stored, signer_wallet_id, password)
                        .await?;
                }
                MultisigScheme::TronPermissions => {
                    this.sign_tron(&wallet, &mut stored, signer_wallet_id, password)
                        .await?;
                }
                MultisigScheme::XrplSignerList => {
                    this.sign_xrp(&wallet, &mut stored, signer_wallet_id, password)
                        .await?;
                }
                MultisigScheme::StellarSigners => {
                    this.sign_stellar(&wallet, &mut stored, signer_wallet_id, password)
                        .await?;
                }
                MultisigScheme::SuiMultisig => {
                    this.sign_sui(&wallet, &mut stored, signer_wallet_id, password)
                        .await?;
                }
                MultisigScheme::AptosMultiKey => {
                    this.sign_aptos(&wallet, &mut stored, signer_wallet_id, password)
                        .await?;
                }
                MultisigScheme::CardanoNativeScript => {
                    this.sign_cardano(&wallet, &mut stored, signer_wallet_id, password)
                        .await?;
                }
                MultisigScheme::SubstrateMultisig => {
                    this.sign_substrate(&wallet, &mut stored, signer_wallet_id, password)
                        .await?;
                }
                MultisigScheme::TonMultisig => {
                    this.sign_ton(&wallet, &mut stored, signer_wallet_id, password)
                        .await?;
                }
            }
            let view = this.multisig_view(&wallet, &stored).await?;
            this.multisig_save(&stored).await?;
            Ok(view)
        })
        .await
    }

    /// The account's sessions, oldest first, each refreshed from the
    /// network where approvals in flight wait on it. One that cannot be read
    /// or reviewed is listed with its `problem`.
    pub async fn multisig_sessions(
        &self,
        wallet_id: String,
    ) -> Result<Vec<MultisigSession>, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let (wallet, scheme) = this.multisig_wallet(&wallet_id).await?;
            let mut held = this.multisig_stored_for_wallet(&wallet_id).await?;
            this.read_next_nonce(&wallet, &mut held).await;
            let mut sessions = Vec::new();
            for stored in held {
                sessions.push(this.multisig_shown(&wallet, scheme, stored).await);
            }
            Ok(sessions)
        })
        .await
    }

    /// Submit the session's transaction once enough signers signed, its
    /// state first read again from the network. Refused where nothing is
    /// submitted as it is ([`MultisigSubmission`]): a Safe's is executed by
    /// one of its owners (`build_safe_execution`).
    pub async fn submit_multisig(
        &self,
        session_id: String,
    ) -> Result<MultisigSession, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let this = &this;
            let mut stored = this.multisig_load(&session_id).await?;
            if stored.submitted_txid.is_some() {
                return Err(SpectraBridgeError::invalid(
                    "This session was already submitted.",
                ));
            }
            let (wallet, _) = this.multisig_wallet(&stored.wallet_id).await?;
            // One that cannot be reviewed is refused, whatever its scheme.
            let reviewed = this.multisig_view(&wallet, &stored).await?;
            let (payload, id) = match &stored.body {
                SessionBody::Psbt { .. } | SessionBody::P2sh(_) => {
                    this.finished_psbt(&wallet, &stored.body).await?
                }
                SessionBody::Safe(_) => {
                    return Err(self::safe::refuse_submission());
                }
                SessionBody::Tron(session) => this.finished_tron(&wallet, session).await?,
                SessionBody::Xrp(session) => this.finished_xrp(&wallet, session).await?,
                SessionBody::Stellar(session) => this.finished_stellar(&wallet, session).await?,
                SessionBody::Sui(session) => this.finished_sui(&wallet, session).await?,
                SessionBody::Aptos(session) => this.finished_aptos(&wallet, session).await?,
                SessionBody::Cardano(session) => this.finished_cardano(&wallet, session).await?,
                SessionBody::Substrate(_) => {
                    return Err(self::substrate::refuse_submission());
                }
                SessionBody::Ton(_) => {
                    return Err(self::ton::refuse_submission());
                }
            };
            let txid = this
                .submit_recorded(&wallet, &reviewed, payload, id)
                .await?;
            stored.submitted_txid = Some(txid);
            stored.unresolved = false;
            let view = this.multisig_view(&wallet, &stored).await?;
            this.multisig_save(&stored).await?;
            Ok(view)
        })
        .await
    }

    /// Forget a session; what it would spend is free for another. Refused
    /// while the record of its submission is pending: only the session's own
    /// transaction can prove that it never landed.
    pub async fn discard_multisig(&self, session_id: String) -> Result<(), SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let record = this.history_record(&session_id).await?;
            if record.is_some_and(|record| {
                record.status == crate::store::wallet_domain::TransactionStatus::Pending
            }) {
                return Err(SpectraBridgeError::invalid(
                    "This transaction was submitted and may be on the network, so what it spends is not free. It cannot be discarded.",
                ));
            }
            let db = this.bound_database().await?;
            tokio::task::spawn_blocking(move || {
                crate::wallet_db::multisig_session_delete(&db, &session_id)
            })
            .await
            .map_err(SpectraBridgeError::failure)??;
            Ok(())
        })
        .await
    }
}

impl WalletService {
    /// One session, refreshed as `multisig_sessions` refreshes each.
    pub async fn multisig_session(
        &self,
        session_id: String,
    ) -> Result<MultisigSession, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let row = this.multisig_row(&session_id).await?;
            let (wallet, scheme) = this.multisig_wallet(&row.wallet_id).await?;
            let mut stored = this.read_session(row).await?;
            this.read_next_nonce(&wallet, std::slice::from_mut(&mut stored))
                .await;
            Ok(this.multisig_shown(&wallet, scheme, stored).await)
        })
        .await
    }

    /// The finished transaction, as its network takes it, once enough
    /// signers signed. Nothing is submitted.
    pub async fn finalize_multisig(
        &self,
        session_id: String,
    ) -> Result<String, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let stored = this.multisig_load(&session_id).await?;
            let (wallet, _) = this.multisig_wallet(&stored.wallet_id).await?;
            // One that cannot be reviewed is refused, whatever its scheme.
            let reviewed = this.multisig_view(&wallet, &stored).await?;
            match &stored.body {
                SessionBody::Psbt { psbt } => self::psbt::finalize(&wallet, psbt),
                SessionBody::P2sh(spend) => self::psbt::finalize_p2sh(&wallet, spend),
                SessionBody::Safe(session) => self::safe::finalize(&wallet, session),
                SessionBody::Sui(session) => {
                    let (transaction, signature) = Self::finalize_sui(&wallet, session)?;
                    Ok(json!({ "txBytes": transaction, "signature": signature }).to_string())
                }
                SessionBody::Aptos(session) => {
                    Ok(hex::encode(Self::finalize_aptos(&wallet, session)?))
                }
                SessionBody::Substrate(_) => Err(self::substrate::refuse_submission()),
                SessionBody::Ton(_) => Err(self::ton::refuse_submission()),
                SessionBody::Tron(_)
                | SessionBody::Xrp(_)
                | SessionBody::Stellar(_)
                | SessionBody::Cardano(_) => {
                    if !reviewed.complete {
                        return Err(SpectraBridgeError::invalid(
                            "The signers' weights do not yet meet the threshold.",
                        ));
                    }
                    Ok(reviewed.data)
                }
            }
        })
        .await
    }
}

#[cfg(test)]
#[path = "../tests/multisig_fee.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/multisig_record.rs"]
mod record_tests;
