//! A Safe's sessions: a `SafeTx` and its owners' signatures, kept with the
//! policy (version, owners, threshold) the Safe held when the session was
//! built. The Safe is read again before an owner signs and before an owner
//! executes, and a session built under owners or a threshold the Safe no
//! longer has is refused rather than signed. Executing is an owner's own
//! transaction calling `execTransaction`, which that owner's wallet pays
//! the gas for: it is built, reviewed, signed and broadcast through the
//! ordinary send stages under its own operation
//! ([`WalletOperation::ExecuteSafe`]), and the session keeps no trace of it.
//! A new Safe is deployed the same way, by any wallet of the network
//! ([`WalletOperation::DeploySafe`]).
//!
//! A change of owners or threshold is a session like any other, of the calls
//! the Safe makes to itself, several of them as one batch; what it leaves is
//! read from those calls ([`SafeReview::change`]).
//!
//! Which execution of a session is on its way or done is read from those
//! sends, so one that failed, or that a cancellation replaced, leaves the
//! session to be executed again.
//!
//! An execution whose call fails is a failed transaction. The Safe reverts
//! with `GS013` when the call fails and both `safeTxGas` and `gasPrice` are
//! zero, as [`safe::review`] holds every session to; it emits
//! `ExecutionFailure` in a transaction that succeeds only where one is not.
use super::signer_change::{SignerSet, checked};
use super::*;
use super::{
    MultisigAccount, MultisigOutput, MultisigPermission, MultisigPermissionChange,
    MultisigPolicyChange, MultisigScheme, MultisigSigner, MultisigSignerChange,
    MultisigSignerWeight, MultisigSpend, SessionBody, SessionReview, StoredSession,
};
use crate::api::evm_approvals::{NEVER_LAPSES, SEL_PERMIT2_APPROVE};
use crate::api::evm_safe::{EvmAddress, SafeState};
use crate::derivation::import::{WalletImportCommit, WalletImportKind, WalletImportRequest};
use crate::error::LocalizableMessage;
use crate::send::error::SendError;
use crate::send::safe::{
    self, SafeDeployment, SafePolicy, SafeReview, SafeSessionData, SafeTx, address_argument,
    arguments,
};
use crate::send::stages::{
    NewArtifact, PreparedPayload, ReviewWarning, SendArtifact, SendArtifactReview, StoredSend,
    WalletOperation,
};
use crate::store::state::WalletState;
use zeroize::Zeroizing;

/// The most owners a change made here gives a Safe: the contract has no
/// limit of its own, and every owner costs gas.
pub(super) const MAX_OWNERS: u32 = 50;

/// A session's content: the Safe's policy when it was built, and the
/// transaction with its signatures as owners hand it on.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SafeSession {
    pub policy: SafePolicy,
    pub data: SafeSessionData,
}

/// The Safe a wallet watches.
fn safe_address(wallet: &WalletState) -> Result<EvmAddress, SpectraBridgeError> {
    Ok(safe::parse_address(
        wallet
            .address_on(wallet.chain_id)
            .ok_or_else(|| SpectraBridgeError::failure("Wallet has no address on this network"))?,
    )?)
}

/// What a Safe's one set of owners is called: its version.
fn permission_name(policy: &SafePolicy) -> String {
    format!("Safe {}", policy.version)
}

/// The policy's owners, who all weigh the same.
fn owner_set(policy: &SafePolicy) -> SignerSet {
    SignerSet {
        signers: policy
            .owners
            .iter()
            .map(|owner| (owner.clone(), 1))
            .collect(),
        threshold: policy.threshold,
    }
}

fn signers(policy: &SafePolicy, signed: &[EvmAddress]) -> Vec<MultisigSigner> {
    policy
        .owners
        .iter()
        .map(|owner| MultisigSigner {
            signer: owner.clone(),
            weight: 1,
            signed: signed
                .iter()
                .any(|signer| safe::address_text(signer) == *owner),
            wallet_id: None,
        })
        .collect()
}

/// `transferFrom(address,address,uint256)`.
const SEL_TRANSFER_FROM: [u8; 4] = [0x23, 0xb8, 0x72, 0xdd];
/// `increaseAllowance(address,uint256)`.
const SEL_INCREASE_ALLOWANCE: [u8; 4] = [0x39, 0x50, 0x93, 0x51];
/// `setApprovalForAll(address,bool)`.
const SEL_SET_APPROVAL_FOR_ALL: [u8; 4] = [0xa2, 0x2c, 0xb4, 0x65];

/// Permit2's `permit(address,((address,uint160,uint48,uint48),address,
/// uint256),bytes)`.
const SEL_PERMIT2_PERMIT: [u8; 4] = [0x2b, 0x67, 0xb5, 0x70];
/// Permit2's `permit(address,((address,uint160,uint48,uint48)[],address,
/// uint256),bytes)`.
const SEL_PERMIT2_PERMIT_BATCH: [u8; 4] = [0x2a, 0x2d, 0x80, 0xd1];

/// The number a word of `BYTES` significant bytes holds, or `None` where
/// the bytes above them are not zero.
fn uint_argument<const BYTES: usize>(word: &[u8]) -> Option<num_bigint::BigUint> {
    let (padding, number) = word.split_at_checked(word.len().checked_sub(BYTES)?)?;
    padding
        .iter()
        .all(|byte| *byte == 0)
        .then(|| num_bigint::BigUint::from_bytes_be(number))
}

/// Mark `output` as letting its address take `amount` of its asset.
fn allow(output: &mut MultisigOutput, amount: &num_bigint::BigUint) {
    output.is_allowance = true;
    output.unlimited = crate::service::wallet_approvals::is_unlimited_allowance(amount);
    if output.unlimited {
        output.warnings.push(LocalizableMessage::new(
            "%@ could take all this Safe holds of the token, now and later, without its owners signing again.",
            [output.address.as_str()],
        ));
    }
}

