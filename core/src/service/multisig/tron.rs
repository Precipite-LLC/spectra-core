//! A Tron account's permissions and the transactions several of its keys
//! sign.
//!
//! Every Tron wallet reads its account's permissions. An ordinary send is
//! signed under the permission the wallet's key meets alone (the owner's,
//! else an active one covering the contract), read at build and again
//! before signing, and refused, saying why, when none is: the usual sign of
//! a permission hijack, which the network otherwise reports only at
//! broadcast.
//!
//! A session is a transaction under the permission that covers it, with an
//! explicit expiration at most a day out: each key's signature gathered as
//! data, checked against the permission, and the summed weights checked
//! before broadcast. The permission is read again before every signature
//! and the broadcast, and a session whose permission changed is refused.
//! A token transfer's `fee_limit` is at most an ordinary token transfer's,
//! and the token it pays one the wallet's token list names, when the
//! session is built or read in and before every signature and the
//! broadcast.
//!
//! What the transaction costs is read from the network when the session is
//! built or read in, before every signature and before the broadcast
//! ([`WalletService::tron_fee`]): refused where the account's TRX does not
//! cover what it burns now, where a token transfer's call fails or needs
//! more energy than its `fee_limit` pays for, and where the most it can
//! cost, its bandwidth at full price, is now more than the review states,
//! which only a raised network price or fee makes it.
//!
//! A change of permissions (`AccountPermissionUpdate`) writes all of them
//! back with one changed, signed under the owner permission: the account's
//! own key alone where that is all it has. Its session keeps every
//! permission as the account held it, which its review sets beside those
//! its bytes state and which must still hold before each signature and the
//! broadcast. An update that adds or takes away a permission, or changes
//! what one covers, is refused: a review shows the signers alone.
use super::signer_change::{
    MultisigPermissionChange, MultisigPolicyChange, MultisigSignerChange, SignerSet,
};
use super::*;
use super::{
    MultisigAccount, MultisigOutput, MultisigPermission, MultisigScheme, MultisigSigner,
    MultisigSpend, SessionBody, SessionReview, StoredSession,
};
use crate::api::tron_http::{
    BlockReference, TokenTransfer, TronAccountPolicy, TronKey, TronPermission, TronPermissions,
};
use crate::error::LocalizableMessage;
use crate::registry::TokenStandard;
use crate::send::payload::SignedPayload;
use crate::send::tron_multisig::{
    self as tron, PERMISSION_UPDATE_CONTRACT, PermissionUpdate, TRANSFER_CONTRACT, TronPayment,
    TronTransaction,
};
use crate::service::pending_status::UnlandedSend;
use crate::store::state::WalletState;

/// The most keys the network takes in one permission (its
/// `getTotalSignNum` parameter).
pub(super) const MAX_KEYS: u32 = crate::api::tron_http::MAX_KEYS as u32;

/// How long a session gathers signatures unless asked otherwise.
const DEFAULT_LIFETIME_SECS: u64 = 60 * 60;

/// A session's content: the permission its transaction names as the
/// account held it, the fee its review states, and the transaction's
/// `raw_data` with the signatures gathered.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TronSession {
    pub permission: TronPermission,
    /// Every permission as the account held it, where the transaction
    /// changes them; `None` for a payment.
    pub held: Option<TronPermissions>,
    /// The most the transaction costs besides its amount, in sun, as
    /// [`WalletService::tron_fee`] found it when the session was built or
    /// read in, carrying a signature from every key of its permission, its
    /// bandwidth at full price. Only the network raising a price or fee
    /// makes it cost more, and then it is not signed or broadcast.
    pub fee_sun: u64,
    pub raw: String,
    pub signatures: Vec<String>,
}

fn account_address(wallet: &WalletState) -> Result<String, SpectraBridgeError> {
    Ok(wallet
        .address_on(wallet.chain_id)
        .ok_or_else(|| SpectraBridgeError::failure("Wallet has no address on this network"))?
        .to_string())
}

/// The contract types an active permission covers, by name, for display.
fn covered(permission: &TronPermission) -> Vec<String> {
    if permission.operations.is_none() {
        return Vec::new();
    }
    (0..256u64)
        .filter(|kind| permission.covers(*kind))
        .map(|kind| match kind {
            tron::TRANSFER_CONTRACT => "TransferContract".to_string(),
            tron::TRANSFER_ASSET_CONTRACT => "TransferAssetContract".to_string(),
            tron::TRIGGER_SMART_CONTRACT => "TriggerSmartContract".to_string(),
            PERMISSION_UPDATE_CONTRACT => "AccountPermissionUpdateContract".to_string(),
            other => format!("contract type {other}"),
        })
        .collect()
}

/// A permission as an account view and a review name it: the network keeps
/// names apart by id alone.
fn named(permission: &TronPermission) -> String {
    format!("{} ({})", permission.name, permission.id)
}

fn signers(permission: &TronPermission, signed: &[String]) -> Vec<MultisigSigner> {
    permission
        .keys
        .iter()
        .map(|key| MultisigSigner {
            signer: key.address.clone(),
            weight: key.weight,
            signed: signed.contains(&key.address),
            wallet_id: None,
        })
        .collect()
}

fn signature_bytes(session: &TronSession) -> Result<Vec<Vec<u8>>, SpectraBridgeError> {
    session
        .signatures
        .iter()
        .map(|signature| hex::decode(signature).map_err(SpectraBridgeError::from))
        .collect()
}

