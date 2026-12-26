//! A TON multisig v2 account's sessions: an order paying TON or a jetton
//! from the multisig, or giving it other signers and another threshold,
//! proposed and approved on the network. Approvals are messages,
//! not signatures gathered as data: the first signer's wallet proposes the
//! order, which the multisig deploys as an Order contract at an address its
//! number derives, and each other signer's wallet approves it there; the
//! approval that meets the threshold has the multisig execute it, so a
//! session has nothing left to submit. The multisig is a watched wallet;
//! its signers and threshold are read from the contract, whose code must be
//! the v2 multisig's, and an order's approvals from the Order contract,
//! before every proposal and approval. An order proposed under signers the
//! multisig no longer has takes no approval here: the contract would turn
//! it away, spent.
//!
//! A jetton leaves from the multisig's own jetton wallet, which is all an
//! order names. Which jetton that is, is proven before the order is shown
//! as paying it, and again before each signature: the wallet names its
//! master and its owner, the master's own `get_wallet_address` gives the
//! same wallet for the multisig, and the wallet's token list has the
//! master.
//!
//! A change of signers keeps the multisig's proposers, whom the order has to
//! write again; the review names each.
//!
//! The message that executes the order is the one that spends from the
//! account: a history record under the session's id follows it, written
//! before it is sent, and settles on the trace of that message through the
//! contracts. One that failed or expired leaves the order open again.
use super::signer_change::{self, SignerSet};
use super::*;
use super::{
    MultisigAccount, MultisigOutput, MultisigPermission, MultisigPermissionChange,
    MultisigPolicyChange, MultisigScheme, MultisigSigner, MultisigSignerChange,
    MultisigSignerWeight, MultisigSpend, SessionBody, SessionReview, StoredSession,
};
use crate::api::toncenter_v3::{TonJettonExpectation, TonTransferExpectation};
use crate::derivation::ton::{cell_from_boc, friendly_address, parse_ton_address};
use crate::derivation::ton_cell::Cell;
use crate::error::LocalizableMessage;
use crate::send::payload::SignedPayload;
use crate::send::ton_multisig::{
    self as ton, MultisigData, OrderState, TonAccount, TonJettonOrder, TonOrder, TonParameters,
    TonTransferOrder,
};
use crate::service::pending_status::UnlandedSend;
use crate::store::state::WalletState;
use base64::{Engine, engine::general_purpose::STANDARD};

/// The most signers a multisig v2 contract holds.
pub(super) const MAX_SIGNERS: u32 = 255;

/// The account's one permission, as its page and a change of its signers
/// name it.
const MULTISIG: &str = "multisig";

/// What a proposal attaches, as the multisig's own interface does: the
/// order's deployment, storage and execution, the rest staying with the
/// multisig. The contract refuses a proposal that attaches less than those
/// cost (`calculate_order_processing_cost`). At the basechain's prices the
/// largest order, a change to 255 signers beside 255 proposers, open for a
/// year, costs about 0.15 TON.
const NEW_ORDER_NANOTONS: u64 = 200_000_000;
/// What an approval attaches; the order returns what it does not spend.
const APPROVE_NANOTONS: u64 = 100_000_000;
/// What the basechain charges for each cell and bit of a message's body, in
/// nanotons (config param 25).
const CELL_PRICE: u64 = 40_000;
const BIT_PRICE: u64 = 400;
/// How long an order may gather approvals unless asked otherwise.
const DEFAULT_LIFETIME_SECS: u64 = 7 * 86_400;
const MAX_LIFETIME_SECS: u64 = 365 * 86_400;

/// A session's content: the order, and what the network last showed of its
/// signers and approvals.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct TonSession {
    /// The order, a BOC in base64: one action.
    pub order: String,
    /// The jetton the order pays, as the wallet's token list writes its
    /// master: that of the jetton wallet the order names, proven when the
    /// session was built or read. `None` for any other order.
    pub jetton: Option<String>,
    /// When the order expires, in unix seconds.
    pub expiration: u64,
    /// The order's number, once proposed.
    pub seqno: Option<u64>,
    /// The signers it is approved by, in index order, raw: the multisig's
    /// until proposed, the order's own after.
    pub signers: Vec<String>,
    pub threshold: u8,
    /// The indices of the signers whose approvals the network shows, or
    /// that were sent from here since it last looked.
    pub approvals: Vec<u8>,
    /// The message sent from here that executes the order.
    pub execution: Option<Execution>,
}

/// A signer's wallet message whose approval meets the threshold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Execution {
    /// The external message's hash, in base64.
    pub message: String,
    /// The signer's wallet, the seqno the message takes there, and when the
    /// wallet stops accepting it.
    pub sender: String,
    pub wallet_seqno: u32,
    pub valid_until: u32,
    /// The signer's index.
    pub signer: u8,
    /// It proposes the order as well: the multisig's threshold is one.
    pub proposes: bool,
}

/// What one signer hands the next.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Shared {
    order: String,
    expiration: u64,
    seqno: Option<u64>,
}

fn raw(account: &TonAccount) -> String {
    format!("{}:{}", account.0, hex::encode(account.1))
}

fn account_of(address: &str) -> Result<TonAccount, SpectraBridgeError> {
    let parsed = parse_ton_address(address.trim())?;
    Ok((parsed.workchain, parsed.account_id))
}

