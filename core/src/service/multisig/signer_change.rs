//! A change of who signs for a multisig account: the set asked for, the
//! rules each network holds one to, and what a signer reviews of it.
//!
//! A wrong signer set locks an account for good, so a change is checked here
//! before any scheme encodes it: every signer an address of the network that
//! someone can hold a key to, none named twice, and a threshold their
//! weights meet. What a session shows of a change is read back from its
//! transaction, beside the policy the session was built under, never from
//! what was asked for.
use super::*;
use crate::error::LocalizableMessage;

/// One signer of a set an account is to have.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct MultisigSignerWeight {
    /// The signer's address on the account's network.
    pub signer: String,
    /// What its signature is to count toward the threshold.
    pub weight: u64,
}

/// The signers and threshold an account is to have, in place of those it
/// has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct MultisigSignerChange {
    /// The permission to change, by the name [`MultisigPermission`] gives
    /// it; `None` where the account has one signer set. The account's other
    /// permissions stay as they are.
    pub permission: Option<String>,
    /// The whole new set. Empty, with a threshold of 0, removes the set
    /// where the network lets an account have none
    /// ([`MultisigSignerRules::removable`]).
    pub signers: Vec<MultisigSignerWeight>,
    /// The weight a payment is to need.
    pub threshold: u64,
    /// The weight a later change of signers is to need, where the network
    /// keeps one apart ([`MultisigSignerRules::has_high_threshold`]);
    /// `None` takes `threshold`.
    pub high_threshold: Option<u64>,
    /// As in [`MultisigSpend`].
    pub expires_in_secs: Option<u64>,
}

/// What an account's network holds a signer set to: what a front end lets
/// be asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct MultisigSignerRules {
    pub max_signers: u32,
    /// The most one signer may weigh; 1 where every signer counts the same.
    pub max_weight: u64,
    /// The network keeps a higher threshold for changing the signers.
    pub has_high_threshold: bool,
    /// The account can be left with no signer set, its own key signing
    /// alone.
    pub removable: bool,
}

/// What a session's transaction makes of the account's signers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct MultisigPolicyChange {
    /// Every permission the transaction writes, one that comes out as it was
    /// included.
    pub permissions: Vec<MultisigPermissionChange>,
    /// What the account can no longer do afterwards, and what else a signer
    /// should know before signing.
    pub warnings: Vec<LocalizableMessage>,
}

/// One permission before and after.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct MultisigPermissionChange {
    /// As [`MultisigPermission`] names it.
    pub name: String,
    /// `None` where the account has no such permission yet.
    pub threshold_before: Option<u64>,
    /// `None` where the transaction removes it.
    pub threshold: Option<u64>,
    /// The signers of either, those that stay first.
    pub signers: Vec<MultisigSignerWeightChange>,
}

/// One signer's weight before and after; 0 where it is no signer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct MultisigSignerWeightChange {
    pub signer: String,
    pub weight_before: u64,
    pub weight: u64,
    /// The wallet on this device that holds it, if any.
    pub wallet_id: Option<String>,
}

/// A signer set and its threshold, as a scheme read or decoded it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct SignerSet {
    pub signers: Vec<(String, u64)>,
    pub threshold: u64,
}

impl SignerSet {
    /// How many of the set's signers can be lost, whichever they are, before
    /// those left no longer meet the threshold. One signature is needed even
    /// where the network keeps a threshold of 0.
    pub(super) fn spare_signers(&self) -> usize {
        let needed = self.threshold.max(1);
        let mut weights: Vec<u64> = self.signers.iter().map(|(_, weight)| *weight).collect();
        weights.sort_unstable_by(|a, b| b.cmp(a));
        let mut left: u64 = weights.iter().fold(0, |sum, w| sum.saturating_add(*w));
        let mut lost = 0;
        for weight in weights {
            left -= weight;
            if left < needed {
                break;
            }
            lost += 1;
        }
        lost
    }
}