/// The transaction as TronWeb holds one: its JSON, written from its bytes,
/// with the signatures gathered.
fn transaction_json(
    transaction: &TronTransaction,
    session: &TronSession,
) -> Result<serde_json::Value, SpectraBridgeError> {
    let mut body = transaction.json()?;
    body["signature"] = json!(session.signatures);
    Ok(body)
}

/// What `payment` pays, refused where a contract call may burn more than an
/// ordinary token transfer may.
fn payment_output(
    chain: Chain,
    payment: &TronPayment,
) -> Result<MultisigOutput, SpectraBridgeError> {
    let (address, value, asset, fee_limit) = match payment {
        TronPayment::Trx { to, amount } => (tron::base58(to), amount.to_string(), None, 0),
        TronPayment::Trc10 {
            asset_id,
            to,
            amount,
        } => (
            tron::base58(to),
            amount.to_string(),
            Some(asset_id.clone()),
            0,
        ),
        TronPayment::Trc20 {
            contract,
            to,
            amount,
            fee_limit,
        } => (
            tron::base58(to),
            amount.to_string(),
            Some(tron::base58(contract)),
            *fee_limit,
        ),
    };
    // A contract call may burn energy worth its whole `fee_limit`: held to
    // the limit an ordinary token transfer is signed with.
    if fee_limit > crate::send::tron::TRC20_FEE_LIMIT_SUN {
        let coin = |sun: u64| {
            crate::amount::decimal::from_units(u128::from(sun), u32::from(chain.native_decimals()))
        };
        return Err(SpectraBridgeError::refused(
            "The transaction lets its contract burn up to %@ %@ for energy, more than the %@ %@ a token transfer may burn.",
            [
                coin(fee_limit),
                chain.coin_symbol().to_string(),
                coin(crate::send::tron::TRC20_FEE_LIMIT_SUN),
                chain.coin_symbol().to_string(),
            ],
        ));
    }
    Ok(MultisigOutput {
        address,
        value,
        is_change: false,
        data: None,
        asset,
        memo: None,
        ..Default::default()
    })
}

fn signer_set(permission: &TronPermission) -> SignerSet {
    SignerSet {
        signers: permission
            .keys
            .iter()
            .map(|key| (key.address.clone(), key.weight))
            .collect(),
        threshold: permission.threshold,
    }
}

/// Whether two permissions are met by the same signatures, in whatever
/// order each names its keys.
fn same_signers(a: &TronPermission, b: &TronPermission) -> bool {
    a.threshold == b.threshold
        && a.keys.len() == b.keys.len()
        && a.keys.iter().all(|key| b.keys.contains(key))
}

/// The fewest of `permission`'s keys that meet its threshold.
fn fewest_keys(permission: &TronPermission) -> usize {
    let mut weights: Vec<u64> = permission.keys.iter().map(|key| key.weight).collect();
    weights.sort_unstable_by(|a, b| b.cmp(a));
    let mut met = 0u64;
    weights
        .iter()
        .take_while(|weight| {
            let short = met < permission.threshold;
            met = met.saturating_add(**weight);
            short
        })
        .count()
}

/// What `update` makes of `address`'s permissions, `held` before it.
/// Refused where it changes anything a review does not show, and where it
/// changes nothing. Warns where the account's own key no longer meets a
/// permission alone, where one still moves the account's funds with fewer
/// signatures than a changed one asks for, and where an active one may
/// change the permissions too.
fn policy_change(
    address: &str,
    update: &PermissionUpdate,
    held: &TronPermissions,
) -> Result<MultisigPolicyChange, SpectraBridgeError> {
    let (before, after) = (held.clone().written_back(address), update.permissions());
    if before.witness.is_some() != after.witness.is_some() {
        return Err(SpectraBridgeError::invalid(
            "The update gives a witness permission to an account that is no super representative, or takes one's away.",
        ));
    }
    let every = |permissions: &TronPermissions| -> Vec<TronPermission> {
        std::iter::once(&permissions.owner)
            .chain(&permissions.witness)
            .chain(&permissions.actives)
            .cloned()
            .collect()
    };
    let (held, before, after) = (every(held), every(&before), every(&after));
    let same_place = |a: &TronPermission, b: &TronPermission| {
        (a.id, &a.name, &a.operations) == (b.id, &b.name, &b.operations)
    };
    if before.len() != after.len() || !before.iter().zip(&after).all(|(a, b)| same_place(a, b)) {
        return Err(SpectraBridgeError::invalid(
            "The update adds or removes a permission, or changes one's name or what it covers, which no review here shows.",
        ));
    }
    let changed: Vec<(&TronPermission, &TronPermission)> = before
        .iter()
        .zip(&after)
        .filter(|(a, b)| !same_signers(a, b))
        .collect();
    if changed.is_empty() {
        return Err(SpectraBridgeError::invalid(
            "The account already has these signers and this threshold.",
        ));
    }

    let alone = |permission: &TronPermission| permission.weight_of(address) >= permission.threshold;
    let mut warnings: Vec<LocalizableMessage> = changed
        .iter()
        .filter(|(a, b)| alone(a) && !alone(b))
        .map(|(_, b)| {
            LocalizableMessage::new(
                "%@: the account's own key no longer meets this permission alone.",
                [named(b)],
            )
        })
        .collect();
    // The witness permission signs blocks and moves nothing.
    let spends = |permission: &TronPermission| {
        permission.id != 1
            && [
                TRANSFER_CONTRACT,
                tron::TRANSFER_ASSET_CONTRACT,
                tron::TRIGGER_SMART_CONTRACT,
            ]
            .iter()
            .any(|kind| permission.covers(*kind))
    };
    if let Some((strictest, needed)) = changed
        .iter()
        .filter(|(_, b)| b.id != 1)
        .map(|(_, b)| (*b, fewest_keys(b)))
        .max_by_key(|(_, needed)| *needed)
    {
        for permission in after.iter().filter(|permission| spends(permission)) {
            let enough = fewest_keys(permission);
            if enough < needed {
                warnings.push(LocalizableMessage::new(
                    "%@: %@ of its signers can still move the account's funds, fewer than the %@ that %@ needs.",
                    [
                        named(permission),
                        enough.to_string(),
                        needed.to_string(),
                        named(strictest),
                    ],
                ));
            }
        }
    }
    for permission in after.iter().filter(|permission| {
        permission.operations.is_some() && permission.covers(PERMISSION_UPDATE_CONTRACT)
    }) {
        warnings.push(LocalizableMessage::new(
            "%@: its signers can also change the account's permissions.",
            [named(permission)],
        ));
    }
    Ok(MultisigPolicyChange {
        permissions: after
            .iter()
            .map(|permission| {
                MultisigPermissionChange::between(
                    named(permission),
                    held.iter()
                        .find(|known| known.id == permission.id)
                        .map(signer_set)
                        .as_ref(),
                    Some(&signer_set(permission)),
                )
            })
            .collect(),
        warnings,
    })
}