fn multisig_account(wallet: &WalletState) -> Result<TonAccount, SpectraBridgeError> {
    account_of(
        wallet
            .address_on(wallet.chain_id)
            .ok_or_else(|| SpectraBridgeError::invalid("This wallet has no TON address."))?,
    )
}

fn order_cell(text: &str) -> Result<Cell, SpectraBridgeError> {
    Ok(cell_from_boc(&STANDARD.decode(text.trim()).map_err(
        |_| SpectraBridgeError::invalid("Not a TON order."),
    )?)?)
}

/// What a signature is given for: the order and when it expires.
fn digest(order: &Cell, expiration: u64) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(order.hash_depth().0);
    hasher.update(expiration.to_be_bytes());
    hex::encode(hasher.finalize())
}

fn members(
    signers: &[String],
    approvals: &[u8],
) -> Result<Vec<MultisigSigner>, SpectraBridgeError> {
    signers
        .iter()
        .enumerate()
        .map(|(index, signer)| {
            let account = account_of(signer)?;
            Ok(MultisigSigner {
                signer: friendly_address(account.0, &account.1, true),
                weight: 1,
                signed: approvals.contains(&(index as u8)),
                wallet_id: None,
            })
        })
        .collect()
}

/// The most the multisig pays, in TON, to carry out `order`, beside what the
/// order pays ([`WalletService::ton_network_fee`]). Everything before that
/// comes out of what the proposal attached: the order's deployment, storage
/// and execution (`calculate_order_processing_cost`), its rest then joining
/// the multisig's balance. So a change of its parameters, which sends
/// nothing, costs it nothing. A payment's message leaves in mode 3, whose
/// forwarding the multisig pays apart from the amount; a jetton's carries
/// TON for the jetton wallets' work, whose rest comes back.
fn order_fee(chain: Chain, order: &TonOrder) -> Result<u128, SpectraBridgeError> {
    match order {
        TonOrder::Transfer(transfer) => WalletService::ton_network_fee(
            chain,
            &raw(&transfer.destination),
            transfer.comment.as_deref(),
        ),
        TonOrder::Jetton(transfer) => {
            Ok(
                WalletService::ton_network_fee(chain, &raw(&transfer.wallet), None)?
                    + u128::from(crate::send::ton::JETTON_ATTACHED_NANOTONS),
            )
        }
        TonOrder::Parameters(_) => Ok(0),
    }
}

/// What the next signature attaches from its signer's own wallet, whose
/// network fee comes on top: a proposal until the order has its number, an
/// approval after.
pub(super) fn attached(session: &TonSession) -> u64 {
    match session.seqno {
        None => NEW_ORDER_NANOTONS,
        Some(_) => APPROVE_NANOTONS,
    }
}

/// The most the network takes from a signer's wallet to carry `body`, beside
/// what it attaches: the registry's fee, which covers a message as small as
/// a payment's, and each cell and bit of `body`, paid for in the message the
/// wallet receives and again in the one it sends. An order writing hundreds
/// of signers costs several times a payment. A wallet that cannot pay sends
/// nothing (mode 3) and still uses its sequence number.
fn message_fee(chain: Chain, body: &Cell) -> Result<u128, SpectraBridgeError> {
    let base = chain
        .static_fee_units()
        .ok_or_else(|| SpectraBridgeError::failure("TON fee unavailable"))?;
    let (cells, bits) = body.size();
    Ok(base + 2 * u128::from(cells * CELL_PRICE + bits * BIT_PRICE))
}

/// `session` once the message that was to execute it failed or expired: its
/// approval is to be given again, and a proposal's number is another's.
/// Whether the order still takes one is read before the next is signed.
pub(super) fn reopen(session: &mut TonSession) {
    if let Some(execution) = session.execution.take() {
        session.approvals.retain(|index| *index != execution.signer);
        if execution.proposes {
            session.seqno = None;
        }
    }
}

/// Why a session whose executing message is out takes no other.
pub(super) fn unresolved() -> crate::error::LocalizableMessage {
    crate::error::LocalizableMessage::sentence(
        "The approval that executes this order was sent and what became of it is not known yet. The order takes no other from here until it is.",
    )
}

/// What is said of a session whose executing message failed or expired.
pub(super) fn failed() -> crate::error::LocalizableMessage {
    crate::error::LocalizableMessage::sentence(
        "The approval that was to execute this order failed or expired, so it did nothing. Sign again if the order is still open.",
    )
}

/// Refuse an order `balance` does not cover with its fee. Mode 3 ignores a
/// message its sender cannot pay for: the order would be executed, and
/// spent, with nothing sent.
fn require_payable(chain: Chain, order: &TonOrder, balance: u64) -> Result<(), SpectraBridgeError> {
    let paid = match order {
        TonOrder::Transfer(transfer) => transfer.nanotons,
        TonOrder::Jetton(_) | TonOrder::Parameters(_) => 0,
    };
    if u128::from(paid) + order_fee(chain, order)? > u128::from(balance) {
        return Err(SpectraBridgeError::invalid("The multisig cannot pay this."));
    }
    Ok(())
}

/// The raw spelling of a jetton's master, which its token list entry may
/// write either way.
fn master_of(jetton: &str) -> Result<String, SpectraBridgeError> {
    Ok(raw(&account_of(jetton)?))
}

fn friendly(account: &TonAccount) -> String {
    friendly_address(account.0, &account.1, true)
}

