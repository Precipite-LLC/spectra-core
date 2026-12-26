//! CIP-95 for a Cardano wallet's dapps: the extension a page asks for when
//! it connects, the DRep key and stake keys it then reads, and the review of
//! the votes, proposals and DRep certificates it asks the wallet to sign.
//!
//! The extension is part of the user's approval and is stored with the
//! connection. A page that was not given it reads none of these keys, and a
//! transaction of its that governs is refused.

use super::*;
use crate::derivation::cardano::{CardanoAccountKey, verification_key_hash};
use crate::send::cardano::CardanoDrep;
use crate::send::cardano_dapp::{
    Anchor, DappProposal, DrepAction, GovernanceAction, GovernanceActionId, VoteChoice,
    committee_member_id,
};

/// The one CIP-30 extension core has.
pub(super) const CIP95: u32 = 95;

/// The namespace the provider puts before the extension's own methods.
pub(super) const NAMESPACE: &str = "cip95.";

/// The extension's `signData`, which takes a DRep id as well as an address.
pub(super) const SIGN_DATA: &str = "cip95.signData";

/// One thing a transaction does in Cardano's governance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Enum)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum DappGovernanceItem {
    Vote {
        vote: DappVoteReview,
    },
    Proposal {
        proposal: DappProposalReview,
    },
    Drep {
        change: DappDrepChange,
    },
    /// Gives `amount` ADA to the Cardano treasury.
    Donation {
        amount: String,
    },
    /// Says the treasury holds `amount` ADA, which its scripts can read; the
    /// network refuses the transaction where that is not so.
    TreasuryValue {
        amount: String,
    },
}

/// Where a vote, a proposal or a DRep says more. The page wrote the URL, and
/// core reads nothing from it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct DappAnchor {
    pub url: String,
    /// The hash of what is there, hex.
    pub hash: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, uniffi::Enum)]
#[serde(rename_all = "camelCase")]
pub enum DappVoteChoice {
    Yes,
    No,
    Abstain,
}

/// A vote a transaction casts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct DappVoteReview {
    /// The DRep that votes, by its CIP-129 id.
    pub drep: String,
    /// Whether that is this wallet's DRep key. Another's vote needs that
    /// DRep's own signature.
    pub own: bool,
    /// The governance action voted on, `gov_action1…` (CIP-129).
    pub action: String,
    pub choice: DappVoteChoice,
    pub anchor: Option<DappAnchor>,
}

/// A governance action a transaction proposes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct DappProposalReview {
    pub action: DappProposalKind,
    /// The ADA it locks until the action is enacted, dropped or expires.
    pub deposit: String,
    /// The reward address the deposit then goes to.
    pub return_address: String,
    /// Whether that is this wallet's. Where it is not, the deposit does not
    /// come back to this wallet.
    pub returns_here: bool,
    pub anchor: DappAnchor,
}

/// What a proposal asks for. `previous` is the last enacted action of its
/// kind, which it follows; `guardrails` the hash of the script that checks
/// it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Enum)]
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    tag = "kind"
)]
pub enum DappProposalKind {
    ParameterChange {
        previous: Option<String>,
        parameters: Vec<DappParameterChange>,
        guardrails: Option<String>,
    },
    HardFork {
        previous: Option<String>,
        major: u64,
        minor: u64,
    },
    TreasuryWithdrawals {
        withdrawals: Vec<DappTreasuryWithdrawal>,
        guardrails: Option<String>,
    },
    NoConfidence {
        previous: Option<String>,
    },
    UpdateCommittee {
        previous: Option<String>,
        /// Members removed, by their CIP-129 ids.
        removed: Vec<String>,
        added: Vec<DappCommitteeMember>,
        /// The share of the committee that must agree, `n/d`.
        threshold: String,
    },
    NewConstitution {
        previous: Option<String>,
        constitution: DappAnchor,
        guardrails: Option<String>,
    },
    /// Asks for nothing the ledger enacts.
    Info,
}

/// A protocol parameter's new value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct DappParameterChange {
    /// The parameter's name in the ledger, `govActionDeposit`.
    pub name: String,
    /// The value as the proposal states it, lovelace where it is an amount.
    pub value: String,
}

/// ADA a proposal pays out of the treasury.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct DappTreasuryWithdrawal {
    pub address: String,
    pub amount: String,
}

/// A member a proposal adds to the constitutional committee.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct DappCommitteeMember {
    /// Its cold credential's CIP-129 id, `cc_cold1…`.
    pub id: String,
    /// The last epoch of its term.
    pub until_epoch: u64,
}