pub(super) fn review(
    wallet: &WalletState,
    session: &TronSession,
) -> Result<SessionReview, SpectraBridgeError> {
    let raw = hex::decode(&session.raw)?;
    let transaction = tron::decode_transaction(&raw)?;
    let address = account_address(wallet)?;
    if transaction.owner_address() != address {
        return Err(SpectraBridgeError::invalid(
            "This transaction spends another account.",
        ));
    }
    let reference = transaction.reference();
    if reference.permission_id != session.permission.id
        || !session.permission.covers(transaction.contract_type())
    {
        return Err(SpectraBridgeError::invalid(
            "The transaction names a permission that does not cover it.",
        ));
    }
    let (outputs, change) = match &transaction {
        TronTransaction::Payment(payment) => (
            vec![payment_output(wallet.chain_id, &payment.payment)?],
            None,
        ),
        TronTransaction::Permissions(update) => {
            let held = session
                .held
                .as_ref()
                .ok_or_else(|| SpectraBridgeError::failure("a change without what it changes"))?;
            (Vec::new(), Some(policy_change(&address, update, held)?))
        }
    };
    let (signed, weight) =
        tron::signed_weight(&raw, &session.permission, &signature_bytes(session)?)?;
    let txid = hex::encode(tron::transaction_id(&raw));
    Ok(SessionReview {
        change,
        digest: txid.clone(),
        transaction_id: txid,
        threshold: session.permission.threshold,
        signers: signers(&session.permission, &signed),
        inputs: Vec::new(),
        outputs,
        fee: session.fee_sun.to_string(),
        sequence: None,
        expires_at: Some(reference.expiration / 1000),
        expires_at_height: None,
        complete: weight >= session.permission.threshold,
        data: transaction_json(&transaction, session)?.to_string(),
    })
}

/// Refuse a token `payment` pays unless the wallet's token list, the
/// catalog's or the user's, names it on `chain` under the protocol it is
/// paid by. The list alone gives a review the token's symbol and decimals, and a
/// contract it lacks would read as a token transfer whatever it does with
/// the call.
fn tracked(
    state: &crate::store::state::ResidentState,
    chain: Chain,
    payment: &TronPayment,
) -> Result<(), SpectraBridgeError> {
    let (identifier, standard) = match payment {
        TronPayment::Trx { .. } => return Ok(()),
        TronPayment::Trc10 { asset_id, .. } => (asset_id.clone(), TokenStandard::Trc10),
        TronPayment::Trc20 { contract, .. } => (tron::base58(contract), TokenStandard::Trc20),
    };
    match crate::store::token_preferences::tracked_token(state, chain, &identifier) {
        Some(entry) if entry.token.token_standard == Some(standard) => Ok(()),
        _ => Err(SpectraBridgeError::refused(
            "%@ on %@ is not a token this wallet tracks",
            [identifier.as_str(), chain.chain_display_name()],
        )),
    }
}

/// How long a session gathers signatures, in milliseconds, at most a day.
fn lifetime_ms(expires_in_secs: Option<u64>) -> Result<u64, SpectraBridgeError> {
    let secs = expires_in_secs.unwrap_or(DEFAULT_LIFETIME_SECS);
    if secs == 0 || secs > tron::MAX_LIFETIME_MS / 1000 {
        return Err(SpectraBridgeError::invalid(
            "A Tron transaction expires within a day of being built.",
        ));
    }
    Ok(secs * 1000)
}

/// Refused for want of `fee` sun beside what else the account holds.
fn short_of_fee(chain: Chain, fee: u64) -> SpectraBridgeError {
    let symbol = chain.coin_symbol();
    let fee =
        crate::amount::decimal::from_units(u128::from(fee), u32::from(chain.native_decimals()));
    SpectraBridgeError::failed(
        "Insufficient %@ for the %@ network fee (%@ %@).",
        [symbol, chain.chain_display_name(), fee.as_str(), symbol],
    )
}