/// The allowances the call `tx` to Permit2 gives over the Safe's tokens, one
/// a token: `approve`, and a `permit` the Safe itself signed. `None` for any
/// other call. Offsets are followed as the contract follows them.
fn permit2_allowances(safe: &EvmAddress, tx: &SafeTx) -> Option<Vec<MultisigOutput>> {
    let row = |token: &[u8],
               spender: &[u8],
               amount: &[u8],
               expiration: &[u8]|
     -> Option<MultisigOutput> {
        let amount = uint_argument::<20>(amount)?;
        let expiration = u64::try_from(&uint_argument::<6>(expiration)?).ok()?;
        let mut output = MultisigOutput {
            address: safe::address_text(&address_argument(spender)?),
            value: amount.to_string(),
            data: Some(format!("0x{}", hex::encode(&tx.data))),
            asset: Some(safe::address_text(&address_argument(token)?)),
            expires_at: (1..NEVER_LAPSES)
                .contains(&expiration)
                .then_some(expiration),
            ..Default::default()
        };
        allow(&mut output, &amount);
        if expiration == 0 {
            output.warnings.push(LocalizableMessage::sentence(
                "This allowance ends with the block that gives it.",
            ));
        }
        Some(output)
    };
    if let Some((SEL_PERMIT2_APPROVE, [token, spender, amount, expiration])) =
        arguments::<4>(&tx.data)
    {
        return Some(vec![row(token, spender, amount, expiration)?]);
    }
    let (selector, arguments) = tx.data.split_first_chunk::<4>()?;
    let word = |start: usize, index: usize| {
        let start = start.checked_add(index.checked_mul(32)?)?;
        arguments.get(start..start.checked_add(32)?)
    };
    let offset = |word: &[u8]| usize::try_from(&num_bigint::BigUint::from_bytes_be(word)).ok();
    if address_argument(word(0, 0)?)? != *safe {
        return None;
    }
    match *selector {
        SEL_PERMIT2_PERMIT => Some(vec![row(
            word(0, 1)?,
            word(0, 5)?,
            word(0, 2)?,
            word(0, 3)?,
        )?]),
        SEL_PERMIT2_PERMIT_BATCH => {
            let permit = offset(word(0, 1)?)?;
            let spender = word(permit, 1)?;
            let details = permit.checked_add(offset(word(permit, 0)?)?)?;
            let count = offset(word(details, 0)?)?;
            // Every row is four words of the call's own data.
            if count == 0 || count > arguments.len() / 128 {
                return None;
            }
            (0..count)
                .map(|index| {
                    let detail = |part: usize| word(details, 1 + index * 4 + part);
                    row(detail(0)?, spender, detail(1)?, detail(2)?)
                })
                .collect()
        }
        _ => None,
    }
}

/// What the call `tx` makes of a token, read from its data alone: the
/// tokens it moves or the allowance it gives, `None` where it is no such
/// call. That the contract is a token is the wallet's token list's to say.
fn token_call(safe: &EvmAddress, tx: &SafeTx) -> Option<MultisigOutput> {
    use crate::api::evm_json_rpc::{SEL_APPROVE, SEL_TRANSFER};
    let row = |to: EvmAddress, amount: &[u8]| MultisigOutput {
        address: safe::address_text(&to),
        value: num_bigint::BigUint::from_bytes_be(amount).to_string(),
        data: Some(format!("0x{}", hex::encode(&tx.data))),
        asset: Some(safe::address_text(&tx.to)),
        ..Default::default()
    };
    if let Some((SEL_TRANSFER_FROM, [from, to, amount])) = arguments::<3>(&tx.data) {
        let from = address_argument(from)?;
        let mut output = row(address_argument(to)?, amount);
        if from != *safe {
            output.warnings.push(LocalizableMessage::new(
                "The tokens are taken from %@, under an allowance it gave this Safe.",
                [safe::address_text(&from)],
            ));
        }
        return Some(output);
    }
    let (selector, [party, amount]) = arguments::<2>(&tx.data)?;
    let mut output = row(address_argument(party)?, amount);
    match selector {
        SEL_TRANSFER => {}
        SEL_APPROVE | SEL_INCREASE_ALLOWANCE => {
            allow(&mut output, &num_bigint::BigUint::from_bytes_be(amount));
            if selector == SEL_INCREASE_ALLOWANCE {
                output.warnings.push(LocalizableMessage::new(
                    "This adds to what %@ may already take.",
                    [output.address.as_str()],
                ));
            }
        }
        _ => return None,
    }
    Some(output)
}

/// What the call `tx` takes of the Safe's own `token`.
fn token_sent(safe: &EvmAddress, token: &EvmAddress, tx: &SafeTx) -> u128 {
    use crate::api::evm_json_rpc::SEL_TRANSFER;
    if tx.to != *token {
        return 0;
    }
    let amount = match (arguments::<2>(&tx.data), arguments::<3>(&tx.data)) {
        (Some((SEL_TRANSFER, [_, amount])), _) => amount,
        (_, Some((SEL_TRANSFER_FROM, [from, _, amount])))
            if address_argument(from) == Some(*safe) =>
        {
            amount
        }
        _ => return 0,
    };
    u128::try_from(&num_bigint::BigUint::from_bytes_be(amount)).unwrap_or(u128::MAX)
}

/// What the call `tx`, alone or one of a batch, does, as its signers see it:
/// the coin it pays, and the tokens its data moves or lets another take. A
/// call core does not decode is its contract, coin and data, with a warning.
fn outputs(chain: Chain, safe: &EvmAddress, tx: &SafeTx) -> Vec<MultisigOutput> {
    let mut coin = MultisigOutput {
        address: safe::address_text(&tx.to),
        value: tx.value.to_string(),
        ..Default::default()
    };
    if tx.data.is_empty() {
        return vec![coin];
    }
    let tokens = if coin.address == chain.permit2_contract() {
        permit2_allowances(safe, tx)
    } else {
        token_call(safe, tx).map(|token| vec![token])
    };
    if let Some(tokens) = tokens {
        return (tx.value != num_bigint::BigUint::ZERO)
            .then_some(coin)
            .into_iter()
            .chain(tokens)
            .collect();
    }
    coin.data = Some(format!("0x{}", hex::encode(&tx.data)));
    coin.warnings.push(match operator_of_all(tx) {
        Some(operator) => LocalizableMessage::new(
            "%@ could take every item this Safe holds of the collection %@, now and later, without its owners signing again.",
            [safe::address_text(&operator), coin.address.clone()],
        ),
        None => LocalizableMessage::new(
            "Spectra does not decode this call to %@, which can move or give away what the Safe holds: sign only if you know what it does.",
            [coin.address.as_str()],
        ),
    });
    vec![coin]
}