/// What a transaction does to a DRep.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct DappDrepChange {
    /// The DRep, by its CIP-129 id.
    pub drep: String,
    /// Whether it is this wallet's DRep key.
    pub own: bool,
    pub action: DappDrepAction,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Enum)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum DappDrepAction {
    /// Registers it, paying `deposit` ADA.
    Register {
        deposit: String,
        anchor: Option<DappAnchor>,
    },
    /// Retires it, returning `refund` ADA of deposit.
    Deregister { refund: String },
    /// Replaces its anchor; `None` leaves it with none.
    Update { anchor: Option<DappAnchor> },
}

/// Which of the wallet's keys signs a page's data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, uniffi::Enum)]
#[serde(rename_all = "camelCase")]
pub enum DappDataSigner {
    /// The payment key of the address named.
    Payment,
    /// The stake key: the address is the reward address.
    Stake,
    /// The DRep key.
    Drep,
}

/// A phrase wallet's DRep key (CIP-105), and the ids others name it by.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct CardanoDrepKey {
    /// `m/1852'/1815'/account'/3/0`.
    pub path: String,
    /// Hex.
    pub public_key: String,
    /// Its CIP-129 id, `drep1…`.
    pub drep_id: String,
    /// Its CIP-105 id, `drep_vkh1…`, which some tools still name it by.
    pub cip105_id: String,
}

/// Whether `options`, what a page passes `enable`, asks for the extension:
/// `{extensions: [{cip: 95}]}`. One core does not have is left out of the
/// answer rather than refused, as CIP-30 has it.
pub(super) fn asked(options: Option<&Value>) -> bool {
    options
        .and_then(|options| options.get("extensions"))
        .and_then(Value::as_array)
        .is_some_and(|extensions| {
            extensions
                .iter()
                .any(|extension| extension.get("cip") == Some(&json!(CIP95)))
        })
}

/// The extensions a page was given, as CIP-30 lists them.
pub(super) fn extensions(given: bool) -> Value {
    if given {
        json!([{"cip": CIP95}])
    } else {
        json!([])
    }
}

/// The refusal of what only the extension lets a page do.
pub(super) fn not_given() -> PageError {
    PageError::Api(
        REFUSED,
        "This page did not ask for CIP-95 when it connected, which governance needs.".into(),
    )
}

/// The enterprise address of the DRep key whose hash is `key`, CIP-19's type
/// 6: how CIP-95 has a DRep's signature name its key.
pub(super) fn drep_address(key: [u8; 28], is_mainnet: bool) -> Vec<u8> {
    [&[0x60 | u8::from(is_mainnet)][..], &key].concat()
}

fn drep_id(drep: &Credential) -> Result<String, PageError> {
    match drep {
        Credential::Key(hash) => CardanoDrep::Key(hex::encode(hash)),
        Credential::Script(hash) => CardanoDrep::Script(hex::encode(hash)),
    }
    .id()
    .map_err(PageError::invalid)
}

fn anchor(anchor: &Anchor) -> DappAnchor {
    DappAnchor {
        url: anchor.url.clone(),
        hash: hex::encode(anchor.hash),
    }
}

/// What `transaction` does in governance, `own` the wallet's reward account.
pub(super) fn items(
    transaction: &DappTransaction,
    wallet: &DappWallet,
    own: Option<&[u8]>,
) -> Result<Vec<DappGovernanceItem>, PageError> {
    let votes = votes(transaction, wallet)?.into_iter();
    let proposals = proposals(transaction, own)?.into_iter();
    let changes = drep_changes(transaction, wallet)?.into_iter();
    Ok(votes
        .map(|vote| DappGovernanceItem::Vote { vote })
        .chain(proposals.map(|proposal| DappGovernanceItem::Proposal { proposal }))
        .chain(changes.map(|change| DappGovernanceItem::Drep { change }))
        .chain(
            transaction
                .donation
                .map(|amount| DappGovernanceItem::Donation {
                    amount: ada(amount),
                }),
        )
        .chain(
            transaction
                .treasury
                .map(|amount| DappGovernanceItem::TreasuryValue {
                    amount: ada(amount),
                }),
        )
        .collect())
}

/// The votes `transaction` casts.
fn votes(
    transaction: &DappTransaction,
    wallet: &DappWallet,
) -> Result<Vec<DappVoteReview>, PageError> {
    transaction
        .votes
        .iter()
        .map(|vote| {
            Ok(DappVoteReview {
                drep: drep_id(&vote.voter)?,
                own: wallet.is_drep(&vote.voter),
                action: vote.action.id().map_err(PageError::invalid)?,
                choice: match vote.choice {
                    VoteChoice::Yes => DappVoteChoice::Yes,
                    VoteChoice::No => DappVoteChoice::No,
                    VoteChoice::Abstain => DappVoteChoice::Abstain,
                },
                anchor: vote.anchor.as_ref().map(anchor),
            })
        })
        .collect()
}