fn now_ms() -> u64 {
    (crate::store::now_unix() * 1000.0) as u64
}

/// Refuse a session whose transaction would now cost `fee`, more than its
/// review states.
fn within_review(fee: u64, session: &TronSession) -> Result<(), SpectraBridgeError> {
    if fee > session.fee_sun {
        return Err(SpectraBridgeError::failure(
            "Network fee changed; build and review again",
        ));
    }
    Ok(())
}

impl WalletService {
    /// `session` as its review shows it ([`review`]), refused unless a token
    /// it pays is one the wallet tracks ([`tracked`]): what every session
    /// passes when it is built or read in, and again before each signature
    /// and the broadcast.
    async fn tron_checked(
        &self,
        wallet: &WalletState,
        session: &TronSession,
    ) -> Result<SessionReview, SpectraBridgeError> {
        let reviewed = review(wallet, session)?;
        if let TronTransaction::Payment(payment) =
            tron::decode_transaction(&hex::decode(&session.raw)?)?
        {
            tracked(
                &*self.wallet_state.read().await,
                wallet.chain_id,
                &payment.payment,
            )?;
        }
        Ok(reviewed)
    }

    async fn tron_policy(
        &self,
        chain: Chain,
        address: &str,
        multi_sign: bool,
    ) -> Result<TronAccountPolicy, SpectraBridgeError> {
        let endpoints = self
            .endpoints_for(chain, &[EndpointCapability::Verification])
            .await?;
        Ok(TronHttpClient::new(endpoints)
            .fetch_permissions(address, multi_sign)
            .await?)
    }

    /// The most the transaction `raw` costs besides its amount when it
    /// carries `signatures` signatures, while the network's prices hold,
    /// read from a verified node now; refused where what it would burn now
    /// is more than the account's TRX covers, or where the network would
    /// fail it and keep the fee.
    ///
    /// java-tron takes a transaction's bandwidth first, then
    /// `multi_sign_fee_sun` from one carrying more than one signature, and
    /// runs its contract on what is left (`Manager.processTransaction`). The
    /// fee returned counts bandwidth at full price, whatever staked or free
    /// bandwidth would pay now: that can be spent while signatures are
    /// gathered, and the fee is what the session's review states and is
    /// held to.
    ///
    /// A TRX payment is refused unless the balance covers the amount, the
    /// multi-signature fee and what it burns now: its bandwidth, or a new
    /// recipient's activation fees ([`crate::send::tron::native_burn`]); its
    /// fee is the multi-signature fee and
    /// [`crate::send::tron::native_burn_at_full_price`]. A TRC-20 transfer
    /// is refused when its call fails or needs energy worth more than its
    /// `fee_limit` ([`crate::send::tron::token_energy`]), or when the
    /// balance does not cover the multi-signature fee and what the transfer
    /// must hold ([`crate::send::tron::token_funds_required`]): the
    /// bandwidth and energy it burns now, and its bandwidth where free
    /// bandwidth alone pays for it; its fee is the multi-signature fee, its
    /// bandwidth at full price and the whole `fee_limit` for energy. A TRC-10
    /// transfer is refused when the account holds less of the token than it
    /// sends, the recipient's balance would pass int64, or the balance does
    /// not cover the multi-signature fee and its fee budget, its bandwidth at
    /// full price or a new recipient's activation fees; its fee is those two.
    /// A change of permissions is [`Self::tron_update_fee`]'s.
    async fn tron_fee(
        &self,
        wallet: &WalletState,
        raw: &[u8],
        multi_sign_fee_sun: u64,
        signatures: usize,
    ) -> Result<u64, SpectraBridgeError> {
        use crate::send::tron::{
            bandwidth_at_full_price, native_burn, native_burn_at_full_price, require_token_funds,
            token_energy,
        };
        let chain = wallet.chain_id;
        let transaction = tron::decode_transaction(raw)?;
        let owner = transaction.owner_address();
        let bytes = tron::bandwidth_bytes(raw, signatures)?;
        let multi_sign = if signatures > 1 {
            multi_sign_fee_sun
        } else {
            0
        };
        let decoded = match transaction {
            TronTransaction::Payment(payment) => payment,
            TronTransaction::Permissions(_) => {
                return self.tron_update_fee(chain, &owner, bytes, multi_sign).await;
            }
        };
        let overflow = || SpectraBridgeError::failure("Amount overflow");
        let symbol = chain.coin_symbol();
        let coin = |sun: u64| {
            crate::amount::decimal::from_units(u128::from(sun), u32::from(chain.native_decimals()))
        };
        match decoded.payment {
            TronPayment::Trx { to, amount } => {
                let costs = self
                    .tron_cost_client(chain, false)
                    .await?
                    .fetch_transfer_costs(&owner, Some(&tron::base58(&to)), None)
                    .await?;
                let required = native_burn(&costs, bytes)?
                    .checked_add(multi_sign)
                    .and_then(|burn| burn.checked_add(amount))
                    .ok_or_else(overflow)?;
                if costs.balance_sun < required {
                    return Err(SpectraBridgeError::failed(
                        "Insufficient %@ for the amount plus the network fee (requires %@ %@).",
                        [symbol, coin(required).as_str(), symbol],
                    ));
                }
                native_burn_at_full_price(&costs, bytes)?
                    .checked_add(multi_sign)
                    .ok_or_else(overflow)
            }
            TronPayment::Trc20 {
                contract,
                to,
                amount,
                fee_limit,
            } => {
                let (contract, to) = (tron::base58(&contract), tron::base58(&to));
                // Priced as one broadcast now, which lands within a minute.
                let now_ms = (crate::store::now_unix() * 1000.0) as u64;
                let token = TokenTransfer {
                    contract: &contract,
                    to: &to,
                    amount,
                    lands_by_ms: decoded.reference.expiration.min(now_ms + 60_000),
                };
                let costs = self
                    .tron_cost_client(chain, false)
                    .await?
                    .fetch_transfer_costs(&owner, None, Some(token))
                    .await?;
                let energy = token_energy(chain, &costs, fee_limit)?;
                require_token_funds(chain, &costs, bytes, energy, multi_sign)?;
                bandwidth_at_full_price(&costs, bytes)?
                    .checked_add(multi_sign)
                    .and_then(|fee| fee.checked_add(fee_limit))
                    .ok_or_else(overflow)
            }
            TronPayment::Trc10 {
                asset_id,
                to,
                amount,
            } => {
                let state = self
                    .tron_cost_client(chain, true)
                    .await?
                    .fetch_trc10_transfer_state(&asset_id, &owner, Some(&tron::base58(&to)), bytes)
                    .await?;
                if state.token.balance_raw < amount {
                    return Err(SpectraBridgeError::failure(
                        "Insufficient TRC-10 token balance",
                    ));
                }
                if state
                    .recipient_balance
                    .checked_add(amount)
                    .is_none_or(|sum| sum > i64::MAX as u64)
                {
                    return Err(SpectraBridgeError::failure(
                        "TRC-10 recipient balance would exceed the protocol range",
                    ));
                }
                let fee = state
                    .fee_budget_sun
                    .checked_add(multi_sign)
                    .ok_or_else(overflow)?;
                if state.native_balance < fee {
                    return Err(short_of_fee(chain, fee));
                }
                Ok(fee)
            }
        }
    }