/// Whom `tx` lets take a whole NFT collection (`setApprovalForAll` with
/// `true`), if that is what it does.
fn operator_of_all(tx: &SafeTx) -> Option<EvmAddress> {
    let (SEL_SET_APPROVAL_FOR_ALL, [operator, approved]) = arguments::<2>(&tx.data)? else {
        return None;
    };
    (num_bigint::BigUint::from_bytes_be(approved) == num_bigint::BigUint::from(1u8))
        .then(|| address_argument(operator))?
}

/// A Safe's change from `before` to `after`. A session is refused under
/// other owners or another threshold than it was built with
/// ([`WalletService::safe_unchanged`]), so whatever else is open ends with
/// it.
fn policy_change(before: &SafePolicy, after: &SafePolicy) -> MultisigPolicyChange {
    MultisigPolicyChange {
        permissions: vec![MultisigPermissionChange::between(
            permission_name(before),
            Some(&owner_set(before)),
            Some(&owner_set(after)),
        )],
        warnings: vec![LocalizableMessage::sentence(
            "Once this runs, any other open session of this Safe can no longer be signed or executed here and has to be built again.",
        )],
    }
}

pub(super) fn review(
    wallet: &WalletState,
    session: &SafeSession,
) -> Result<SessionReview, SpectraBridgeError> {
    let safe = safe_address(wallet)?;
    let chain_id = wallet.chain_id.evm_chain_id()?;
    let reviewed = safe::review(&session.policy, &safe, chain_id, &session.data)?;
    let signed: Vec<EvmAddress> = reviewed
        .signatures
        .iter()
        .map(|(signer, _)| *signer)
        .collect();
    let data = safe::session_data(
        &safe,
        chain_id,
        &session.policy,
        &reviewed.tx,
        &reviewed.signatures,
    );
    let digest = format!("0x{}", hex::encode(reviewed.hash));
    // The calls the Safe makes to itself with data are the change's.
    let pays = |call: &&SafeTx| call.to != safe || call.data.is_empty();
    Ok(SessionReview {
        change: reviewed
            .change
            .as_ref()
            .map(|after| policy_change(&session.policy, after)),
        transaction_id: digest.clone(),
        digest,
        threshold: session.policy.threshold,
        signers: signers(&session.policy, &signed),
        inputs: Vec::new(),
        outputs: reviewed
            .tx
            .calls()?
            .iter()
            .filter(pays)
            .flat_map(|call| outputs(wallet.chain_id, &safe, call))
            .collect(),
        // The executing owner pays the gas, outside the Safe: its own
        // transaction's review states it.
        fee: "0".into(),
        sequence: Some(reviewed.tx.nonce.to_string()),
        expires_at: None,
        expires_at_height: None,
        complete: reviewed.complete(&session.policy),
        data: serde_json::to_string(&data)?,
    })
}

/// The hash `session`'s owners sign, `0x…`, as [`review`] names it.
pub(super) fn transaction_id(
    wallet: &WalletState,
    session: &SafeSession,
) -> Result<String, SpectraBridgeError> {
    let hash = session
        .data
        .transaction
        .parse()?
        .hash(wallet.chain_id.evm_chain_id()?, &safe_address(wallet)?);
    Ok(format!("0x{}", hex::encode(hash)))
}

/// The call that executes the session's transaction: `execTransaction`
/// on the Safe with the threshold's signatures in owner order, hex.
pub(super) fn finalize(
    wallet: &WalletState,
    session: &SafeSession,
) -> Result<String, SpectraBridgeError> {
    let reviewed = safe::review(
        &session.policy,
        &safe_address(wallet)?,
        wallet.chain_id.evm_chain_id()?,
        &session.data,
    )?;
    if !reviewed.complete(&session.policy) {
        return Err(SpectraBridgeError::invalid(
            "The session does not yet carry enough owners' signatures.",
        ));
    }
    Ok(format!(
        "0x{}",
        hex::encode(
            reviewed
                .tx
                .exec_calldata(&reviewed.signature_bytes(&session.policy))
        )
    ))
}

/// The next nonce of the Safe in `state` that none of the transactions
/// `held` takes.
fn free_nonce(held: &[SafeTx], state: &SafeState) -> u64 {
    held.iter()
        .map(|tx| tx.nonce.saturating_add(1))
        .fold(state.nonce, u64::max)
}

/// A session of `tx`, which no owner has signed, held to what one another
/// owner hands over is.
fn safe_session(
    safe: &EvmAddress,
    chain: Chain,
    policy: SafePolicy,
    tx: &SafeTx,
) -> Result<SessionBody, SpectraBridgeError> {
    let chain_id = chain.evm_chain_id()?;
    let data = safe::session_data(safe, chain_id, &policy, tx, &[]);
    safe::review(&policy, safe, chain_id, &data)?;
    Ok(SessionBody::Safe(Box::new(SafeSession { data, policy })))
}

impl WalletService {
    /// The Safe's state, which two nodes must give alike but for its
    /// balance: that decides nothing the network does not check again, and a
    /// payment to the Safe changes it between two honest answers.
    async fn safe_state(
        &self,
        chain: Chain,
        safe: &EvmAddress,
    ) -> Result<SafeState, SpectraBridgeError> {
        let safe = &safe::address_text(safe);
        self.agreed_evm_read(
            chain,
            EndpointCapability::Verification,
            None,
            |one: &SafeState, other| {
                let balance_wei = other.balance_wei;
                SafeState {
                    balance_wei,
                    ..one.clone()
                } == *other
            },
            |node| async move { node.fetch_safe(safe).await },
        )
        .await
    }

    /// The Safe's state and policy now, refused unless it is still the
    /// policy `session` was built under.
    async fn safe_unchanged(
        &self,
        wallet: &WalletState,
        session: &SafeSession,
    ) -> Result<SafeState, SpectraBridgeError> {
        let state = self
            .safe_state(wallet.chain_id, &safe_address(wallet)?)
            .await?;
        let now = safe::policy(&state)?;
        let built = &session.policy;
        let changed = if now.owners != built.owners {
            "The Safe's owners changed since this session was built; build it again."
        } else if now.threshold != built.threshold {
            "The Safe's threshold changed since this session was built; build it again."
        } else if now.version != built.version {
            "The Safe's version changed since this session was built; build it again."
        } else {
            return Ok(state);
        };
        Err(SpectraBridgeError::invalid(changed))
    }