/// `signers`, each counting one, and `threshold` as a permission's set.
fn set_of(signers: &[TonAccount], threshold: u8) -> SignerSet {
    SignerSet {
        signers: signers.iter().map(|signer| (friendly(signer), 1)).collect(),
        threshold: u64::from(threshold),
    }
}

/// The parameters that make `set` the signers of `multisig`, which has
/// `held` with `threshold` and `proposers`: its signers that stay keep their
/// order, the new ones follow in theirs, and its proposers stay.
fn parameters_of(
    multisig: &TonAccount,
    held: &[TonAccount],
    threshold: u8,
    proposers: &[TonAccount],
    set: &SignerSet,
) -> Result<TonParameters, SpectraBridgeError> {
    let named = set
        .signers
        .iter()
        .map(|(signer, _)| account_of(signer))
        .collect::<Result<Vec<_>, _>>()?;
    if named.contains(multisig) {
        return Err(SpectraBridgeError::invalid(
            "The multisig cannot be one of its own signers: no one holds a key to it.",
        ));
    }
    let kept = held.iter().filter(|signer| named.contains(signer));
    let added = named.iter().filter(|signer| !held.contains(signer));
    let changed = TonParameters {
        threshold: u8::try_from(set.threshold)
            .map_err(|_| SpectraBridgeError::failure("TON threshold out of range"))?,
        signers: kept.chain(added).copied().collect(),
        proposers: proposers.to_vec(),
    };
    if changed.signers == held && changed.threshold == threshold {
        return Err(SpectraBridgeError::invalid(
            "The account already has these signers and this threshold.",
        ));
    }
    Ok(changed)
}

/// What `parameters` make of the multisig's signers, as its signers review
/// it; refused unless [`parameters_of`] gives them for the signers they name.
fn reviewed_change(
    chain: Chain,
    multisig: &TonAccount,
    session: &TonSession,
    parameters: &TonParameters,
) -> Result<MultisigPolicyChange, SpectraBridgeError> {
    let unread = || {
        SpectraBridgeError::invalid(
            "The change of signers is not as Spectra writes one for the account's signers now.",
        )
    };
    let rules = MultisigScheme::TonMultisig
        .signer_rules()
        .ok_or_else(unread)?;
    let after = set_of(&parameters.signers, parameters.threshold);
    let asked = MultisigSignerChange {
        permission: None,
        signers: after
            .signers
            .iter()
            .map(|(signer, weight)| MultisigSignerWeight {
                signer: signer.clone(),
                weight: *weight,
            })
            .collect(),
        threshold: after.threshold,
        high_threshold: None,
        expires_in_secs: None,
    };
    let set = signer_change::checked(chain, &rules, &asked)?.ok_or_else(unread)?;
    let held = session
        .signers
        .iter()
        .map(|signer| account_of(signer))
        .collect::<Result<Vec<_>, _>>()?;
    let expected = parameters_of(
        multisig,
        &held,
        session.threshold,
        &parameters.proposers,
        &set,
    )?;
    if expected != *parameters {
        return Err(unread());
    }
    let mut warnings: Vec<LocalizableMessage> = parameters
        .proposers
        .iter()
        .map(|proposer| {
            LocalizableMessage::new(
                "%@ stays a proposer: it can still put orders to the signers.",
                [friendly(proposer)],
            )
        })
        .collect();
    if parameters.signers != held || parameters.threshold > session.threshold {
        warnings.push(
            "Orders already proposed can no longer be executed after this change: propose again any that is still wanted."
                .into(),
        );
    }
    Ok(MultisigPolicyChange {
        permissions: vec![MultisigPermissionChange::between(
            MULTISIG.to_string(),
            Some(&set_of(&held, session.threshold)),
            Some(&after),
        )],
        warnings,
    })
}

/// How long an order asked for may gather approvals.
fn lifetime(asked: Option<u64>) -> Result<u64, SpectraBridgeError> {
    let lifetime = asked.unwrap_or(DEFAULT_LIFETIME_SECS);
    if !(600..=MAX_LIFETIME_SECS).contains(&lifetime) {
        return Err(SpectraBridgeError::invalid(
            "An order gathers approvals for ten minutes to a year.",
        ));
    }
    Ok(lifetime)
}

/// Refuse a multisig whose orders take any number: its next is not known.
fn require_numbered(data: &MultisigData) -> Result<(), SpectraBridgeError> {
    if data.allow_arbitrary_seqno {
        return Err(SpectraBridgeError::invalid(
            "This multisig takes orders under any number; Spectra proposes none for it.",
        ));
    }
    Ok(())
}

/// A session of `order`, not proposed yet, under the multisig's signers as
/// `data` has them.
fn built(
    order: &TonOrder,
    jetton: Option<String>,
    data: &MultisigData,
    lifetime: u64,
) -> Result<SessionBody, SpectraBridgeError> {
    Ok(SessionBody::Ton(TonSession {
        order: STANDARD.encode(order.order()?.to_boc()?),
        jetton,
        expiration: crate::store::now_unix() as u64 + lifetime,
        seqno: None,
        signers: data.signers.iter().map(raw).collect(),
        threshold: data.threshold,
        approvals: Vec::new(),
        execution: None,
    }))
}