    /// The most an update of `owner`'s permissions costs, `bytes` bandwidth
    /// points and `multi_sign` sun for its signatures: the network's own fee
    /// for one (`getUpdateAccountPermissionFee`), its bandwidth at full price
    /// and `multi_sign`. Refused where the account is not on the network, or
    /// its TRX does not cover that with the bandwidth it burns now: java-tron
    /// takes the bandwidth and the signatures' fee before the update's.
    async fn tron_update_fee(
        &self,
        chain: Chain,
        owner: &str,
        bytes: u64,
        multi_sign: u64,
    ) -> Result<u64, SpectraBridgeError> {
        use crate::send::tron::{bandwidth_at_full_price, bandwidth_burn};
        let client = self.tron_cost_client(chain, false).await?;
        let update = client.fetch_permission_update_fee().await?;
        let costs = client.fetch_transfer_costs(owner, None, None).await?;
        if !costs.resources.activated {
            return Err(SpectraBridgeError::failure(
                "This wallet's account does not exist on the network yet",
            ));
        }
        let with = |bandwidth: u64| {
            bandwidth
                .checked_add(multi_sign)
                .and_then(|fee| fee.checked_add(update))
                .ok_or_else(|| SpectraBridgeError::failure("Amount overflow"))
        };
        let required = with(bandwidth_burn(&costs, bytes)?)?;
        if costs.balance_sun < required {
            return Err(short_of_fee(chain, required));
        }
        with(bandwidth_at_full_price(&costs, bytes)?)
    }

    /// A client of the verified nodes that price a transfer, and for a
    /// TRC-10 one also read token balances.
    async fn tron_cost_client(
        &self,
        chain: Chain,
        token_balance: bool,
    ) -> Result<TronHttpClient, SpectraBridgeError> {
        let capabilities: &[EndpointCapability] = if token_balance {
            &[
                EndpointCapability::Verification,
                EndpointCapability::TokenBalance,
                EndpointCapability::Fee,
            ]
        } else {
            &[EndpointCapability::Verification, EndpointCapability::Fee]
        };
        Ok(TronHttpClient::new(
            self.endpoints_for(chain, capabilities).await?,
        ))
    }

    /// The permission `sender`'s key signs a contract of `contract_type`
    /// alone, read from the network; refused, saying why, when its key
    /// meets none.
    pub(in crate::service) async fn tron_permission_alone(
        &self,
        chain: Chain,
        sender: &str,
        contract_type: u64,
    ) -> Result<u8, SpectraBridgeError> {
        let policy = self.tron_policy(chain, sender, false).await?;
        policy
            .permissions
            .alone(sender, contract_type)
            .ok_or_else(|| {
                SpectraBridgeError::refused(
                    "This wallet's key cannot send from the account alone: its owner permission needs weight %@ and the key holds %@. Spend from it through its signers' Multisig page.",
                    [
                        policy.permissions.owner.threshold,
                        policy.permissions.owner.weight_of(sender),
                    ],
                )
            })
    }