    /// The nonce `wallet`'s Safe runs next.
    pub(super) async fn safe_next_nonce(
        &self,
        wallet: &WalletState,
    ) -> Result<u64, SpectraBridgeError> {
        let state = self
            .safe_state(wallet.chain_id, &safe_address(wallet)?)
            .await?;
        // A contract that is no Safe has no nonce to go by.
        safe::policy(&state)?;
        Ok(state.nonce)
    }

    pub(super) async fn safe_account(
        &self,
        wallet: &WalletState,
    ) -> Result<MultisigAccount, SpectraBridgeError> {
        let safe = safe_address(wallet)?;
        let state = self.safe_state(wallet.chain_id, &safe).await?;
        let policy = safe::policy(&state)?;
        Ok(MultisigAccount {
            wallet_id: wallet.id.clone(),
            chain: wallet.chain_id,
            scheme: MultisigScheme::Safe,
            address: safe::address_text(&safe),
            permissions: vec![MultisigPermission {
                name: permission_name(&policy),
                threshold: policy.threshold,
                signers: signers(&policy, &[]),
                covers: Vec::new(),
            }],
            warnings: safe::warnings(&state),
            submission: MultisigScheme::Safe.submission(),
            pays_tokens: MultisigScheme::Safe.pays_tokens(),
            signer_rules: MultisigScheme::Safe.signer_rules(),
            signer_sets: Vec::new(),
            signer_wallet_ids: Vec::new(),
        })
    }

    /// A Safe transaction paying `spend`, the network's coin or a token,
    /// from the Safe at the next nonce no session holds, one whose execution
    /// is on its way included.
    pub(super) async fn create_safe(
        &self,
        wallet: &WalletState,
        spend: &MultisigSpend,
    ) -> Result<SessionBody, SpectraBridgeError> {
        let chain = wallet.chain_id;
        let safe = safe_address(wallet)?;
        let to = spend.to_address.trim();
        if !crate::send::flow::is_valid_send_address(chain, to.to_string()) {
            return Err(SpectraBridgeError::refused(
                "Not an address on %@: %@",
                [chain.chain_display_name(), to],
            ));
        }
        let token = self.spend_token(wallet, spend).await?;
        let places = token
            .as_ref()
            .map_or(u32::from(chain.native_decimals()), |token| token.decimals);
        let amount = crate::amount::decimal::to_units(spend.amount.trim(), places)
            .filter(|amount| *amount > 0)
            .ok_or_else(|| SpectraBridgeError::invalid("Invalid amount"))?;
        let to = safe::parse_address(to)?;
        let state = self.safe_state(chain, &safe).await?;
        let policy = safe::policy(&state)?;
        let held = self.safe_transactions(wallet).await?;
        let nonce = free_nonce(&held, &state);
        // What the sessions the Safe has still to run take of the same asset.
        let committed = |taken: &dyn Fn(&SafeTx) -> u128| {
            held.iter()
                .filter(|tx| tx.nonce >= state.nonce)
                .flat_map(|tx| tx.calls().unwrap_or_default())
                .map(|call| taken(&call))
                .fold(0, u128::saturating_add)
        };
        let tx = match &token {
            None => {
                let committed = committed(&|call| u128::try_from(&call.value).unwrap_or(u128::MAX));
                if state.balance_wei < amount.saturating_add(committed) {
                    return Err(SendError::insufficient_funds().into());
                }
                SafeTx::call(to, amount, Vec::new(), nonce)
            }
            Some(token) => {
                let contract = safe::parse_address(&token.contract)?;
                let data =
                    crate::send::evm::encode_erc20_transfer(&safe::address_text(&to), amount)?;
                let needed =
                    amount.saturating_add(committed(&|call| token_sent(&safe, &contract, call)));
                let tx = SafeTx::call(contract, 0, data, nonce);
                self.check_safe_transfer(chain, &safe, &tx, token.decimals, needed)
                    .await?;
                tx
            }
        };
        safe_session(&safe, chain, policy, &tx)
    }

    /// Refuse the token transfer `tx` where a single key's would be: the
    /// contract states other decimals than `places`, which its amount was
    /// scaled by; the Safe holds less than `needed` of it; or the contract,
    /// called by the Safe, refuses it. A Safe's transaction succeeds even
    /// where the contract only answers that the transfer did not.
    async fn check_safe_transfer(
        &self,
        chain: Chain,
        safe: &EvmAddress,
        tx: &SafeTx,
        places: u32,
        needed: u128,
    ) -> Result<(), SpectraBridgeError> {
        let (holder, contract) = (&safe::address_text(safe), &safe::address_text(&tx.to));
        let stated = self
            .token_decimals(chain, contract, crate::service::MetadataRead::Fresh)
            .await?;
        if u32::from(stated) != places {
            return Err(SpectraBridgeError::failure(
                "Token decimals do not match the selected network",
            ));
        }
        let covered = self
            .agreed_evm_read(
                chain,
                EndpointCapability::TokenBalance,
                None,
                |one: &bool, other| one == other,
                |node| async move {
                    let held = node.fetch_erc20_balance_of(contract, holder).await?;
                    Ok::<_, crate::api::error::ApiError>(held >= needed)
                },
            )
            .await?;
        if !covered {
            return Err(SendError::insufficient_funds().into());
        }
        let data = &tx.data;
        let answer = self
            .agreed_evm_read(
                chain,
                EndpointCapability::Verification,
                None,
                |one: &Option<Vec<u8>>, other| one == other,
                |node| async move { node.fetch_answer(holder, contract, data).await },
            )
            .await?;
        // A token written before the standard settled answers nothing.
        let mut yes = [0u8; 32];
        yes[31] = 1;
        if answer.is_none_or(|answer| !answer.is_empty() && answer != yes) {
            return Err(SpectraBridgeError::invalid(
                "The token contract refuses this transfer: sent, it would fail and still burn its fee.",
            ));
        }
        Ok(())
    }