/// The refusal of an order paying from a jetton wallet that is not proven to
/// be the multisig's, of the jetton it says.
fn unproven() -> SpectraBridgeError {
    SpectraBridgeError::invalid(
        "The order pays from a jetton wallet that is not the multisig's, so what it pays is not known.",
    )
}

pub(super) fn review(
    wallet: &WalletState,
    session: &TonSession,
) -> Result<SessionReview, SpectraBridgeError> {
    let multisig = multisig_account(wallet)?;
    let order = order_cell(&session.order)?;
    let action = TonOrder::decode(&order)?;
    let signers = members(&session.signers, &session.approvals)?;
    let approved = signers.iter().filter(|signer| signer.signed).count() as u64;
    let fee = order_fee(wallet.chain_id, &action)?;
    let (outputs, change) = match action {
        TonOrder::Transfer(transfer) => {
            let output = MultisigOutput {
                address: friendly_address(
                    transfer.destination.0,
                    &transfer.destination.1,
                    transfer.bounce,
                ),
                value: transfer.nanotons.to_string(),
                is_change: false,
                data: None,
                asset: None,
                memo: transfer.comment,
                ..Default::default()
            };
            (vec![output], None)
        }
        TonOrder::Jetton(transfer) => {
            if transfer.response != multisig {
                return Err(SpectraBridgeError::invalid(
                    "The order returns what its jetton transfer does not spend to another account.",
                ));
            }
            let jetton = session.jetton.clone().ok_or_else(unproven)?;
            let output = MultisigOutput {
                // A jetton goes to the account, however its address bounces.
                address: friendly_address(transfer.recipient.0, &transfer.recipient.1, false),
                value: transfer.amount.to_string(),
                is_change: false,
                data: None,
                asset: Some(jetton),
                memo: transfer.comment,
                ..Default::default()
            };
            (vec![output], None)
        }
        TonOrder::Parameters(parameters) => {
            let change = reviewed_change(wallet.chain_id, &multisig, session, &parameters)?;
            (Vec::new(), Some(change))
        }
    };
    Ok(SessionReview {
        change,
        transaction_id: match session.seqno {
            Some(seqno) => {
                let address = ton::order_address(&multisig, seqno)?;
                friendly_address(address.0, &address.1, true)
            }
            None => hex::encode(order.hash_depth().0),
        },
        digest: digest(&order, session.expiration),
        threshold: u64::from(session.threshold),
        signers,
        inputs: Vec::new(),
        outputs,
        fee: fee.to_string(),
        sequence: session.seqno.map(|seqno| seqno.to_string()),
        expires_at: Some(session.expiration),
        expires_at_height: None,
        complete: approved >= u64::from(session.threshold),
        data: serde_json::to_string(&Shared {
            order: session.order.clone(),
            expiration: session.expiration,
            seqno: session.seqno,
        })?,
    })
}

/// Proposals and approvals are messages: there is no finished transaction
/// to hand over or submit.
pub(super) fn refuse_submission() -> SpectraBridgeError {
    SpectraBridgeError::invalid(
        "Each signer's approval goes to the network as it signs; the one that meets the threshold executes the order.",
    )
}

impl WalletService {
    fn ton_client(&self, endpoints: Arc<Vec<String>>) -> ToncenterV2Client {
        ToncenterV2Client::new(endpoints)
    }

    async fn ton_state(
        &self,
        chain: Chain,
        account: &TonAccount,
    ) -> Result<crate::api::toncenter_v2::TonAccountState, SpectraBridgeError> {
        Ok(self
            .ton_client(
                self.endpoints_for(chain, &[EndpointCapability::Verification])
                    .await?,
            )
            .fetch_account_state(&raw(account))
            .await?)
    }

    /// The multisig's data and balance, refused unless its code is the v2
    /// multisig's.
    async fn ton_multisig(
        &self,
        wallet: &WalletState,
    ) -> Result<(MultisigData, u64), SpectraBridgeError> {
        let state = self
            .ton_state(wallet.chain_id, &multisig_account(wallet)?)
            .await?;
        let code = (state.state == "active")
            .then(|| cell_from_boc(&state.code).ok())
            .flatten();
        if code.is_none_or(|code| hex::encode(code.hash_depth().0) != ton::MULTISIG_CODE_HASH) {
            return Err(SpectraBridgeError::invalid(
                "This wallet is not a TON multisig (v2) contract.",
            ));
        }
        Ok((
            MultisigData::parse(&cell_from_boc(&state.data)?)?,
            state.nanotons,
        ))
    }

    /// The multisig's order `seqno` as the network holds it, `None` until
    /// the multisig deploys it.
    async fn ton_order(
        &self,
        wallet: &WalletState,
        seqno: u64,
    ) -> Result<Option<OrderState>, SpectraBridgeError> {
        let multisig = multisig_account(wallet)?;
        let state = self
            .ton_state(wallet.chain_id, &ton::order_address(&multisig, seqno)?)
            .await?;
        if state.state != "active" {
            return Ok(None);
        }
        Ok(OrderState::parse(
            &cell_from_boc(&state.data)?,
            &multisig,
            seqno,
        )?)
    }