    /// Before an ordinary send signs: the permission its transaction names
    /// still covers it and the wallet's key still meets it alone.
    pub(in crate::service) async fn validate_tron_permission(
        &self,
        chain: Chain,
        prepared: &crate::send::tron::PreparedTronTransfer,
        sender: &str,
    ) -> Result<(), SpectraBridgeError> {
        let decoded = tron::decode(&prepared.raw)?;
        let policy = self.tron_policy(chain, sender, false).await?;
        let holds = policy
            .permissions
            .by_id(decoded.reference.permission_id)
            .is_some_and(|permission| {
                permission.covers(decoded.payment.contract_type())
                    && permission.weight_of(sender) >= permission.threshold
            });
        if !holds {
            return Err(SpectraBridgeError::invalid(
                "The account's permissions changed since review: this wallet's key no longer signs for it alone. Build the send again.",
            ));
        }
        Ok(())
    }

    pub(super) async fn tron_account(
        &self,
        wallet: &WalletState,
    ) -> Result<MultisigAccount, SpectraBridgeError> {
        let address = account_address(wallet)?;
        let policy = self.tron_policy(wallet.chain_id, &address, false).await?;
        let mut warnings = Vec::new();
        if !wallet.is_watch_only()
            && policy
                .permissions
                .alone(&address, TRANSFER_CONTRACT)
                .is_none()
        {
            warnings.push(
                "This wallet's key alone no longer meets any permission that can send TRX from the account.".into(),
            );
        }
        Ok(MultisigAccount {
            wallet_id: wallet.id.clone(),
            chain: wallet.chain_id,
            scheme: MultisigScheme::TronPermissions,
            address,
            permissions: policy
                .permissions
                .all()
                .map(|permission| MultisigPermission {
                    name: named(permission),
                    threshold: permission.threshold,
                    signers: signers(permission, &[]),
                    covers: covered(permission),
                })
                .collect(),
            warnings,
            submission: MultisigScheme::TronPermissions.submission(),
            pays_tokens: MultisigScheme::TronPermissions.pays_tokens(),
            signer_rules: MultisigScheme::TronPermissions.signer_rules(),
            signer_sets: Vec::new(),
            signer_wallet_ids: Vec::new(),
        })
    }

    /// The latest block, for a session's transaction to reference.
    async fn tron_reference(&self, chain: Chain) -> Result<BlockReference, SpectraBridgeError> {
        let endpoints = self
            .endpoints_for(chain, &[EndpointCapability::Verification])
            .await?;
        Ok(TronHttpClient::new(endpoints)
            .transfer_reference_for()
            .await?)
    }

    /// A payment in TRX or a token the wallet tracks, under the permission
    /// that covers its contract, expiring `spend.expires_in_secs` (at most a
    /// day) from now. A token's amount is scaled by the decimals its list
    /// gives, which must be those the network states. Refused unless the
    /// account holds what it pays, and its TRX covers it with a signature
    /// from every key of that permission ([`Self::tron_fee`]).
    pub(super) async fn create_tron(
        &self,
        wallet: &WalletState,
        spend: &MultisigSpend,
    ) -> Result<SessionBody, SpectraBridgeError> {
        use crate::send::tron::{TRC20_FEE_LIMIT_SUN, Transfer, prepare_transfer_under};
        let chain = wallet.chain_id;
        let address = account_address(wallet)?;
        let to = spend.to_address.trim();
        if !crate::send::flow::is_valid_send_address(chain, to.to_string()) {
            return Err(SpectraBridgeError::refused(
                "Not an address on %@: %@",
                [chain.chain_display_name(), to],
            ));
        }
        let lifetime_ms = lifetime_ms(spend.expires_in_secs)?;
        let token = self.spend_token(wallet, spend).await?;
        let decimals = token
            .as_ref()
            .map_or(u32::from(chain.native_decimals()), |token| token.decimals);
        let invalid = || SpectraBridgeError::invalid("Invalid amount");
        let units = crate::amount::decimal::to_units(spend.amount.trim(), decimals)
            .filter(|units| *units > 0)
            .ok_or_else(invalid)?;
        let in_u64 = || u64::try_from(units).map_err(|_| invalid());
        let (transfer, contract_type) = match &token {
            None => (
                Transfer::Native {
                    to,
                    amount: in_u64()?,
                },
                TRANSFER_CONTRACT,
            ),
            Some(token) if token.token_standard == Some(TokenStandard::Trc10) => (
                Transfer::Trc10 {
                    asset_id: &token.contract,
                    to,
                    amount: in_u64()?,
                },
                tron::TRANSFER_ASSET_CONTRACT,
            ),
            Some(token) => (
                Transfer::Token {
                    contract: &token.contract,
                    to,
                    amount: units,
                    fee_limit: TRC20_FEE_LIMIT_SUN,
                },
                tron::TRIGGER_SMART_CONTRACT,
            ),
        };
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
        let policy = self.tron_policy(chain, &address, true).await?;
        let permission = policy.permissions.for_contract(contract_type).clone();
        let prepared = prepare_transfer_under(
            &address,
            transfer,
            self.tron_reference(chain).await?,
            permission.id,
            lifetime_ms,
        )?;
        self.tron_session(
            wallet,
            TronSession {
                permission,
                held: None,
                fee_sun: 0,
                raw: hex::encode(&prepared.raw),
                signatures: Vec::new(),
            },
            policy.multi_sign_fee_sun,
        )
        .await
    }