    /// A session making `set` the Safe's owners and threshold, at the next
    /// nonce no session holds: the calls that take it there
    /// ([`safe::owner_changes`]), more than one of them as a batch.
    pub(super) async fn create_safe_change(
        &self,
        wallet: &WalletState,
        change: &MultisigSignerChange,
        set: Option<SignerSet>,
    ) -> Result<SessionBody, SpectraBridgeError> {
        let chain = wallet.chain_id;
        let safe = safe_address(wallet)?;
        let set = set
            .ok_or_else(|| SpectraBridgeError::invalid("The account needs at least one signer."))?;
        let owners: Vec<EvmAddress> = set
            .signers
            .iter()
            .map(|(owner, _)| safe::parse_address(owner))
            .collect::<Result<_, _>>()?;
        let state = self.safe_state(chain, &safe).await?;
        let policy = safe::policy(&state)?;
        if let Some(name) = &change.permission
            && *name != permission_name(&policy)
        {
            return Err(SpectraBridgeError::refused(
                "The account has no permission named %@ to change.",
                [name],
            ));
        }
        let nonce = free_nonce(&self.safe_transactions(wallet).await?, &state);
        let calls = safe::owner_changes(&safe, &policy, &owners, set.threshold, nonce)?;
        let tx = match calls.as_slice() {
            [call] => call.clone(),
            calls => {
                let contract = self.safe_batch_contract(chain, &policy).await?;
                SafeTx::batch(contract, calls, nonce)
            }
        };
        safe_session(&safe, chain, policy, &tx)
    }

    /// Keccak-256 of the code at each of `addresses`, hex, `None` where
    /// there is none, which two nodes must give alike.
    async fn evm_code_hashes(
        &self,
        chain: Chain,
        addresses: &[String],
    ) -> Result<Vec<Option<String>>, SpectraBridgeError> {
        let hashes = self
            .agreed_evm_read(
                chain,
                EndpointCapability::Verification,
                None,
                |one: &Vec<Option<[u8; 32]>>, other| one == other,
                |node| async move { node.fetch_code_hashes(addresses).await },
            )
            .await?;
        Ok(hashes
            .into_iter()
            .map(|hash| hash.map(hex::encode))
            .collect())
    }

    /// The official contract `chain` has that runs a batch for a Safe under
    /// `policy`.
    async fn safe_batch_contract(
        &self,
        chain: Chain,
        policy: &SafePolicy,
    ) -> Result<EvmAddress, SpectraBridgeError> {
        let contracts = safe::batch_contracts(&policy.version);
        let addresses: Vec<String> = contracts
            .iter()
            .map(|(address, _)| safe::address_text(address))
            .collect();
        let found = self.evm_code_hashes(chain, &addresses).await?;
        contracts
            .iter()
            .zip(found)
            .find(|((_, official), found)| found.as_deref() == Some(*official))
            .map(|((address, _), _)| *address)
            .ok_or_else(|| {
                SpectraBridgeError::refused(
                    "This change takes several calls, and %@ has none of Safe's own contracts that run them as one: change one owner at a time.",
                    [chain.chain_display_name()],
                )
            })
    }

    /// The transactions the wallet's sessions hold.
    async fn safe_transactions(
        &self,
        wallet: &WalletState,
    ) -> Result<Vec<SafeTx>, SpectraBridgeError> {
        Ok(self
            .safe_sessions(wallet)
            .await?
            .iter()
            .filter_map(|session| session.data.transaction.parse().ok())
            .collect())
    }

    async fn safe_sessions(
        &self,
        wallet: &WalletState,
    ) -> Result<Vec<SafeSession>, SpectraBridgeError> {
        Ok(self
            .multisig_stored_for_wallet(&wallet.id)
            .await?
            .into_iter()
            .flatten()
            .filter_map(|stored| match stored.body {
                SessionBody::Safe(session) => Some(*session),
                _ => None,
            })
            .collect())
    }

    /// A Safe transaction another owner wrote, refused unless it is this
    /// Safe's under its policy now, its nonce not yet used. A copy of a
    /// transaction an open session holds joins it.
    pub(super) async fn import_safe(
        &self,
        wallet: &WalletState,
        open: Vec<StoredSession>,
        data: &str,
    ) -> Result<StoredSession, SpectraBridgeError> {
        let chain = wallet.chain_id;
        let safe = safe_address(wallet)?;
        let chain_id = chain.evm_chain_id()?;
        let imported: SafeSessionData = serde_json::from_str(data)
            .map_err(|_| SpectraBridgeError::invalid("Not a Safe transaction."))?;
        let state = self.safe_state(chain, &safe).await?;
        let policy = safe::policy(&state)?;
        let reviewed = safe::review(&policy, &safe, chain_id, &imported)?;
        if reviewed.tx.nonce < state.nonce {
            return Err(SpectraBridgeError::invalid(
                "This Safe transaction's nonce was already used.",
            ));
        }
        for mut stored in open {
            let SessionBody::Safe(session) = &stored.body else {
                continue;
            };
            let held = safe::review(&session.policy, &safe, chain_id, &session.data)?;
            if held.hash != reviewed.hash {
                continue;
            }
            let mut signatures = held.signatures;
            for (signer, signature) in reviewed.signatures {
                if signatures.iter().all(|(known, _)| *known != signer) {
                    signatures.push((signer, signature));
                }
            }
            signatures.sort_by_key(|(owner, _)| *owner);
            stored.body = SessionBody::Safe(Box::new(SafeSession {
                data: safe::session_data(&safe, chain_id, &policy, &held.tx, &signatures),
                policy,
            }));
            stored.next_nonce = Some(state.nonce);
            return Ok(stored);
        }
        let mut stored = StoredSession::new(
            wallet,
            SessionBody::Safe(Box::new(SafeSession {
                data: safe::session_data(
                    &safe,
                    chain_id,
                    &policy,
                    &reviewed.tx,
                    &reviewed.signatures,
                ),
                policy,
            })),
        );
        stored.next_nonce = Some(state.nonce);
        Ok(stored)
    }