    pub(super) async fn ton_account(
        &self,
        wallet: &WalletState,
    ) -> Result<MultisigAccount, SpectraBridgeError> {
        let (data, _) = self.ton_multisig(wallet).await?;
        let signers: Vec<String> = data.signers.iter().map(raw).collect();
        let mut warnings = Vec::new();
        if !data.proposers.is_empty() {
            warnings.push(
                "Proposers can put orders to the signers; only the signers' approvals execute one."
                    .into(),
            );
        }
        if data.allow_arbitrary_seqno {
            warnings.push(
                "This multisig takes orders under any number; Spectra proposes none for it.".into(),
            );
        }
        Ok(MultisigAccount {
            wallet_id: wallet.id.clone(),
            chain: wallet.chain_id,
            scheme: MultisigScheme::TonMultisig,
            address: wallet
                .address_on(wallet.chain_id)
                .unwrap_or_default()
                .to_string(),
            permissions: vec![MultisigPermission {
                name: MULTISIG.into(),
                threshold: u64::from(data.threshold),
                signers: members(&signers, &[])?,
                covers: Vec::new(),
            }],
            warnings,
            submission: MultisigScheme::TonMultisig.submission(),
            pays_tokens: MultisigScheme::TonMultisig.pays_tokens(),
            signer_rules: MultisigScheme::TonMultisig.signer_rules(),
            signer_sets: Vec::new(),
            signer_wallet_ids: Vec::new(),
        })
    }

    /// The wallet `jetton`'s master keeps for the multisig, by the master's
    /// own `get_wallet_address`, refused unless that wallet names the same
    /// owner and master and holds `amount`: what a single-key send reads of
    /// its sender's.
    async fn ton_jetton_wallet(
        &self,
        wallet: &WalletState,
        jetton: &str,
        amount: u128,
    ) -> Result<TonAccount, SpectraBridgeError> {
        let client = self.ton_client(
            self.endpoints_for(wallet.chain_id, &[EndpointCapability::Verification])
                .await?,
        );
        let master = master_of(jetton)?;
        let owner = raw(&multisig_account(wallet)?);
        let address = client.fetch_jetton_wallet_address(&master, &owner).await?;
        let held = client.fetch_jetton_wallet_data(&address).await?;
        if held.owner != owner || held.jetton != master {
            return Err(SpectraBridgeError::invalid(
                "Jetton source wallet owner or master mismatch",
            ));
        }
        if held.balance < amount {
            return Err(SpectraBridgeError::failure("Insufficient jetton balance"));
        }
        account_of(&address)
    }

    /// The jetton an order another signer wrote pays, as the wallet's token
    /// list writes its master: the one the jetton wallet it names says it is
    /// of, once that jetton is tracked and its master says the same.
    async fn ton_jetton_paid(
        &self,
        wallet: &WalletState,
        transfer: &TonJettonOrder,
    ) -> Result<String, SpectraBridgeError> {
        let chain = wallet.chain_id;
        let named = self
            .ton_client(
                self.endpoints_for(chain, &[EndpointCapability::Verification])
                    .await?,
            )
            .fetch_jetton_wallet_data(&raw(&transfer.wallet))
            .await?
            .jetton;
        let jetton = {
            let state = self.wallet_state.read().await;
            crate::store::token_preferences::tracked_token(&state, chain, &named)
                .map(|entry| entry.token.contract.clone())
                .ok_or_else(|| {
                    SpectraBridgeError::refused(
                        "%@ on %@ is not a token this wallet tracks",
                        [named.as_str(), chain.chain_display_name()],
                    )
                })?
        };
        if self.ton_jetton_wallet(wallet, &jetton, 0).await? != transfer.wallet {
            return Err(unproven());
        }
        Ok(jetton)
    }

    /// Refuse an order the multisig, as `data` and `balance` have it now,
    /// would turn away or not carry out as reviewed: one under other signers
    /// or a threshold the multisig has raised, one paying from a jetton
    /// wallet not proven its own, one writing other proposers than it has;
    /// and, where this approval `executes` it, one it cannot pay.
    async fn ton_applicable(
        &self,
        wallet: &WalletState,
        session: &TonSession,
        action: &TonOrder,
        multisig: (&MultisigData, u64),
        executes: bool,
    ) -> Result<(), SpectraBridgeError> {
        let (data, balance) = multisig;
        if data
            .signers
            .iter()
            .map(raw)
            .ne(session.signers.iter().cloned())
            || data.threshold > session.threshold
        {
            return Err(SpectraBridgeError::invalid(
                "The multisig's signers changed since the order was built; build it again.",
            ));
        }
        match action {
            TonOrder::Transfer(_) => {}
            TonOrder::Jetton(transfer) => {
                let jetton = session.jetton.as_deref().ok_or_else(unproven)?;
                let amount = if executes { transfer.amount } else { 0 };
                if self.ton_jetton_wallet(wallet, jetton, amount).await? != transfer.wallet {
                    return Err(unproven());
                }
            }
            TonOrder::Parameters(parameters) => {
                if parameters.proposers != data.proposers {
                    return Err(SpectraBridgeError::invalid(
                        "The multisig's proposers changed since the order was built; build it again.",
                    ));
                }
            }
        }
        if executes {
            require_payable(wallet.chain_id, action, balance)?;
        }
        Ok(())
    }