fn proposal_kind(proposal: &DappProposal) -> Result<DappProposalKind, PageError> {
    let previous = |id: &Option<GovernanceActionId>| {
        id.as_ref()
            .map(|id| id.id().map_err(PageError::invalid))
            .transpose()
    };
    let guardrails = |hash: &Option<[u8; 28]>| hash.as_ref().map(hex::encode);
    let member = |member: &Credential| committee_member_id(member).map_err(PageError::invalid);
    Ok(match &proposal.action {
        GovernanceAction::ParameterChange {
            previous: before,
            parameters,
            guardrails: script,
        } => DappProposalKind::ParameterChange {
            previous: previous(before)?,
            parameters: parameters
                .iter()
                .map(|parameter| DappParameterChange {
                    name: parameter.name.to_string(),
                    value: parameter.value.clone(),
                })
                .collect(),
            guardrails: guardrails(script),
        },
        GovernanceAction::HardFork {
            previous: before,
            major,
            minor,
        } => DappProposalKind::HardFork {
            previous: previous(before)?,
            major: *major,
            minor: *minor,
        },
        GovernanceAction::TreasuryWithdrawals {
            withdrawals,
            guardrails: script,
        } => DappProposalKind::TreasuryWithdrawals {
            withdrawals: withdrawals
                .iter()
                .map(|(account, amount)| {
                    Ok(DappTreasuryWithdrawal {
                        address: address_text(account)?,
                        amount: ada(*amount),
                    })
                })
                .collect::<Result<_, PageError>>()?,
            guardrails: guardrails(script),
        },
        GovernanceAction::NoConfidence { previous: before } => DappProposalKind::NoConfidence {
            previous: previous(before)?,
        },
        GovernanceAction::UpdateCommittee {
            previous: before,
            removed,
            added,
            threshold,
        } => DappProposalKind::UpdateCommittee {
            previous: previous(before)?,
            removed: removed.iter().map(member).collect::<Result<_, _>>()?,
            added: added
                .iter()
                .map(|(credential, epoch)| {
                    Ok(DappCommitteeMember {
                        id: member(credential)?,
                        until_epoch: *epoch,
                    })
                })
                .collect::<Result<_, PageError>>()?,
            threshold: threshold.clone(),
        },
        GovernanceAction::NewConstitution {
            previous: before,
            constitution,
            guardrails: script,
        } => DappProposalKind::NewConstitution {
            previous: previous(before)?,
            constitution: anchor(constitution),
            guardrails: guardrails(script),
        },
        GovernanceAction::Info => DappProposalKind::Info,
    })
}

/// The actions `transaction` proposes, `own` the wallet's reward account.
fn proposals(
    transaction: &DappTransaction,
    own: Option<&[u8]>,
) -> Result<Vec<DappProposalReview>, PageError> {
    transaction
        .proposals
        .iter()
        .map(|proposal| {
            Ok(DappProposalReview {
                action: proposal_kind(proposal)?,
                deposit: ada(proposal.deposit),
                return_address: address_text(&proposal.return_account)?,
                returns_here: own == Some(proposal.return_account.as_slice()),
                anchor: anchor(&proposal.anchor),
            })
        })
        .collect()
}

/// What `transaction`'s certificates do to DReps.
fn drep_changes(
    transaction: &DappTransaction,
    wallet: &DappWallet,
) -> Result<Vec<DappDrepChange>, PageError> {
    transaction
        .drep_certificates
        .iter()
        .map(|change| {
            Ok(DappDrepChange {
                drep: drep_id(&change.drep)?,
                own: wallet.is_drep(&change.drep),
                action: match &change.action {
                    DrepAction::Register {
                        deposit,
                        anchor: about,
                    } => DappDrepAction::Register {
                        deposit: ada(*deposit),
                        anchor: about.as_ref().map(anchor),
                    },
                    DrepAction::Deregister { refund } => DappDrepAction::Deregister {
                        refund: ada(*refund),
                    },
                    DrepAction::Update { anchor: about } => DappDrepAction::Update {
                        anchor: about.as_ref().map(anchor),
                    },
                },
            })
        })
        .collect()
}

/// The CIP-129 id of the wallet's DRep key, whose hash is `key`.
pub(super) fn own_drep_id(key: Option<[u8; 28]>) -> Result<String, PageError> {
    let key =
        key.ok_or_else(|| PageError::Api(INTERNAL_ERROR, "This wallet holds no DRep key".into()))?;
    drep_id(&Credential::Key(key))
}