    /// `session` as built, checked as one read in is and priced with a
    /// signature from every key of its permission.
    async fn tron_session(
        &self,
        wallet: &WalletState,
        mut session: TronSession,
        multi_sign_fee_sun: u64,
    ) -> Result<SessionBody, SpectraBridgeError> {
        self.tron_checked(wallet, &session).await?;
        session.fee_sun = self
            .tron_fee(
                wallet,
                &hex::decode(&session.raw)?,
                multi_sign_fee_sun,
                session.permission.keys.len(),
            )
            .await?;
        Ok(SessionBody::Tron(session))
    }

    /// A session making `set` the signers of the permission `change` names,
    /// by the name [`Self::tron_account`] gives it, the owner's where it
    /// names none. Every other permission is written back as the account
    /// holds it. Signed under the owner permission, the one the network
    /// always takes a change under.
    pub(super) async fn create_tron_change(
        &self,
        wallet: &WalletState,
        change: &MultisigSignerChange,
        set: Option<SignerSet>,
    ) -> Result<SessionBody, SpectraBridgeError> {
        let chain = wallet.chain_id;
        let address = account_address(wallet)?;
        let lifetime_ms = lifetime_ms(change.expires_in_secs)?;
        let set = set
            .ok_or_else(|| SpectraBridgeError::invalid("The account needs at least one signer."))?;
        let policy = self.tron_policy(chain, &address, true).await?;
        let mut permissions = policy.permissions.clone().written_back(&address);
        let changed = match change.permission.as_deref() {
            None => &mut permissions.owner,
            Some(name) => std::iter::once(&mut permissions.owner)
                .chain(&mut permissions.actives)
                .find(|permission| named(permission) == name)
                .ok_or_else(|| {
                    SpectraBridgeError::refused(
                        "The account has no permission named %@ to change.",
                        [name],
                    )
                })?,
        };
        changed.threshold = set.threshold;
        changed.keys = set
            .signers
            .into_iter()
            .map(|(address, weight)| TronKey { address, weight })
            .collect();
        let permission = policy.permissions.owner.clone();
        let update = PermissionUpdate::new(
            &address,
            permissions,
            &self.tron_reference(chain).await?,
            permission.id,
            lifetime_ms,
        )?;
        self.tron_session(
            wallet,
            TronSession {
                permission,
                held: Some(policy.permissions),
                fee_sun: 0,
                raw: hex::encode(update.prepared()?.0),
                signatures: Vec::new(),
            },
            policy.multi_sign_fee_sun,
        )
        .await
    }

    /// A transaction another signer wrote, as TronWeb holds one: refused
    /// unless it spends this account under one of its permissions as they
    /// are now, each signature that permission's, a token it pays one the
    /// wallet tracks ([`Self::tron_checked`]), and the account pays for it
    /// now ([`Self::tron_fee`]). A copy of a transaction an open session
    /// holds joins it, unless it now costs more than that session's review
    /// states.
    pub(super) async fn import_tron(
        &self,
        wallet: &WalletState,
        open: Vec<StoredSession>,
        data: &str,
    ) -> Result<StoredSession, SpectraBridgeError> {
        let not_one = || SpectraBridgeError::invalid("Not a Tron transaction.");
        let value: serde_json::Value = serde_json::from_str(data).map_err(|_| not_one())?;
        let raw = hex::decode(value["raw_data_hex"].as_str().ok_or_else(not_one)?)
            .map_err(|_| not_one())?;
        if value["txID"].as_str().is_some_and(|txid| {
            !txid.eq_ignore_ascii_case(&hex::encode(tron::transaction_id(&raw)))
        }) {
            return Err(SpectraBridgeError::invalid(
                "The transaction's id is not its raw data's hash.",
            ));
        }
        let signatures: Vec<String> = match value.get("signature") {
            None => Vec::new(),
            Some(list) => list
                .as_array()
                .ok_or_else(not_one)?
                .iter()
                .map(|signature| {
                    signature
                        .as_str()
                        .map(str::to_ascii_lowercase)
                        .ok_or_else(not_one)
                })
                .collect::<Result<_, _>>()?,
        };
        let transaction = tron::decode_transaction(&raw)?;
        let address = account_address(wallet)?;
        let policy = self.tron_policy(wallet.chain_id, &address, true).await?;
        let permission = policy
            .permissions
            .by_id(transaction.reference().permission_id)
            .ok_or_else(|| {
                SpectraBridgeError::invalid("The account has no permission the transaction names.")
            })?
            .clone();
        let held = matches!(transaction, TronTransaction::Permissions(_))
            .then(|| policy.permissions.clone());
        let mut incoming = TronSession {
            permission,
            held,
            fee_sun: 0,
            raw: hex::encode(&raw),
            signatures,
        };
        self.tron_checked(wallet, &incoming).await?;
        incoming.fee_sun = self
            .tron_fee(
                wallet,
                &raw,
                policy.multi_sign_fee_sun,
                incoming.permission.keys.len(),
            )
            .await?;
        for mut stored in open {
            let SessionBody::Tron(held) = &stored.body else {
                continue;
            };
            if held.raw != incoming.raw {
                continue;
            }
            within_review(incoming.fee_sun, held)?;
            let mut merged = held.clone();
            for signature in incoming.signatures {
                if !merged.signatures.contains(&signature) {
                    merged.signatures.push(signature);
                }
            }
            review(wallet, &merged)?;
            stored.body = SessionBody::Tron(merged);
            return Ok(stored);
        }
        Ok(StoredSession::new(wallet, SessionBody::Tron(incoming)))
    }