    /// An order paying TON, or the jetton `spend` names, one of the wallet's
    /// token list, from the multisig under its current signers.
    pub(super) async fn create_ton(
        &self,
        wallet: &WalletState,
        spend: &MultisigSpend,
    ) -> Result<SessionBody, SpectraBridgeError> {
        let chain = wallet.chain_id;
        let to = spend.to_address.trim();
        let destination = parse_ton_address(to)
            .and_then(|address| address.for_network(chain.is_testnet()))
            .map_err(|_| {
                SpectraBridgeError::refused(
                    "Not an address on %@: %@",
                    [chain.chain_display_name(), to],
                )
            })?;
        let token = self.spend_token(wallet, spend).await?;
        let decimals = match &token {
            Some(token) => token.decimals,
            None => u32::from(chain.native_decimals()),
        };
        let units = crate::amount::decimal::to_units(spend.amount.trim(), decimals)
            .filter(|units| *units > 0)
            .ok_or_else(|| SpectraBridgeError::invalid("Invalid amount"))?;
        let lifetime = lifetime(spend.expires_in_secs)?;
        let comment = crate::send::payment_memo::PaymentMemo::ton_comment(spend.memo.as_ref())?
            .map(str::to_string);
        let (data, balance) = self.ton_multisig(wallet).await?;
        require_numbered(&data)?;
        let to = (destination.workchain, destination.account_id);
        let (order, jetton) = match token {
            None => {
                let transfer = TonTransferOrder {
                    destination: to,
                    bounce: destination.bounceable,
                    nanotons: u64::try_from(units)
                        .map_err(|_| SpectraBridgeError::invalid("Invalid amount"))?,
                    comment,
                };
                (TonOrder::Transfer(transfer), None)
            }
            Some(token) => {
                let transfer = TonJettonOrder {
                    wallet: self
                        .ton_jetton_wallet(wallet, &token.contract, units)
                        .await?,
                    recipient: to,
                    response: multisig_account(wallet)?,
                    amount: units,
                    comment,
                };
                (TonOrder::Jetton(transfer), Some(token.contract))
            }
        };
        require_payable(chain, &order, balance)?;
        built(&order, jetton, &data, lifetime)
    }

    /// An order giving the multisig the signers of `set` and its threshold.
    /// Its proposers stay.
    pub(super) async fn create_ton_change(
        &self,
        wallet: &WalletState,
        change: &MultisigSignerChange,
        set: Option<SignerSet>,
    ) -> Result<SessionBody, SpectraBridgeError> {
        if let Some(name) = change.permission.as_deref()
            && name != MULTISIG
        {
            return Err(SpectraBridgeError::refused(
                "The account has no permission named %@ to change.",
                [name],
            ));
        }
        let set = set
            .ok_or_else(|| SpectraBridgeError::invalid("The account needs at least one signer."))?;
        let lifetime = lifetime(change.expires_in_secs)?;
        let (data, _) = self.ton_multisig(wallet).await?;
        require_numbered(&data)?;
        let parameters = parameters_of(
            &multisig_account(wallet)?,
            &data.signers,
            data.threshold,
            &data.proposers,
            &set,
        )?;
        built(&TonOrder::Parameters(parameters), None, &data, lifetime)
    }

    /// The session as the network shows it now: the order's own signers
    /// and approvals once deployed, else the multisig's signers.
    async fn ton_refreshed(
        &self,
        wallet: &WalletState,
        session: &TonSession,
    ) -> Result<(TonSession, Option<OrderState>), SpectraBridgeError> {
        let order = order_cell(&session.order)?;
        let mut refreshed = session.clone();
        let state = match session.seqno {
            Some(seqno) => self.ton_order(wallet, seqno).await?,
            None => None,
        };
        match &state {
            Some(state) => {
                if state.order.hash_depth().0 != order.hash_depth().0
                    || state.expiration != session.expiration
                {
                    return Err(SpectraBridgeError::invalid(
                        "The order under this number is another one; build it again.",
                    ));
                }
                refreshed.signers = state.signers.iter().map(raw).collect();
                refreshed.threshold = state.threshold;
                refreshed.approvals = state.approvals.clone();
            }
            // One read from another signer has none until the network says.
            None if session.seqno.is_none() || session.signers.is_empty() => {
                let (data, _) = self.ton_multisig(wallet).await?;
                refreshed.signers = data.signers.iter().map(raw).collect();
                refreshed.threshold = data.threshold;
            }
            None => {}
        }
        Ok((refreshed, state))
    }

