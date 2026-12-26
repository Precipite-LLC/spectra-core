//! The governance a dApp's transaction carries (CIP-95): the votes a DRep
//! casts, the actions it proposes and the certificates a DRep registers,
//! updates and retires with, each read whole from the body's CBOR as Conway's
//! ledger defines it (cardano-ledger's `conway.cddl`). Anything that
//! definition does not have is refused.

use super::{
    Credential, array, bytes, credential, hash, integer, invalid, map, optional, unsigned,
};
use crate::derivation::cardano::CardanoAddress;
use crate::send::error::SendError;
use ciborium::Value;

/// Where a vote, a proposal or a DRep says more, and the hash of what is
/// there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Anchor {
    pub url: String,
    pub hash: [u8; 32],
}

/// The transaction that proposed a governance action, and which of its
/// proposals it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct GovernanceActionId {
    pub tx_hash: [u8; 32],
    pub index: u16,
}

impl GovernanceActionId {
    /// Its CIP-129 id, `gov_action1…`: the transaction's id and the index in
    /// as few bytes as hold it.
    pub(crate) fn id(&self) -> Result<String, SendError> {
        let index = self.index.to_be_bytes();
        let index = if index[0] == 0 { &index[1..] } else { &index };
        bech32_id("gov_action", &[&self.tx_hash[..], index].concat())
    }
}

/// `data` under `prefix`.
fn bech32_id(prefix: &str, data: &[u8]) -> Result<String, SendError> {
    let hrp = bech32::Hrp::parse(prefix).expect("a valid prefix");
    bech32::encode::<bech32::Bech32>(hrp, data).map_err(SendError::invalid)
}

/// A committee member's cold credential by its CIP-129 id, `cc_cold1…`.
pub(crate) fn committee_member_id(member: &Credential) -> Result<String, SendError> {
    let (header, hash) = match member {
        Credential::Key(hash) => (0x12, hash),
        Credential::Script(hash) => (0x13, hash),
    };
    bech32_id("cc_cold", &[&[header][..], hash].concat())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VoteChoice {
    No,
    Yes,
    Abstain,
}

/// One vote a DRep casts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DappVote {
    /// The DRep's key or script.
    pub voter: Credential,
    pub action: GovernanceActionId,
    pub choice: VoteChoice,
    pub anchor: Option<Anchor>,
}

/// A protocol parameter's new value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParameterUpdate {
    /// Its name in cardano-ledger's Conway parameters.
    pub name: &'static str,
    /// The value as the update states it: a whole number, lovelace where it
    /// is an amount, or a fraction `n/d`; several, separated by commas.
    pub value: String,
}

/// What a proposal asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GovernanceAction {
    ParameterChange {
        previous: Option<GovernanceActionId>,
        parameters: Vec<ParameterUpdate>,
        guardrails: Option<[u8; 28]>,
    },
    HardFork {
        previous: Option<GovernanceActionId>,
        major: u64,
        minor: u64,
    },
    TreasuryWithdrawals {
        /// Each reward account paid, as raw bytes, and what it is paid.
        withdrawals: Vec<(Vec<u8>, u64)>,
        guardrails: Option<[u8; 28]>,
    },
    NoConfidence {
        previous: Option<GovernanceActionId>,
    },
    UpdateCommittee {
        previous: Option<GovernanceActionId>,
        removed: Vec<Credential>,
        /// Each member added and the last epoch of its term.
        added: Vec<(Credential, u64)>,
        /// The share of the committee whose votes carry an action, `n/d`.
        threshold: String,
    },
    NewConstitution {
        previous: Option<GovernanceActionId>,
        constitution: Anchor,
        guardrails: Option<[u8; 28]>,
    },
    Info,
}

/// A governance action a transaction proposes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DappProposal {
    pub deposit: u64,
    /// The reward account the deposit goes back to, as raw bytes.
    pub return_account: Vec<u8>,
    pub action: GovernanceAction,
    pub anchor: Anchor,
}

/// What a certificate does to a DRep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DrepAction {
    Register {
        deposit: u64,
        anchor: Option<Anchor>,
    },
    Deregister {
        refund: u64,
    },
    Update {
        anchor: Option<Anchor>,
    },
}

/// A DRep's certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DrepCertificate {
    pub drep: Credential,
    pub action: DrepAction,
}