    /// An owner wallet on the Safe's network and its key: refused for a
    /// wallet that is no owner, holds no key, or is on another network.
    async fn safe_owner_key(
        &self,
        wallet: &WalletState,
        policy: &SafePolicy,
        owner_wallet_id: &str,
        password: Option<&str>,
    ) -> Result<(EvmAddress, Zeroizing<Vec<u8>>), SpectraBridgeError> {
        let owner = self.stored_wallet(owner_wallet_id).await?;
        if owner.chain_id != wallet.chain_id {
            return Err(SpectraBridgeError::refused(
                "%@ is not on %@.",
                [owner.name.as_str(), wallet.chain_id.chain_display_name()],
            ));
        }
        let identity = self
            .resolve_send_identity(wallet.chain_id, owner_wallet_id, password)
            .await?;
        let address = safe::parse_address(&identity.from_address)?;
        if !policy.owners.contains(&safe::address_text(&address)) {
            return Err(SpectraBridgeError::refused(
                "%@ is not one of the Safe's owners.",
                [owner.name.as_str()],
            ));
        }
        Ok((
            address,
            Zeroizing::new(hex::decode(identity.private_key_hex.as_str())?),
        ))
    }

    /// Sign the session's transaction as the owner `signer_wallet_id`, the
    /// Safe read again first: its policy unchanged and the nonce not yet
    /// used.
    pub(super) async fn sign_safe(
        &self,
        wallet: &WalletState,
        stored: &mut StoredSession,
        signer_wallet_id: Option<String>,
        password: Option<zeroize::Zeroizing<String>>,
    ) -> Result<(), SpectraBridgeError> {
        let SessionBody::Safe(session) = &stored.body else {
            return Err(SpectraBridgeError::failure("not a Safe session"));
        };
        let signer_wallet_id = signer_wallet_id
            .ok_or_else(|| SpectraBridgeError::invalid("Name the owner wallet that signs."))?;
        let safe = safe_address(wallet)?;
        let chain_id = wallet.chain_id.evm_chain_id()?;
        let state = self.safe_unchanged(wallet, session).await?;
        let reviewed = safe::review(&session.policy, &safe, chain_id, &session.data)?;
        if reviewed.tx.nonce < state.nonce {
            return Err(SpectraBridgeError::invalid(
                "This Safe transaction's nonce was already used.",
            ));
        }
        let (owner, key) = self
            .safe_owner_key(
                wallet,
                &session.policy,
                &signer_wallet_id,
                password.as_deref().map(String::as_str),
            )
            .await?;
        if reviewed
            .signatures
            .iter()
            .any(|(signer, _)| *signer == owner)
        {
            return Err(SpectraBridgeError::invalid(
                "This owner already signed the session.",
            ));
        }
        let signature = safe::sign(&reviewed.hash, &key)?;
        if safe::recover_signer(&reviewed.hash, &signature)? != owner {
            return Err(SpectraBridgeError::failure("signature does not recover"));
        }
        let mut signatures = reviewed.signatures;
        signatures.push((owner, signature));
        signatures.sort_by_key(|(owner, _)| *owner);
        stored.body = SessionBody::Safe(Box::new(SafeSession {
            data: safe::session_data(&safe, chain_id, &session.policy, &reviewed.tx, &signatures),
            policy: session.policy.clone(),
        }));
        stored.next_nonce = Some(state.nonce);
        Ok(())
    }

    /// The transactions this device submitted to execute Safe transactions,
    /// each by the hash of what it executes: on their way, or done. One that
    /// failed, or whose place another took, executed nothing.
    pub(super) async fn safe_executions(
        &self,
    ) -> Result<HashMap<String, String>, SpectraBridgeError> {
        let db = self.bound_database().await?;
        let sends =
            tokio::task::spawn_blocking(move || crate::wallet_db::safe_executions(&db)).await??;
        let mut executions = HashMap::new();
        for send in sends {
            let failed = self.history_record(&send.id).await?.is_some_and(|record| {
                record.status == crate::store::wallet_domain::TransactionStatus::Failed
            });
            if !failed {
                executions.entry(send.executed).or_insert(send.hash);
            }
        }
        Ok(executions)
    }

    /// `stored`'s transaction, once the Safe would run it now: refused
    /// where an execution of it is on its way, where the Safe, read again,
    /// has other owners, another threshold or another next nonce than it was
    /// signed for, and short of the owners' signatures.
    async fn executable_safe(
        &self,
        wallet: &WalletState,
        stored: &StoredSession,
    ) -> Result<SafeReview, SpectraBridgeError> {
        let SessionBody::Safe(session) = &stored.body else {
            return Err(SpectraBridgeError::invalid(
                "Only a Safe's session is executed by one of its owners; submit this one.",
            ));
        };
        if stored.submitted_txid.is_some() {
            return Err(SpectraBridgeError::invalid(
                "This session was already submitted.",
            ));
        }
        let state = self.safe_unchanged(wallet, session).await?;
        let reviewed = safe::review(
            &session.policy,
            &safe_address(wallet)?,
            wallet.chain_id.evm_chain_id()?,
            &session.data,
        )?;
        if !reviewed.complete(&session.policy) {
            return Err(SpectraBridgeError::invalid(
                "The session does not yet carry enough owners' signatures.",
            ));
        }
        if reviewed.tx.nonce < state.nonce {
            return Err(SpectraBridgeError::invalid(
                "This Safe transaction's nonce was already used.",
            ));
        }
        if reviewed.tx.nonce > state.nonce {
            return Err(SpectraBridgeError::refused(
                "The Safe runs nonce %@ next; execute its earlier transactions first.",
                [state.nonce],
            ));
        }
        Ok(reviewed)
    }

    /// Before an execution is signed, and before it is first broadcast: the
    /// Safe would still run it ([`Self::executable_safe`]). Before a
    /// deployment is, the factory would still make it
    /// ([`Self::deployable_safe`]).
    pub(in crate::service) async fn validate_safe_execution(
        &self,
        stored: &StoredSend,
    ) -> Result<(), SpectraBridgeError> {
        match &stored.view.operation {
            Some(WalletOperation::ExecuteSafe { session_id, .. }) => {
                let session = self.multisig_load(session_id).await?;
                let (wallet, _) = self.multisig_wallet(&session.wallet_id).await?;
                self.executable_safe(&wallet, &session).await?;
                Ok(())
            }
            Some(WalletOperation::DeploySafe {
                owners, threshold, ..
            }) => {
                let chain = stored.view.chain_id;
                let deployment = SafeDeployment::new(chain.evm_chain_id()?, owners, *threshold)?;
                self.deployable_safe(chain, &stored.view.sender, &deployment)
                    .await
            }
            _ => Ok(()),
        }
    }