    /// The account's policy now, with the network's multi-signature fee,
    /// refused unless the session's permission, and where it changes them
    /// every one, is still exactly what it was and the transaction has not
    /// expired.
    async fn tron_unchanged(
        &self,
        wallet: &WalletState,
        session: &TronSession,
    ) -> Result<TronAccountPolicy, SpectraBridgeError> {
        let transaction = tron::decode_transaction(&hex::decode(&session.raw)?)?;
        if transaction.reference().expiration <= now_ms() {
            return Err(SpectraBridgeError::invalid(
                "The transaction's deadline has passed; build it again.",
            ));
        }
        let policy = self
            .tron_policy(wallet.chain_id, &account_address(wallet)?, true)
            .await?;
        if policy.permissions.by_id(session.permission.id) != Some(&session.permission)
            || session
                .held
                .as_ref()
                .is_some_and(|held| *held != policy.permissions)
        {
            return Err(SpectraBridgeError::invalid(
                "The account's permission changed since this session was built; build it again.",
            ));
        }
        Ok(policy)
    }

    /// Sign the session as `signer_wallet_id`, one of its permission's keys,
    /// before its deadline, with its permission unchanged, a token it pays
    /// still one the wallet tracks, and with the account paying for it now
    /// as it would with every key's signature, at no more than its review
    /// states.
    pub(super) async fn sign_tron(
        &self,
        wallet: &WalletState,
        stored: &mut StoredSession,
        signer_wallet_id: Option<String>,
        password: Option<zeroize::Zeroizing<String>>,
    ) -> Result<(), SpectraBridgeError> {
        let SessionBody::Tron(session) = &stored.body else {
            return Err(SpectraBridgeError::failure("not a Tron session"));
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
        self.tron_checked(wallet, session).await?;
        let policy = self.tron_unchanged(wallet, session).await?;
        let raw = hex::decode(&session.raw)?;
        let fee = self
            .tron_fee(
                wallet,
                &raw,
                policy.multi_sign_fee_sun,
                session.permission.keys.len(),
            )
            .await?;
        within_review(fee, session)?;
        let identity = self
            .resolve_send_identity(
                wallet.chain_id,
                &signer_wallet_id,
                password.as_deref().map(String::as_str),
            )
            .await?;
        if session.permission.weight_of(&identity.from_address) == 0 {
            return Err(SpectraBridgeError::refused(
                "%@ holds no weight in the permission this transaction names.",
                [signer.name.as_str()],
            ));
        }
        let (signed, _) =
            tron::signed_weight(&raw, &session.permission, &signature_bytes(session)?)?;
        if signed.contains(&identity.from_address) {
            return Err(SpectraBridgeError::invalid(
                "This key already signed the session.",
            ));
        }
        let key = identity.private_key()?;
        let signature = tron::sign(&raw, &key)?;
        if tron::signer(&raw, &signature)? != identity.from_address {
            return Err(SpectraBridgeError::failure("signature does not recover"));
        }
        let mut session = session.clone();
        session.signatures.push(hex::encode(signature));
        stored.body = SessionBody::Tron(session);
        Ok(())
    }

    /// The session's transaction and its id, once its signers' weights meet
    /// the permission's threshold, its deadline not passed, its permission
    /// unchanged, a token it pays still one the wallet tracks, and the
    /// account paying for it now with the signatures it carries, at no more
    /// than its review states.
    pub(super) async fn finished_tron(
        &self,
        wallet: &WalletState,
        session: &TronSession,
    ) -> Result<(SignedPayload, String), SpectraBridgeError> {
        let reviewed = self.tron_checked(wallet, session).await?;
        let policy = self.tron_unchanged(wallet, session).await?;
        if !reviewed.complete {
            return Err(SpectraBridgeError::invalid(
                "The signers' weights do not yet meet the permission's threshold.",
            ));
        }
        let fee = self
            .tron_fee(
                wallet,
                &hex::decode(&session.raw)?,
                policy.multi_sign_fee_sun,
                session.signatures.len(),
            )
            .await?;
        within_review(fee, session)?;
        let signatures = session
            .signatures
            .iter()
            .map(|signature| {
                hex::decode(signature)
                    .ok()
                    .and_then(|bytes| <[u8; 65]>::try_from(bytes).ok())
                    .ok_or_else(|| SpectraBridgeError::invalid("A signature is not 65 bytes."))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let signed =
            crate::send::tron::signed_transaction(&hex::decode(&session.raw)?, &signatures);
        Ok((
            SignedPayload::Hex(hex::encode(signed)),
            reviewed.transaction_id,
        ))
    }

    /// Whether the session's transaction, submitted as `id`, can no longer
    /// land ([`Self::tron_expired`]).
    pub(super) async fn tron_session_unlanded(
        &self,
        wallet: &WalletState,
        session: &TronSession,
        id: &str,
    ) -> Result<UnlandedSend, SpectraBridgeError> {
        if review(wallet, session)?.transaction_id != id {
            return Ok(UnlandedSend::Open);
        }
        let transaction = tron::decode_transaction(&hex::decode(&session.raw)?)?;
        self.tron_expired(wallet.chain_id, transaction.reference(), id)
            .await
    }
}

#[cfg(test)]
#[path = "../tests/multisig_tron.rs"]
mod tests;