    /// An order another signer sent: refused unless it is a payment or a
    /// change of signers as Spectra writes one, what it does is proven
    /// ([`Self::ton_jetton_paid`]) and the multisig as it is now would carry
    /// it out, and, once proposed, it is the one the network holds under its
    /// number. An order an open session holds joins it.
    pub(super) async fn import_ton(
        &self,
        wallet: &WalletState,
        open: Vec<StoredSession>,
        data: &str,
    ) -> Result<StoredSession, SpectraBridgeError> {
        let shared: Shared = serde_json::from_str(data)
            .map_err(|_| SpectraBridgeError::invalid("Not a TON multisig order."))?;
        let order = order_cell(&shared.order)?;
        let action = TonOrder::decode(&order)?;
        let jetton = match &action {
            TonOrder::Jetton(transfer) => Some(self.ton_jetton_paid(wallet, transfer).await?),
            TonOrder::Transfer(_) | TonOrder::Parameters(_) => None,
        };
        let incoming = TonSession {
            order: STANDARD.encode(order.to_boc()?),
            jetton,
            expiration: shared.expiration,
            seqno: shared.seqno,
            signers: Vec::new(),
            threshold: 0,
            approvals: Vec::new(),
            execution: None,
        };
        let (incoming, state) = self.ton_refreshed(wallet, &incoming).await?;
        let executed = state.as_ref().is_some_and(|state| state.sent_for_execution);
        if matches!(action, TonOrder::Parameters(_)) && !executed {
            // What a change is from has to be what the multisig has.
            let (data, balance) = self.ton_multisig(wallet).await?;
            self.ton_applicable(wallet, &incoming, &action, (&data, balance), false)
                .await?;
        }
        review(wallet, &incoming)?;
        for mut stored in open {
            let SessionBody::Ton(held) = &stored.body else {
                continue;
            };
            if order_cell(&held.order)?.hash_depth().0 != order.hash_depth().0
                || held.expiration != incoming.expiration
                || (held.seqno.is_some()
                    && incoming.seqno.is_some()
                    && held.seqno != incoming.seqno)
            {
                continue;
            }
            let mut merged = incoming.clone();
            merged.seqno = incoming.seqno.or(held.seqno);
            merged.execution = held.execution.clone();
            // Approvals sent from here may not have reached the order yet.
            if state.is_none() {
                for index in &held.approvals {
                    if !merged.approvals.contains(index) {
                        merged.approvals.push(*index);
                    }
                }
            }
            stored.body = SessionBody::Ton(merged);
            return Ok(stored);
        }
        Ok(StoredSession::new(wallet, SessionBody::Ton(incoming)))
    }

    /// Propose the order, or approve it once proposed, as
    /// `signer_wallet_id`, a TON wallet at one of the signers' addresses,
    /// which attaches what the contract spends on it.
    pub(super) async fn sign_ton(
        &self,
        wallet: &WalletState,
        stored: &mut StoredSession,
        signer_wallet_id: Option<String>,
        password: Option<zeroize::Zeroizing<String>>,
    ) -> Result<(), SpectraBridgeError> {
        let SessionBody::Ton(session) = &stored.body else {
            return Err(SpectraBridgeError::failure("not a TON session"));
        };
        let chain = wallet.chain_id;
        let signer_wallet_id = signer_wallet_id
            .ok_or_else(|| SpectraBridgeError::invalid("Name the wallet that signs."))?;
        let signer = self.stored_wallet(&signer_wallet_id).await?;
        let multisig = multisig_account(wallet)?;
        let order = order_cell(&session.order)?;
        let action = TonOrder::decode(&order)?;
        let (mut refreshed, state) = self.ton_refreshed(wallet, session).await?;
        let sender = signer
            .address_on(chain)
            .filter(|_| signer.chain_id == chain && !signer.is_watch_only())
            .ok_or_else(|| {
                SpectraBridgeError::refused(
                    "%@ is not one of the multisig's signers.",
                    [signer.name.as_str()],
                )
            })?
            .to_string();
        let index = refreshed
            .signers
            .iter()
            .position(|signer| account_of(signer).ok() == account_of(&sender).ok())
            .ok_or_else(|| {
                SpectraBridgeError::refused(
                    "%@ is not one of the multisig's signers.",
                    [signer.name.as_str()],
                )
            })? as u8;
        let now = crate::store::now_unix() as u64;
        if session.expiration <= now + 60 {
            return Err(SpectraBridgeError::invalid("The order expired."));
        }
        let attached = attached(session);
        let (target, body, seqno) = match (session.seqno, &state) {
            (None, _) => {
                let (data, balance) = self.ton_multisig(wallet).await?;
                require_numbered(&data)?;
                if refreshed.signers != session.signers || refreshed.threshold != session.threshold
                {
                    return Err(SpectraBridgeError::invalid(
                        "The multisig's signers changed since the order was built; build it again.",
                    ));
                }
                self.ton_applicable(
                    wallet,
                    &refreshed,
                    &action,
                    (&data, balance),
                    refreshed.threshold == 1,
                )
                .await?;
                let seqno = data.next_order_seqno;
                (
                    multisig,
                    ton::new_order(seqno, seqno, index, session.expiration, order.clone())?,
                    seqno,
                )
            }
            (Some(_), None) => {
                return Err(SpectraBridgeError::invalid(
                    "The order is not on the network yet; sign again once its proposal is processed.",
                ));
            }
            (Some(seqno), Some(state)) => {
                if state.sent_for_execution {
                    return Err(SpectraBridgeError::invalid(
                        "The order was already executed.",
                    ));
                }
                if state.approvals.contains(&index) {
                    return Err(SpectraBridgeError::invalid(
                        "This signer already approved the order.",
                    ));
                }
                let (data, balance) = self.ton_multisig(wallet).await?;
                self.ton_applicable(
                    wallet,
                    &refreshed,
                    &action,
                    (&data, balance),
                    state.approvals.len() + 1 >= usize::from(state.threshold),
                )
                .await?;
                (
                    ton::order_address(&multisig, seqno)?,
                    ton::approve(seqno, index)?,
                    seqno,
                )
            }
        };
        let client = self.ton_client(
            self.endpoints_for(chain, &[EndpointCapability::Verification])
                .await?,
        );
        let fee = message_fee(chain, &body)?;
        if u128::from(client.fetch_balance(&sender).await?.nanotons) < u128::from(attached) + fee {
            return Err(SpectraBridgeError::refused(
                "%@ cannot pay what its approval attaches and its fee.",
                [signer.name.as_str()],
            ));
        }
        let identity = self
            .resolve_send_identity(
                chain,
                &signer_wallet_id,
                password.as_deref().map(String::as_str),
            )
            .await?;
        let key = identity.private_key_array::<32>()?;
        let public =
            crate::send::keys::Ed25519Seed::from_hex(&identity.private_key_hex)?.public_key();
        let wallet_signer = crate::send::ton::TonSigner::for_sender(chain, &sender, &key, &public)?;
        let wallet_seqno = client.fetch_seqno(&sender).await?;
        let valid_until = u32::try_from(now + 60)
            .map_err(|_| SpectraBridgeError::failure("TON expiry overflow"))?;
        let raw = crate::send::ton::build_transfer_with_body(
            &wallet_signer,
            crate::derivation::ton::TonAddress {
                workchain: target.0,
                account_id: target.1,
                bounceable: true,
                test_only: false,
            },
            attached,
            wallet_seqno,
            Some(body),
            valid_until,
            3,
        )?;
        let payload = STANDARD.encode(&raw);
        let executes = refreshed.approvals.len() + 1 >= usize::from(refreshed.threshold);
        let proposes = session.seqno.is_none();
        refreshed.seqno = Some(seqno);
        if !refreshed.approvals.contains(&index) {
            refreshed.approvals.push(index);
        }
        if !executes {
            self.ton_client(
                self.endpoints_for(chain, &[EndpointCapability::Broadcast])
                    .await?,
            )
            .send_boc(&payload)
            .await?;
            stored.body = SessionBody::Ton(refreshed);
            return Ok(());
        }
        let message = STANDARD.encode(crate::derivation::ton::boc_root_hash(&raw)?);
        refreshed.execution = Some(Execution {
            message: message.clone(),
            sender,
            wallet_seqno,
            valid_until,
            signer: index,
            proposes,
        });
        // It spends from the account, so the session and its record hold it
        // before it is sent: one no node answered may run.
        self.require_broadcast_server(chain).await?;
        stored.body = SessionBody::Ton(refreshed);
        stored.failed = false;
        let submitted = self.multisig_view(wallet, stored).await?;
        self.multisig_save(stored).await?;
        stored.submitted_txid = Some(
            self.submit_recorded(wallet, &submitted, SignedPayload::Base64(payload), message)
                .await?,
        );
        Ok(())
    }

