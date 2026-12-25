//! A Safe's sessions: a `SafeTx` and its owners' signatures, kept with the
//! policy (version, owners, threshold) the Safe held when the session was
//! built. The Safe is read again before an owner signs and before an owner
//! executes, and a session built under owners or a threshold the Safe no
//! longer has is refused rather than signed. Executing is an owner's own
//! transaction calling `execTransaction`, which that owner's wallet pays
//! the gas for: it is built, reviewed, signed and broadcast through the
//! ordinary send stages under its own operation
//! ([`WalletOperation::ExecuteSafe`]), and the session keeps no trace of it.
//! Which execution of a session is on its way or done is read from those
//! sends, so one that failed, or that a cancellation replaced, leaves the
//! session to be executed again.
//!
//! An execution whose call fails is a failed transaction. The Safe reverts
//! with `GS013` when the call fails and both `safeTxGas` and `gasPrice` are
//! zero, as [`safe::review`] holds every session to; it emits
//! `ExecutionFailure` in a transaction that succeeds only where one is not.
use super::*;
use super::{
    MultisigAccount, MultisigOutput, MultisigPermission, MultisigScheme, MultisigSigner,
    MultisigSpend, SessionBody, SessionReview, StoredSession,
};
use crate::api::evm_approvals::{NEVER_LAPSES, SEL_PERMIT2_APPROVE};
use crate::api::evm_safe::{EvmAddress, SafeState};
use crate::error::LocalizableMessage;
use crate::send::safe::{self, SafePolicy, SafeReview, SafeSessionData, SafeTx};
use crate::send::stages::{
    NewArtifact, PreparedPayload, SendArtifact, SendArtifactReview, StoredSend, WalletOperation,
};
use crate::store::state::WalletState;
use zeroize::Zeroizing;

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

/// `data`'s selector and its `N` argument words, or `None` where it is any
/// other length: what a contract makes of bytes missing or left over is its
/// own to say.
fn arguments<const N: usize>(data: &[u8]) -> Option<([u8; 4], [&[u8]; N])> {
    let (selector, words) = data.split_first_chunk::<4>()?;
    let words: Vec<&[u8]> = words.chunks(32).collect();
    (data.len() == 4 + N * 32).then_some((*selector, words.try_into().ok()?))
}

/// The address an argument word holds, or `None` where its upper bytes are
/// not zero.
fn address_argument(word: &[u8]) -> Option<EvmAddress> {
    let (padding, address) = word.split_at(12);
    if padding.iter().any(|byte| *byte != 0) {
        return None;
    }
    address.try_into().ok()
}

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
    Ok(SessionReview {
        transaction_id: digest.clone(),
        digest,
        threshold: session.policy.threshold,
        signers: signers(&session.policy, &signed),
        inputs: Vec::new(),
        outputs: reviewed
            .tx
            .calls()?
            .iter()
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
                name: format!("Safe {}", policy.version),
                threshold: policy.threshold,
                signers: signers(&policy, &[]),
                covers: Vec::new(),
            }],
            warnings: safe::warnings(&state),
            submission: MultisigScheme::Safe.submission(),
            signer_wallet_ids: Vec::new(),
        })
    }

    /// A Safe transaction paying `spend` from the Safe at the next nonce no
    /// session holds, one whose execution is on its way included.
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
        let value = crate::amount::decimal::to_units(
            spend.amount.trim(),
            u32::from(chain.native_decimals()),
        )
        .filter(|value| *value > 0)
        .ok_or_else(|| SpectraBridgeError::invalid("Invalid amount"))?;
        let state = self.safe_state(chain, &safe).await?;
        let policy = safe::policy(&state)?;
        let held = self.safe_sessions(wallet).await?;
        let committed: u128 = held
            .iter()
            .filter_map(|session| session.data.transaction.parse().ok())
            .filter(|tx| tx.nonce >= state.nonce)
            .flat_map(|tx| tx.calls().unwrap_or_default())
            .filter_map(|call| u128::try_from(&call.value).ok())
            .fold(0, u128::saturating_add);
        if state.balance_wei < value.saturating_add(committed) {
            return Err(crate::send::error::SendError::insufficient_funds().into());
        }
        let nonce = held
            .iter()
            .filter_map(|session| session.data.transaction.parse().ok())
            .map(|tx| tx.nonce + 1)
            .fold(state.nonce, u64::max);
        let tx = SafeTx::call(safe::parse_address(to)?, value, Vec::new(), nonce);
        Ok(SessionBody::Safe(Box::new(SafeSession {
            data: safe::session_data(&safe, chain.evm_chain_id()?, &policy, &tx, &[]),
            policy,
        })))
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
    /// Safe would still run it ([`Self::executable_safe`]).
    pub(in crate::service) async fn validate_safe_execution(
        &self,
        stored: &StoredSend,
    ) -> Result<(), SpectraBridgeError> {
        let Some(WalletOperation::ExecuteSafe { session_id, .. }) = &stored.view.operation else {
            return Ok(());
        };
        let session = self.multisig_load(session_id).await?;
        let (wallet, _) = self.multisig_wallet(&session.wallet_id).await?;
        self.executable_safe(&wallet, &session).await?;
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
}

#[cfg(test)]
#[path = "../tests/multisig_safe.rs"]
mod tests;