fn anchor(value: &Value) -> Result<Anchor, SendError> {
    match array(value)? {
        [Value::Text(url), hash_] if url.len() <= 128 => Ok(Anchor {
            url: url.clone(),
            hash: hash(hash_)?,
        }),
        _ => Err(invalid(
            "An anchor is a URL of at most 128 bytes and the hash of what is there",
        )),
    }
}

fn action_id(value: &Value) -> Result<GovernanceActionId, SendError> {
    match array(value)? {
        [tx_hash, index] => Ok(GovernanceActionId {
            tx_hash: hash(tx_hash)?,
            index: u16::try_from(unsigned(index)?)
                .map_err(|_| invalid("A governance action's index is out of range"))?,
        }),
        _ => Err(invalid(
            "A governance action is a transaction id and an index",
        )),
    }
}

/// A fraction, tag 30's `[n, d]`: `n/d`, `d` above zero and, for a share,
/// `n` no more than `d`.
fn fraction(value: &Value, share: bool) -> Result<String, SendError> {
    let unread = || invalid("A governance action's fraction is not one the ledger takes");
    let Value::Tag(30, parts) = value else {
        return Err(unread());
    };
    match array(parts)? {
        [n, d] => {
            let (n, d) = (unsigned(n)?, unsigned(d)?);
            if d == 0 || (share && n > d) {
                return Err(unread());
            }
            Ok(format!("{n}/{d}"))
        }
        _ => Err(unread()),
    }
}

/// How a parameter's value is written.
enum ParameterKind {
    /// A whole number of at most this many bits.
    Number(u32),
    /// A fraction with no upper bound.
    Fraction,
    /// A fraction of at most one.
    Share,
    /// This many shares.
    Shares(usize),
    /// Two fractions: the price of a unit of memory and of a step.
    Prices,
    /// Units of memory and steps.
    Units,
    /// Each Plutus version's costs.
    CostModels,
}

/// The parameter at `key` of a Conway parameter update, by its name in
/// cardano-ledger's Conway parameters.
fn parameter(key: u64) -> Option<(&'static str, ParameterKind)> {
    use ParameterKind::*;
    Some(match key {
        0 => ("txFeePerByte", Number(64)),
        1 => ("txFeeFixed", Number(64)),
        2 => ("maxBlockBodySize", Number(32)),
        3 => ("maxTxSize", Number(32)),
        4 => ("maxBlockHeaderSize", Number(16)),
        5 => ("stakeAddressDeposit", Number(64)),
        6 => ("stakePoolDeposit", Number(64)),
        7 => ("poolRetireMaxEpoch", Number(32)),
        8 => ("stakePoolTargetNum", Number(16)),
        9 => ("poolPledgeInfluence", Fraction),
        10 => ("monetaryExpansion", Share),
        11 => ("treasuryCut", Share),
        16 => ("minPoolCost", Number(64)),
        17 => ("utxoCostPerByte", Number(64)),
        18 => ("costModels", CostModels),
        19 => ("executionUnitPrices", Prices),
        20 => ("maxTxExecutionUnits", Units),
        21 => ("maxBlockExecutionUnits", Units),
        22 => ("maxValueSize", Number(32)),
        23 => ("collateralPercentage", Number(16)),
        24 => ("maxCollateralInputs", Number(16)),
        25 => ("poolVotingThresholds", Shares(5)),
        26 => ("dRepVotingThresholds", Shares(10)),
        27 => ("committeeMinSize", Number(16)),
        28 => ("committeeMaxTermLength", Number(32)),
        29 => ("govActionLifetime", Number(32)),
        30 => ("govActionDeposit", Number(64)),
        31 => ("dRepDeposit", Number(64)),
        32 => ("dRepActivity", Number(32)),
        33 => ("minFeeRefScriptCostPerByte", Fraction),
        _ => return None,
    })
}

/// A cost model update's text: how many costs it sets for each Plutus
/// version, and the hash of the costs, which tell two updates apart where
/// the numbers are too many to read.
fn cost_models(value: &Value) -> Result<String, SendError> {
    let mut versions = std::collections::BTreeMap::new();
    for (version, costs) in map(value)? {
        let version = u8::try_from(unsigned(version)?)
            .map_err(|_| invalid("A cost model names a Plutus version it cannot be for"))?;
        let mut packed = Vec::new();
        let costs = array(costs)?;
        for cost in costs {
            let cost = i64::try_from(integer(cost)?)
                .map_err(|_| invalid("A cost model's cost is out of range"))?;
            packed.extend(cost.to_be_bytes());
        }
        let digest = crate::derivation::primitives::blake2b::<28>(&[&packed]);
        let text = format!(
            "PlutusV{}: {} costs {}",
            u16::from(version) + 1,
            costs.len(),
            hex::encode(&digest[..8])
        );
        if versions.insert(version, text).is_some() {
            return Err(invalid("A governance action names something twice"));
        }
    }
    Ok(versions.into_values().collect::<Vec<_>>().join(", "))
}