    /// Whether the message `hash`, which was to execute the session's order,
    /// can no longer run ([`Self::ton_expired`]).
    pub(super) async fn ton_session_unlanded(
        &self,
        wallet: &WalletState,
        session: &TonSession,
        hash: &str,
    ) -> Result<UnlandedSend, SpectraBridgeError> {
        match &session.execution {
            Some(execution) if execution.message == hash => {
                self.ton_expired(
                    wallet.chain_id,
                    &execution.sender,
                    execution.wallet_seqno,
                    execution.valid_until,
                )
                .await
            }
            _ => Ok(UnlandedSend::Open),
        }
    }

    /// What the message `hash`, which executes the session `id`'s order, has
    /// to do on the network: `None` where `id` is no session's.
    pub(in crate::service) async fn ton_session_execution(
        &self,
        id: &str,
        hash: &str,
    ) -> Result<Option<TonTransferExpectation>, SpectraBridgeError> {
        if self.multisig_row_at(id).await?.is_none() {
            return Ok(None);
        }
        let stored = self.multisig_load(id).await?;
        let wallet = self.stored_wallet(&stored.wallet_id).await?;
        let SessionBody::Ton(session) = &stored.body else {
            return Err(SpectraBridgeError::failure("not a TON session"));
        };
        let (Some(execution), Some(seqno)) = (
            session
                .execution
                .as_ref()
                .filter(|execution| execution.message == hash),
            session.seqno,
        ) else {
            return Err(SpectraBridgeError::failure(
                "TON status: the session sent another message",
            ));
        };
        let multisig = multisig_account(&wallet)?;
        // The wallet's message reaches the order, through the multisig where
        // it proposes it, and the order has the multisig act: send the
        // payment, or take its new parameters.
        let mut via = vec![raw(&ton::order_address(&multisig, seqno)?), raw(&multisig)];
        if execution.proposes {
            via.insert(0, raw(&multisig));
        }
        let (recipient, amount, jetton) = match TonOrder::decode(&order_cell(&session.order)?)? {
            TonOrder::Transfer(transfer) => {
                (transfer.destination, u128::from(transfer.nanotons), None)
            }
            TonOrder::Jetton(transfer) => {
                let jetton = TonJettonExpectation {
                    master: master_of(session.jetton.as_deref().ok_or_else(unproven)?)?,
                    source_wallet: raw(&transfer.wallet),
                    query_id: ton::JETTON_QUERY_ID,
                };
                (transfer.recipient, transfer.amount, Some(jetton))
            }
            // Nothing is paid: the multisig's own run settles it.
            TonOrder::Parameters(_) => (multisig, 0, None),
        };
        Ok(Some(TonTransferExpectation {
            owner: raw(&account_of(&execution.sender)?),
            via,
            recipient: raw(&recipient),
            amount,
            jetton,
        }))
    }
}

#[cfg(test)]
#[path = "../tests/multisig_ton.rs"]
mod tests;