    /// Refuse `deployment` where Safe's factory would not make it at its
    /// address, called by `deployer`: a network that has not the official
    /// contracts, their code compared, or that has the Safe already.
    async fn deployable_safe(
        &self,
        chain: Chain,
        deployer: &str,
        deployment: &SafeDeployment,
    ) -> Result<(), SpectraBridgeError> {
        let address = deployment.address();
        let contracts = deployment.contracts();
        let mut addresses = vec![safe::address_text(&address)];
        addresses.extend(
            contracts
                .iter()
                .map(|contract| safe::address_text(&contract.address())),
        );
        let found = self.evm_code_hashes(chain, &addresses).await?;
        let Some((held, found)) = found.split_first() else {
            return Err(SpectraBridgeError::failure("no code was read"));
        };
        if held.is_some() {
            return Err(SpectraBridgeError::refused(
                "The Safe first set up with these owners and this threshold is already deployed, at %@. Name the owners in another order to deploy another.",
                [&addresses[0]],
            ));
        }
        if found.len() != contracts.len()
            || contracts
                .iter()
                .zip(found)
                .any(|(contract, found)| found.as_deref() != Some(contract.code_hash))
        {
            return Err(SpectraBridgeError::refused(
                "%@ does not have the official Safe %@ contracts, so Spectra deploys no Safe there.",
                [chain.chain_display_name(), safe::DEPLOYED_VERSION],
            ));
        }
        let (factory, calldata) = (
            &safe::address_text(&safe::PROXY_FACTORY.address()),
            &deployment.calldata(),
        );
        let answer = self
            .agreed_evm_read(
                chain,
                EndpointCapability::Verification,
                None,
                |one: &Option<Vec<u8>>, other| one == other,
                |node| async move { node.fetch_answer(deployer, factory, calldata).await },
            )
            .await?;
        if answer
            .as_deref()
            .and_then(crate::api::evm_safe::answered_address)
            != Some(address)
        {
            return Err(SpectraBridgeError::refused(
                "Safe's factory would not deploy this Safe at %@, the address its owners and threshold give it.",
                [&addresses[0]],
            ));
        }
        Ok(())
    }

    /// The artifact [`Self::build_safe_deployment`] answers.
    async fn build_deployment(
        &self,
        deployer_wallet_id: &str,
        owners: Vec<String>,
        threshold: u64,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let deployer = self.stored_wallet(deployer_wallet_id).await?;
        let chain = deployer.chain_id;
        if !chain.deploys_safes() {
            return Err(SpectraBridgeError::refused(
                "Spectra does not deploy a Safe on %@.",
                [chain.chain_display_name()],
            ));
        }
        if deployer.is_watch_only() {
            return Err(SpectraBridgeError::invalid(
                "a watch-only wallet cannot send",
            ));
        }
        let rules = MultisigScheme::Safe
            .signer_rules()
            .ok_or_else(|| SpectraBridgeError::failure("a Safe has rules for its owners"))?;
        let asked = MultisigSignerChange {
            permission: None,
            signers: owners
                .into_iter()
                .map(|signer| MultisigSignerWeight { signer, weight: 1 })
                .collect(),
            threshold,
            high_threshold: None,
            expires_in_secs: None,
        };
        let set = checked(chain, &rules, &asked)?
            .ok_or_else(|| SpectraBridgeError::invalid("The account needs at least one signer."))?;
        let owners: Vec<String> = set.signers.into_iter().map(|(owner, _)| owner).collect();
        let deployment = SafeDeployment::new(chain.evm_chain_id()?, &owners, set.threshold)?;
        let sender = safe::address_text(&safe_address(&deployer)?);
        self.deployable_safe(chain, &sender, &deployment).await?;

        let owners = deployment.owners();
        let signs_here = self
            .app_state()
            .await
            .wallets
            .iter()
            .filter(|wallet| wallet.chain_id.is_evm() && !wallet.is_watch_only())
            .filter_map(|wallet| wallet.address.as_deref())
            .any(|own| owners.iter().any(|owner| owner.eq_ignore_ascii_case(own)));
        let warnings = if signs_here {
            Vec::new()
        } else {
            vec![ReviewWarning::NoOwnerHere]
        };

        let factory = safe::address_text(&safe::PROXY_FACTORY.address());
        let overrides = crate::send::evm::EvmSendOverrides {
            nonce: Some(self.next_send_nonce(chain, &sender).await?),
            ..Default::default()
        };
        let client = self.evm_build_client(chain).await?;
        let prepared = crate::send::evm::prepare_transfer(
            &client,
            &sender,
            &factory,
            0,
            &deployment.calldata(),
            &overrides,
        )
        .await?;
        self.validate_evm_funds(chain, &sender, &prepared).await?;
        let mut request = super::coin_request(deployer_wallet_id, chain, factory);
        request.amount_str = "0".into();
        self.save_prepared_send(NewArtifact {
            sender,
            asset: chain.coin_symbol().into(),
            symbol: chain.coin_symbol().into(),
            staking: None,
            operation: Some(WalletOperation::DeploySafe {
                safe: safe::address_text(&deployment.address()),
                owners,
                threshold: set.threshold,
                version: safe::DEPLOYED_VERSION.into(),
            }),
            review: SendArtifactReview {
                warnings,
                ..Default::default()
            },
            signing_payload_hex: hex::encode(prepared.signing_payload()?),
            request,
            prepared: PreparedPayload::Evm(prepared),
        })
        .await
    }