impl MultisigPermissionChange {
    /// `name`'s change from `before` to `after`, each `None` where the
    /// account has no such permission then.
    pub(super) fn between(
        name: String,
        before: Option<&SignerSet>,
        after: Option<&SignerSet>,
    ) -> Self {
        let weight = |set: Option<&SignerSet>, signer: &str| {
            set.and_then(|set| set.signers.iter().find(|(known, _)| known == signer))
                .map_or(0, |(_, weight)| *weight)
        };
        let (kept, removed): (Vec<_>, Vec<_>) = before
            .iter()
            .flat_map(|set| &set.signers)
            .partition(|(signer, _)| weight(after, signer) > 0);
        let added = after
            .iter()
            .flat_map(|set| &set.signers)
            .filter(|(signer, _)| weight(before, signer) == 0);
        Self {
            name,
            threshold_before: before.map(|set| set.threshold),
            threshold: after.map(|set| set.threshold),
            signers: kept
                .into_iter()
                .chain(added)
                .chain(removed)
                .map(|(signer, _)| MultisigSignerWeightChange {
                    signer: signer.clone(),
                    weight_before: weight(before, signer),
                    weight: weight(after, signer),
                    wallet_id: None,
                })
                .collect(),
        }
    }

    /// The set the permission is to have, `None` where it is removed.
    fn after(&self) -> Option<SignerSet> {
        Some(SignerSet {
            threshold: self.threshold?,
            signers: self
                .signers
                .iter()
                .filter(|signer| signer.weight > 0)
                .map(|signer| (signer.signer.clone(), signer.weight))
                .collect(),
        })
    }
}

impl MultisigPolicyChange {
    /// Warn of what any change of signers means, whichever network's: how
    /// many keys can be lost before the account is locked, and that no
    /// wallet here is among those who sign for it afterwards. The signers'
    /// wallets are named first.
    pub(super) fn warn_of_lockout(&mut self) {
        for permission in &self.permissions {
            let Some(after) = permission.after() else {
                continue;
            };
            self.warnings.push(match after.spare_signers() {
                0 => LocalizableMessage::new(
                    "%@: every signer's key is needed. Losing any one of them locks this permission for good.",
                    [&permission.name],
                ),
                spare => LocalizableMessage::new(
                    "%@: at most %@ of the signers' keys can be lost. Losing more locks this permission for good.",
                    [permission.name.clone(), spare.to_string()],
                ),
            });
            if permission
                .signers
                .iter()
                .all(|signer| signer.weight == 0 || signer.wallet_id.is_none())
            {
                self.warnings.push(LocalizableMessage::new(
                    "%@: no wallet on this device is among the new signers.",
                    [&permission.name],
                ));
            }
        }
    }
}

/// The signer sets of an account under `scheme` that a session can change,
/// from its `permissions`: each as the change that leaves it as it is.
pub(super) fn editable(
    scheme: MultisigScheme,
    permissions: &[MultisigPermission],
) -> Vec<MultisigSignerChange> {
    let set = |name: Option<&str>, from: Option<&MultisigPermission>, high: Option<u64>| {
        MultisigSignerChange {
            permission: name.map(str::to_string),
            signers: from
                .iter()
                .flat_map(|permission| &permission.signers)
                .map(|signer| MultisigSignerWeight {
                    signer: signer.signer.clone(),
                    weight: signer.weight,
                })
                .collect(),
            threshold: from.map_or(0, |permission| permission.threshold),
            high_threshold: high,
            expires_in_secs: None,
        }
    };
    match scheme {
        MultisigScheme::Safe | MultisigScheme::TonMultisig => {
            vec![set(None, permissions.first(), None)]
        }
        MultisigScheme::TronPermissions => permissions
            .iter()
            .map(|permission| set(Some(&permission.name), Some(permission), None))
            .collect(),
        // The account may have no list yet; its own keys are none of it.
        MultisigScheme::XrplSignerList => {
            let list = permissions
                .iter()
                .find(|permission| permission.name == xrp::SIGNER_LIST);
            vec![set(None, list, None)]
        }
        // One set, with a threshold for payments and one for its own change,
        // each a weight that has to be signed: a new account's are 0. Hashes
        // and pre-authorized transactions stay whatever is asked for, so
        // they are none of it.
        MultisigScheme::StellarSigners => {
            let [_, medium, high] = permissions else {
                return Vec::new();
            };
            let mut held = set(None, Some(medium), None);
            held.signers.retain(|signer| {
                crate::derivation::stellar::decode_stellar_address(&signer.signer).is_ok()
            });
            held.threshold = medium.threshold.max(1);
            held.high_threshold = Some(high.threshold.max(held.threshold));
            vec![held]
        }
        MultisigScheme::SortedMulti
        | MultisigScheme::SuiMultisig
        | MultisigScheme::AptosMultiKey
        | MultisigScheme::CardanoNativeScript
        | MultisigScheme::SubstrateMultisig => Vec::new(),
    }
}