fn parameter_value(value: &Value, kind: &ParameterKind) -> Result<String, SendError> {
    let count = || invalid("A protocol parameter has the wrong number of parts");
    match kind {
        ParameterKind::Number(bits) => {
            let number = unsigned(value)?;
            if *bits < 64 && number >> bits != 0 {
                return Err(invalid("A protocol parameter is out of range"));
            }
            Ok(number.to_string())
        }
        ParameterKind::Fraction => fraction(value, false),
        ParameterKind::Share => fraction(value, true),
        ParameterKind::Shares(parts) => {
            let shares = array(value)?;
            if shares.len() != *parts {
                return Err(count());
            }
            Ok(shares
                .iter()
                .map(|share| fraction(share, true))
                .collect::<Result<Vec<_>, _>>()?
                .join(", "))
        }
        ParameterKind::Prices => match array(value)? {
            [memory, steps] => Ok(format!(
                "{}, {}",
                fraction(memory, false)?,
                fraction(steps, false)?
            )),
            _ => Err(count()),
        },
        ParameterKind::Units => match array(value)? {
            [memory, steps] => Ok(format!("{}, {}", unsigned(memory)?, unsigned(steps)?)),
            _ => Err(count()),
        },
        ParameterKind::CostModels => cost_models(value),
    }
}

/// `items`, each read by `read`, refused where two are the same.
fn distinct<T: PartialEq>(
    items: impl IntoIterator<Item = Result<T, SendError>>,
) -> Result<Vec<T>, SendError> {
    let mut read = Vec::new();
    for item in items {
        let item = item?;
        if read.contains(&item) {
            return Err(invalid("A governance action names something twice"));
        }
        read.push(item);
    }
    Ok(read)
}

fn parameters(value: &Value) -> Result<Vec<ParameterUpdate>, SendError> {
    let entries = map(value)?;
    distinct(entries.iter().map(|(key, _)| unsigned(key)))?;
    entries
        .iter()
        .map(|(key, value)| {
            let (name, kind) = parameter(unsigned(key)?)
                .ok_or_else(|| invalid("A protocol parameter Spectra does not read"))?;
            Ok(ParameterUpdate {
                name,
                value: parameter_value(value, &kind)?,
            })
        })
        .collect()
}

/// A reward account a proposal names, as raw bytes.
fn reward_account(value: &Value) -> Result<Vec<u8>, SendError> {
    let account = bytes(value)?;
    match CardanoAddress::read(account) {
        Ok(CardanoAddress::Reward { .. }) => Ok(account.to_vec()),
        _ => Err(invalid("A proposal pays reward accounts alone")),
    }
}

fn governance_action(value: &Value) -> Result<GovernanceAction, SendError> {
    let parts = array(value)?;
    let (kind, fields) = parts
        .split_first()
        .ok_or_else(|| invalid("A governance action has no kind"))?;
    let previous = |value: &Value| optional(value, action_id);
    let script = |value: &Value| optional(value, hash::<28>);
    Ok(match (integer(kind)?, fields) {
        (0, [before, update, guardrails]) => GovernanceAction::ParameterChange {
            previous: previous(before)?,
            parameters: parameters(update)?,
            guardrails: script(guardrails)?,
        },
        (1, [before, version]) => match array(version)? {
            [major, minor] => GovernanceAction::HardFork {
                previous: previous(before)?,
                major: unsigned(major)?,
                minor: unsigned(minor)?,
            },
            _ => return Err(invalid("A protocol version is a major and a minor number")),
        },
        (2, [withdrawals, guardrails]) => {
            let withdrawals = map(withdrawals)?;
            distinct(
                withdrawals
                    .iter()
                    .map(|(account, _)| reward_account(account)),
            )?;
            GovernanceAction::TreasuryWithdrawals {
                withdrawals: withdrawals
                    .iter()
                    .map(|(account, amount)| Ok((reward_account(account)?, unsigned(amount)?)))
                    .collect::<Result<_, SendError>>()?,
                guardrails: script(guardrails)?,
            }
        }
        (3, [before]) => GovernanceAction::NoConfidence {
            previous: previous(before)?,
        },
        (4, [before, removed, added, threshold]) => {
            let added = map(added)?;
            distinct(added.iter().map(|(member, _)| credential(member)))?;
            GovernanceAction::UpdateCommittee {
                previous: previous(before)?,
                removed: distinct(array(removed)?.iter().map(credential))?,
                added: added
                    .iter()
                    .map(|(member, epoch)| Ok((credential(member)?, unsigned(epoch)?)))
                    .collect::<Result<_, SendError>>()?,
                threshold: fraction(threshold, true)?,
            }
        }
        (5, [before, constitution]) => match array(constitution)? {
            [text, guardrails] => GovernanceAction::NewConstitution {
                previous: previous(before)?,
                constitution: anchor(text)?,
                guardrails: script(guardrails)?,
            },
            _ => {
                return Err(invalid(
                    "A constitution is its text's anchor and its guardrails script",
                ));
            }
        },
        (6, []) => GovernanceAction::Info,
        _ => return Err(invalid("A governance action Spectra does not read")),
    })
}