impl DappContext {
    /// The public key of the CIP-1852 account a phrase wallet signs with,
    /// which its DRep key and stake key follow from. `None` for a wallet of
    /// a raw key or none, which has neither.
    pub(super) fn account_key(&self) -> Result<Option<CardanoAccountKey>, SpectraBridgeError> {
        account_key(&self.wallet)
    }

    /// The hash of its DRep key.
    pub(super) fn drep_key_hash(&self) -> Result<Option<[u8; 28]>, SpectraBridgeError> {
        self.account_key()?
            .map(|account| Ok(verification_key_hash(&account.drep_public_key()?)))
            .transpose()
    }
}

fn account_key(wallet: &WalletState) -> Result<Option<CardanoAccountKey>, SpectraBridgeError> {
    match (&wallet.signing, &wallet.xpub) {
        (WalletSigning::SeedPhrase { .. }, Some(key)) => Ok(Some(CardanoAccountKey::parse(key)?)),
        _ => Ok(None),
    }
}

impl WalletService {
    /// The answer to one of the extension's own methods other than its
    /// `signData`, for a page that was given it.
    pub(super) async fn governance_answer(
        &self,
        context: &DappContext,
        request: &PageRequest,
    ) -> Result<Value, PageError> {
        let method = request
            .method
            .strip_prefix(NAMESPACE)
            .filter(|method| {
                [
                    "getPubDRepKey",
                    "getRegisteredPubStakeKeys",
                    "getUnregisteredPubStakeKeys",
                ]
                .contains(method)
            })
            .ok_or_else(|| PageError::invalid(format!("No method {}", request.method)))?;
        if !request.params.is_empty() {
            return Err(PageError::invalid(format!("{method} takes no parameter")));
        }
        let account = context.account_key()?.ok_or_else(|| {
            PageError::Api(INTERNAL_ERROR, "This wallet holds no DRep key".into())
        })?;
        let key = |key: Result<[u8; 32], crate::derivation::error::DerivationError>| {
            key.map(hex::encode)
                .map_err(|error| PageError::Api(INTERNAL_ERROR, error.to_string()))
        };
        if method == "getPubDRepKey" {
            return Ok(Value::String(key(account.drep_public_key())?));
        }
        // CIP-95 has a wallet that does not know whether its stake key is
        // registered list it as not.
        let registered = self
            .stake_key_registered(context, &account)
            .await
            .unwrap_or(false);
        Ok(if registered == (method == "getRegisteredPubStakeKeys") {
            json!([key(account.stake_public_key())?])
        } else {
            json!([])
        })
    }

    async fn stake_key_registered(
        &self,
        context: &DappContext,
        account: &CardanoAccountKey,
    ) -> Result<bool, SpectraBridgeError> {
        let client = KoiosClient::new(
            self.endpoints_for(context.chain, &[EndpointCapability::Verification])
                .await?,
        );
        Ok(client
            .fetch_stake_account(&account.stake_address(context.is_mainnet())?)
            .await?
            .registered)
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl WalletService {
    /// The DRep key of a Cardano wallet's account, read without its phrase;
    /// refused for a wallet that holds none.
    pub async fn cardano_drep_key(
        &self,
        wallet_id: String,
    ) -> Result<CardanoDrepKey, SpectraBridgeError> {
        let wallet = self.stored_wallet(&wallet_id).await?;
        let account = (wallet.chain_id.mainnet_counterpart() == Chain::Cardano)
            .then(|| account_key(&wallet))
            .transpose()?
            .flatten();
        // The account's own path: the wallet's payment path without its role
        // and index.
        let path = wallet
            .derivation_path
            .as_deref()
            .and_then(|path| path.rsplitn(3, '/').nth(2));
        let (Some(account), Some(path)) = (account, path) else {
            return Err(SpectraBridgeError::invalid(
                "Only a Cardano wallet with a recovery phrase has a DRep key.",
            ));
        };
        let public = account.drep_public_key()?;
        let hash = verification_key_hash(&public);
        let hrp = bech32::Hrp::parse("drep_vkh").expect("a valid prefix");
        Ok(CardanoDrepKey {
            path: format!("{path}/3/0"),
            public_key: hex::encode(public),
            drep_id: CardanoDrep::Key(hex::encode(hash)).id()?,
            cip105_id: bech32::encode::<bech32::Bech32>(hrp, &hash)
                .map_err(SpectraBridgeError::failure)?,
        })
    }
}