/// The set `change` asks for, its signers in the network's own spelling:
/// `None` to remove the set. Refused where the network would refuse it, and
/// where no one could sign for the account with it.
pub(super) fn checked(
    chain: Chain,
    rules: &MultisigSignerRules,
    change: &MultisigSignerChange,
) -> Result<Option<SignerSet>, SpectraBridgeError> {
    if change.signers.is_empty() && change.threshold == 0 {
        if !rules.removable {
            return Err(SpectraBridgeError::invalid(
                "The account needs at least one signer.",
            ));
        }
        return Ok(None);
    }
    let mut signers: Vec<(String, u64)> = Vec::new();
    for signer in &change.signers {
        let typed = signer.signer.trim();
        if !crate::send::flow::is_valid_send_address(chain, typed.to_string()) {
            return Err(SpectraBridgeError::refused(
                "Not an address on %@: %@",
                [chain.chain_display_name(), typed],
            ));
        }
        crate::send::flow::refuse_unspendable(chain, typed)?;
        let address = crate::send::flow::normalize_address(chain, typed);
        if signers
            .iter()
            .any(|(known, _)| crate::send::flow::names_one_account(chain, known, &address))
        {
            return Err(SpectraBridgeError::refused(
                "%@ is named twice among the signers.",
                [address],
            ));
        }
        if signer.weight == 0 || signer.weight > rules.max_weight {
            return Err(SpectraBridgeError::refused(
                "A signer's weight is from 1 to %@ here.",
                [rules.max_weight],
            ));
        }
        signers.push((address, signer.weight));
    }
    if signers.len() > rules.max_signers as usize {
        return Err(SpectraBridgeError::refused(
            "The network takes at most %@ signers.",
            [rules.max_signers],
        ));
    }
    let set = SignerSet {
        signers,
        threshold: change.threshold,
    };
    let total = set
        .signers
        .iter()
        .try_fold(0u64, |sum, (_, weight)| sum.checked_add(*weight))
        .ok_or_else(|| SpectraBridgeError::invalid("The signers' weights add up to too much."))?;
    if change.high_threshold.is_some() && !rules.has_high_threshold {
        return Err(SpectraBridgeError::invalid(
            "This network keeps no separate threshold for changing the signers.",
        ));
    }
    let high = change.high_threshold.unwrap_or(change.threshold);
    if change.threshold == 0 || high < change.threshold {
        return Err(SpectraBridgeError::invalid(
            "A threshold is at least 1, and the one for changing signers no lower than the one for payments.",
        ));
    }
    if high > total {
        return Err(SpectraBridgeError::refused(
            "The signers weigh %@ together, less than the threshold of %@: no one could sign for the account.",
            [total, high],
        ));
    }
    Ok(Some(set))
}

#[cfg(test)]
#[path = "../tests/multisig_signer_change.rs"]
mod tests;