    /// Watch the Safe a deployment makes, as a wallet of its own named for
    /// it, unless one watches it already. Its address is the one core derived
    /// from the owners and threshold, so nobody types it.
    pub(in crate::service) async fn watch_deployed_safe(
        &self,
        chain: Chain,
        safe: &str,
    ) -> Result<(), SpectraBridgeError> {
        let wallets = self.app_state().await.wallets;
        if wallets.iter().any(|wallet| {
            wallet
                .address_on(chain)
                .is_some_and(|held| held.eq_ignore_ascii_case(safe))
        }) {
            return Ok(());
        }
        let name = std::iter::once("Safe".to_string())
            .chain((2..).map(|number| format!("Safe {number}")))
            .find(|name| wallets.iter().all(|wallet| wallet.name != *name))
            .ok_or_else(|| SpectraBridgeError::failure("Wallet names exhausted"))?;
        self.import_wallets(WalletImportCommit {
            password: None,
            request: WalletImportRequest {
                wallet_name: name,
                chain,
                kind: WalletImportKind::WatchAddresses {
                    addresses: vec![safe.to_string()],
                },
            },
            derivation_path: None,
            derivation_overrides: Default::default(),
            seed_phrase: None,
            private_key: None,
            restore_height: None,
            named_account: None,
            ton_wallet_version: None,
            upgrade_wallet_id: None,
            created: false,
        })
        .await?;
        Ok(())
    }

    /// The artifact [`Self::build_safe_execution`] answers.
    async fn build_execution(
        &self,
        session_id: &str,
        executor_wallet_id: &str,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let session = self.multisig_load(session_id).await?;
        let (wallet, _) = self.multisig_wallet(&session.wallet_id).await?;
        // One that cannot be reviewed is refused.
        let shown = self.multisig_view(&wallet, &session).await?;
        let reviewed = self.executable_safe(&wallet, &session).await?;
        let chain = wallet.chain_id;
        let executor = self.stored_wallet(executor_wallet_id).await?;
        if executor.chain_id != chain {
            return Err(SpectraBridgeError::refused(
                "%@ is not on %@.",
                [executor.name.as_str(), chain.chain_display_name()],
            ));
        }
        if executor.is_watch_only() {
            return Err(SpectraBridgeError::invalid(
                "a watch-only wallet cannot send",
            ));
        }
        let sender = safe::address_text(&safe_address(&executor)?);
        if shown.signers.iter().all(|owner| owner.signer != sender) {
            return Err(SpectraBridgeError::refused(
                "%@ is not one of the Safe's owners.",
                [executor.name.as_str()],
            ));
        }
        let safe = safe::address_text(&safe_address(&wallet)?);
        let SessionBody::Safe(body) = &session.body else {
            return Err(SpectraBridgeError::failure("not a Safe session"));
        };
        let calldata = reviewed
            .tx
            .exec_calldata(&reviewed.signature_bytes(&body.policy));
        let overrides = crate::send::evm::EvmSendOverrides {
            nonce: Some(self.next_send_nonce(chain, &sender).await?),
            ..Default::default()
        };
        let client = self.evm_build_client(chain).await?;
        let prepared =
            crate::send::evm::prepare_transfer(&client, &sender, &safe, 0, &calldata, &overrides)
                .await?;
        self.validate_evm_funds(chain, &sender, &prepared).await?;
        // What the fee is out of proportion to is what the Safe pays: the
        // executing transaction itself sends nothing.
        let warning = super::fee_warning(
            &*self.wallet_state.read().await,
            &wallet,
            &shown.outputs,
            &prepared.maximum_fee_wei()?.to_string(),
        );
        let review = SendArtifactReview {
            warnings: warning.into_iter().collect(),
            ..Default::default()
        };
        let mut request = super::coin_request(executor_wallet_id, chain, safe.clone());
        request.amount_str = "0".into();
        self.save_prepared_send(NewArtifact {
            sender,
            asset: chain.coin_symbol().into(),
            symbol: chain.coin_symbol().into(),
            staking: None,
            operation: Some(WalletOperation::ExecuteSafe {
                session_id: session.id,
                safe,
                transaction: shown.transaction_id,
                nonce: reviewed.tx.nonce,
                changes_signers: shown.change.is_some(),
            }),
            review,
            signing_payload_hex: hex::encode(prepared.signing_payload()?),
            request,
            prepared: PreparedPayload::Evm(prepared),
        })
        .await
    }
}

/// What is said of an open session, and whether it takes signatures, where
/// its Safe runs the nonce `next`.
pub(super) fn queued(
    session: &SafeSession,
    next: Option<u64>,
) -> (Option<LocalizableMessage>, bool) {
    let nonce = session.data.transaction.parse().ok().map(|tx| tx.nonce);
    match (nonce, next) {
        (Some(nonce), Some(next)) if nonce < next => (
            Some(LocalizableMessage::sentence(
                "The Safe already ran a transaction at this session's nonce, this one or another in its place, so it can no longer run. Check what the Safe paid before paying again.",
            )),
            false,
        ),
        (Some(nonce), Some(next)) if nonce > next => (
            Some(LocalizableMessage::new(
                "The Safe runs nonce %@ next: its earlier transactions run before this one can.",
                [next],
            )),
            true,
        ),
        _ => (None, true),
    }
}

/// Why a Safe's session is not submitted as it is.
pub(super) fn refuse_submission() -> SpectraBridgeError {
    SpectraBridgeError::invalid(
        "One of the Safe's owners executes this in a transaction of its own; build the execution and review its fee.",
    )
}

#[uniffi::export(async_runtime = "tokio")]
impl WalletService {
    /// The transaction in which the owner `executor_wallet_id` executes the
    /// Safe session `session_id`, once enough owners signed and the Safe,
    /// read again, would run it: prepared and stored like any send, its
    /// review stating the most its gas costs that owner, to be signed and
    /// broadcast through the same stages.
    pub async fn build_safe_execution(
        &self,
        session_id: String,
        executor_wallet_id: String,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            this.build_execution(&session_id, &executor_wallet_id).await
        })
        .await
    }

    /// The transaction in which `deployer_wallet_id`, a wallet of any EVM
    /// network but zkSync's and an owner or not, deploys a new Safe there
    /// that `owners` hold, `threshold` of them signing for it: prepared and
    /// stored like any send, to be reviewed, signed and broadcast through
    /// the same stages. The Safe's address, which the operation names,
    /// follows from the network, the owners in the order given and the
    /// threshold; the wallet that watches it is added when a node first takes
    /// the transaction, and is the Safe's account once this confirms.
    pub async fn build_safe_deployment(
        &self,
        deployer_wallet_id: String,
        owners: Vec<String>,
        threshold: u64,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            this.build_deployment(&deployer_wallet_id, owners, threshold)
                .await
        })
        .await
    }
}

#[cfg(test)]
#[path = "../tests/multisig_safe.rs"]
mod tests;