/// A body's votes, field 19: `{voter: {action: [vote, anchor or null]}}`. A
/// committee member's or a stake pool's need keys no wallet's account holds,
/// and are refused.
pub(super) fn votes(value: &Value) -> Result<Vec<DappVote>, SendError> {
    let voters = map(value)?;
    let mut votes: Vec<DappVote> = Vec::new();
    for (voter, cast) in voters {
        let voter = match array(voter)? {
            [kind, hash_] => match integer(kind)? {
                2 => Credential::Key(hash(hash_)?),
                3 => Credential::Script(hash(hash_)?),
                0 | 1 | 4 => {
                    return Err(invalid(
                        "Spectra does not sign a constitutional committee member's or a stake pool's vote",
                    ));
                }
                _ => return Err(invalid("A voter Spectra does not read")),
            },
            _ => return Err(invalid("A voter Spectra does not read")),
        };
        let cast = map(cast)?;
        if cast.is_empty() {
            return Err(invalid("A voter casts no vote"));
        }
        for (action, procedure) in cast {
            let action = action_id(action)?;
            let [choice, about] = array(procedure)? else {
                return Err(invalid("A vote is yes, no or abstain, and an anchor"));
            };
            let choice = match integer(choice)? {
                0 => VoteChoice::No,
                1 => VoteChoice::Yes,
                2 => VoteChoice::Abstain,
                _ => return Err(invalid("A vote is yes, no or abstain, and an anchor")),
            };
            if votes
                .iter()
                .any(|vote| vote.voter == voter && vote.action == action)
            {
                return Err(invalid("A voter votes twice on one governance action"));
            }
            votes.push(DappVote {
                voter,
                action,
                choice,
                anchor: optional(about, anchor)?,
            });
        }
    }
    if votes.is_empty() {
        return Err(invalid("A transaction's votes are empty"));
    }
    Ok(votes)
}

/// A body's proposals, field 20: each `[deposit, reward account, action,
/// anchor]`.
pub(super) fn proposals(value: &Value) -> Result<Vec<DappProposal>, SendError> {
    let proposals = distinct(array(value)?.iter().map(|proposal| match array(proposal)? {
        [deposit, account, action, about] => Ok(DappProposal {
            deposit: unsigned(deposit)?,
            return_account: reward_account(account)?,
            action: governance_action(action)?,
            anchor: anchor(about)?,
        }),
        _ => Err(invalid("A proposal has the wrong number of fields")),
    }))?;
    if proposals.is_empty() {
        return Err(invalid("A transaction's proposals are empty"));
    }
    Ok(proposals)
}

/// A DRep's certificate, `parts` its fields: 16 registers it, 17 retires it,
/// 18 updates its anchor.
pub(super) fn drep_certificate(parts: &[Value]) -> Result<DrepCertificate, SendError> {
    let [kind, drep, fields @ ..] = parts else {
        return Err(invalid("A certificate is missing a field"));
    };
    let action = match (integer(kind)?, fields) {
        (16, [deposit, about]) => DrepAction::Register {
            deposit: unsigned(deposit)?,
            anchor: optional(about, anchor)?,
        },
        (17, [refund]) => DrepAction::Deregister {
            refund: unsigned(refund)?,
        },
        (18, [about]) => DrepAction::Update {
            anchor: optional(about, anchor)?,
        },
        _ => return Err(invalid("A certificate has the wrong number of fields")),
    };
    Ok(DrepCertificate {
        drep: credential(drep)?,
        action,
    })
}
