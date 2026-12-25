//! TON: building, revalidating, signing and expiring its staged
//! transactions.
use super::protocols::{StagedAmount, protocol_u64, require_reviewed_fee};
use super::*;
use crate::api::error::ApiError;
use crate::send::payload::SignedPayload;
use crate::send::payment_memo::PaymentMemo;
use crate::send::preview_types::SendPreview;
use base64::{Engine, engine::general_purpose::STANDARD};

/// How many seconds past a message's `valid_until` both this device's clock
/// and the account state a node answers from must be before the message is
/// taken as never applied: time for the indexer, asked next, to list one
/// that ran in the last blocks that could take it.
const UNLANDED_MARGIN_SECS: u64 = 60;

/// The nanotons a jetton transfer attaches for the jetton wallets it runs
/// through. What they do not use comes back, so this is the most they cost.
const JETTON_ATTACHED_NANOTONS: u64 = 100_000_000;

/// The masterchain's message prices, config param 24, in nanotons: for a
/// message, and for each cell and bit of it past its root cell. A message to
/// a masterchain account is forwarded at them, whichever chain it is sent
/// from (`prepare_action_phase` in `ton-blockchain/ton`).
const MASTERCHAIN_LUMP_PRICE: u128 = 10_000_000;
const MASTERCHAIN_CELL_PRICE: u128 = 1_000_000;
const MASTERCHAIN_BIT_PRICE: u128 = 10_000;

/// The most the network takes for a message from the wallet to `paid`, the
/// recipient or the sender's jetton wallet, beside the value it carries: the
/// registry's fee, which covers a message within the basechain and the
/// wallet's own deployment with its first, and for a masterchain account the
/// forwarding of that message at the masterchain's prices.
fn network_fee(
    chain: Chain,
    paid: &str,
    comment: Option<&str>,
) -> Result<u128, SpectraBridgeError> {
    let base = chain
        .static_fee_units()
        .ok_or_else(|| SpectraBridgeError::failure("TON fee unavailable"))?;
    if crate::derivation::ton::parse_ton_address(paid)?.workchain == 0 {
        return Ok(base);
    }
    // A comment may be in a cell of its own: its op and its text.
    let comment = comment.map_or(0, |text| {
        MASTERCHAIN_CELL_PRICE + (32 + 8 * text.len() as u128) * MASTERCHAIN_BIT_PRICE
    });
    Ok(base + MASTERCHAIN_LUMP_PRICE + comment)
}

/// The seqno a wallet account in `state` takes next: 0 before it is
/// deployed, and after that the one its data holds, in the layout of the two
/// contracts core signs for. v4R2's data is the seqno, the wallet id, the
/// key and one bit for its plugins; W5's has one bit more, whether
/// signatures are allowed, ahead of the seqno.
fn wallet_seqno(state: &crate::api::toncenter_v2::TonAccountState) -> Result<u32, ApiError> {
    const V4R2_BITS: usize = 32 + 32 + 256 + 1;
    match state.state.as_str() {
        "uninitialized" => return Ok(0),
        "active" => {}
        _ => {
            return Err(ApiError::decode(
                "TON: account is frozen or state is unreadable",
            ));
        }
    }
    let data = crate::derivation::ton::cell_from_boc(&state.data).map_err(ApiError::decode)?;
    let mut data = data.reader();
    match data.remaining_bits() {
        V4R2_BITS => {}
        bits if bits == V4R2_BITS + 1 => {
            data.bit().map_err(ApiError::decode)?;
        }
        _ => return Err(ApiError::decode("TON: not a wallet's data")),
    }
    data.uint(32)
        .map_err(ApiError::decode)?
        .try_into()
        .map_err(ApiError::decode)
}

impl WalletService {
    /// [`network_fee`], for a multisig order's transfer.
    pub(in crate::service) fn ton_network_fee(
        chain: Chain,
        paid: &str,
        comment: Option<&str>,
    ) -> Result<u128, SpectraBridgeError> {
        network_fee(chain, paid, comment)
    }

    /// Recheck a prepared TON transaction against the chain.
    pub(super) async fn validate_ton_state(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<(), SpectraBridgeError> {
        let now = crate::store::now_unix() as u64;
        let PreparedPayload::Ton {
            seqno,
            amount,
            valid_until,
            jetton,
        } = &stored.prepared
        else {
            return Ok(());
        };
        let client = ToncenterV2Client::new(
            self.endpoints_for(
                chain,
                &[
                    EndpointCapability::Verification,
                    EndpointCapability::Balance,
                ],
            )
            .await?,
        );
        if u64::from(*valid_until) <= now
            || client.fetch_seqno(&stored.view.sender).await? != *seqno
        {
            return Err(SpectraBridgeError::failure(
                "TON sequence or expiration changed; build and review again",
            ));
        }
        let value = if let Some(plan) = jetton {
            if stored.request.contract_address.as_deref() != Some(plan.master.as_str()) {
                return Err(SpectraBridgeError::invalid(
                    "Jetton master differs from the reviewed asset",
                ));
            }
            if Some(u32::from(
                self.token_decimals(chain, &plan.master, MetadataRead::Fresh)
                    .await?,
            )) != stored.request.token_decimals
            {
                return Err(SpectraBridgeError::failure(
                    "Jetton precision changed; review again",
                ));
            }
            if ton_transfer_wallet(&client, chain, &stored.view.sender, &plan.master, *amount)
                .await?
                != plan.source_wallet
            {
                return Err(SpectraBridgeError::failure(
                    "Jetton source wallet changed; review again",
                ));
            }
            u128::from(plan.attached_nanotons)
        } else {
            *amount
        };
        let fee = network_fee(
            chain,
            jetton
                .as_ref()
                .map_or(&stored.view.recipient, |plan| &plan.source_wallet),
            PaymentMemo::ton_comment(stored.request.memo.as_ref())?,
        )?;
        if u128::from(client.fetch_balance(&stored.view.sender).await?.nanotons) < value + fee {
            return Err(SpectraBridgeError::failure(
                "Insufficient TON for the reviewed transfer and network fee",
            ));
        }
        Ok(())
    }

    /// A TON or jetton send's quote: what the network takes for the message
    /// ([`network_fee`]) and, for a jetton, what it attaches for the jetton
    /// wallets. `destination` is the resolved recipient, or empty when none
    /// is entered yet, priced as one in the basechain. A jetton's is priced
    /// as a message to a jetton wallet there, where the reference contracts
    /// put them.
    pub(in crate::service) async fn preview_ton_send(
        &self,
        chain: Chain,
        address: &str,
        destination: &str,
        jetton: bool,
        memo: Option<&PaymentMemo>,
    ) -> Result<SendPreview, SpectraBridgeError> {
        let mut preview = self
            .fetch_shared_send_preview(chain, address.to_string())
            .await?;
        // A memo the build refuses is priced as none.
        let comment = PaymentMemo::ton_comment(memo).unwrap_or_default();
        let paid = if jetton || destination.is_empty() {
            address
        } else {
            destination
        };
        let fee = network_fee(chain, paid, comment)?;
        let units =
            |value: u128| crate::amount::decimal::from_units(value, chain.native_decimals().into());
        if jetton {
            preview.estimated_network_fee = units(fee + u128::from(JETTON_ATTACHED_NANOTONS));
            preview.fee_basis = Some(crate::error::LocalizableMessage::sentence(
                "Network estimate and 0.1 TON attached to the jetton wallet",
            ));
        } else {
            let balance = crate::amount::decimal::to_units(
                &preview.spendable_balance,
                chain.native_decimals().into(),
            )
            .ok_or_else(|| SpectraBridgeError::failure("Invalid fee estimate"))?;
            preview.estimated_network_fee = units(fee);
            preview.max_sendable = units(balance.saturating_sub(fee));
        }
        Ok(preview)
    }

    pub(super) async fn prepare_ton(
        &self,
        chain: Chain,
        request: &mut crate::send::SendExecutionRequest,
        sender: &str,
        staged: StagedAmount,
    ) -> Result<PreparedPayload, SpectraBridgeError> {
        let StagedAmount { eps, amount, .. } = staged;
        Ok(match chain.mainnet_counterpart() {
            Chain::Ton => {
                if amount >= 1u128 << 120 {
                    return Err(SpectraBridgeError::invalid(
                        "Jetton amount exceeds 120-bit protocol range",
                    ));
                }
                let client = ToncenterV2Client::new(eps);
                let jetton = if let Some(master) = &request.contract_address {
                    let source_wallet =
                        ton_transfer_wallet(&client, chain, sender, master, amount).await?;
                    Some(crate::send::ton::PreparedJettonTransfer {
                        master: master.clone(),
                        source_wallet,
                        attached_nanotons: JETTON_ATTACHED_NANOTONS,
                    })
                } else {
                    None
                };
                let value = match &jetton {
                    Some(jetton) => jetton.attached_nanotons,
                    None => protocol_u64(amount)?,
                };
                let fee = network_fee(
                    chain,
                    jetton
                        .as_ref()
                        .map_or(&request.to_address, |plan| &plan.source_wallet),
                    PaymentMemo::ton_comment(request.memo.as_ref())?,
                )?;
                let required = u128::from(value) + fee;
                if u128::from(client.fetch_balance(sender).await?.nanotons) < required {
                    return Err(SpectraBridgeError::failure(
                        "Insufficient TON for transfer and network fee",
                    ));
                }
                let cost = fee
                    + jetton
                        .as_ref()
                        .map_or(0, |plan| u128::from(plan.attached_nanotons));
                require_reviewed_fee(chain, request, cost)?;
                request.fee_amount = Some(crate::amount::decimal::from_units(cost, 9));
                let seqno = client.fetch_seqno(sender).await?;
                PreparedPayload::Ton {
                    seqno,
                    amount,
                    // A wallet's first message expires like any other. One
                    // signed with the all-ones expiry stays valid for as
                    // long as the wallet has sent nothing: whoever kept it
                    // could deliver it whenever the address is next funded. A
                    // scanned code that expires sooner is not paid after it.
                    valid_until: u32::try_from(
                        (crate::store::now_unix() as u64 + chain.ton_message_lifetime_secs()?)
                            .min(request.expires_at.unwrap_or(u64::MAX)),
                    )
                    .map_err(|_| SpectraBridgeError::failure("TON expiry overflow"))?,
                    jetton,
                }
            }
            _ => {
                return Err(SpectraBridgeError::failure("Not a TON network"));
            }
        })
    }

    pub(super) async fn sign_staged_ton(
        &self,
        chain: Chain,
        stored: &StoredSend,
        signer: &crate::service::send_identity::ResolvedSendIdentity,
    ) -> Result<(SignedPayload, Option<String>), SpectraBridgeError> {
        let seed = || crate::send::keys::Ed25519Seed::from_hex(&signer.private_key_hex);
        Ok(match &stored.prepared {
            PreparedPayload::Ton {
                seqno,
                amount,
                valid_until,
                jetton,
            } => {
                let key = signer.private_key_array::<32>()?;
                let public = seed()?.public_key();
                // The stored sender names the wallet version this key signs as.
                let wallet = crate::send::ton::TonSigner::for_sender(
                    chain,
                    &stored.view.sender,
                    &key,
                    &public,
                )?;
                let recipient = crate::derivation::ton::parse_ton_address(&stored.view.recipient)?
                    .for_network(chain.is_testnet())?;
                let comment = PaymentMemo::ton_comment(stored.request.memo.as_ref())?;
                let raw = if let Some(plan) = jetton {
                    crate::send::ton::build_jetton_transfer(
                        &wallet,
                        plan,
                        recipient,
                        crate::derivation::ton::parse_ton_address(&stored.view.sender)?
                            .for_network(chain.is_testnet())?,
                        *amount,
                        *seqno,
                        comment,
                        *valid_until,
                    )?
                } else {
                    crate::send::ton::build_transfer_for_address(
                        &wallet,
                        recipient,
                        u64::try_from(*amount).map_err(|_| {
                            SpectraBridgeError::invalid("TON native amount exceeds protocol range")
                        })?,
                        *seqno,
                        comment,
                        *valid_until,
                        3,
                    )?
                };
                let message_hash = STANDARD.encode(crate::derivation::ton::boc_root_hash(&raw)?);
                (
                    SignedPayload::Base64(STANDARD.encode(raw)),
                    Some(message_hash),
                )
            }
            _ => {
                return Err(SpectraBridgeError::failure("Not a TON transaction"));
            }
        })
    }

    /// Whether a signed message that a status read did not find was applied:
    /// once its `valid_until` is [`UNLANDED_MARGIN_SECS`] behind this
    /// device's clock, a verified node's state of the sender's account, of a
    /// block dated that far past `valid_until` too and still holding the
    /// message's seqno ([`wallet_seqno`]), proves its transfer never ran.
    /// Both wallet contracts refuse a message unless `valid_until` is after
    /// the block's time and its seqno is the stored one, which they raise
    /// and commit before they send; the times of the blocks an account is in
    /// never go back. State, seqno and time are one answer, so no lagging
    /// node can pair an old seqno with a new time. Open until
    /// then, and while the wallet holds another seqno.
    pub(in crate::service) async fn ton_unlanded(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<crate::service::pending_status::UnlandedSend, SpectraBridgeError> {
        use crate::service::pending_status::UnlandedSend;
        let PreparedPayload::Ton {
            seqno, valid_until, ..
        } = &stored.prepared
        else {
            return Ok(UnlandedSend::Open);
        };
        self.ton_expired(chain, &stored.view.sender, *seqno, *valid_until)
            .await
    }

    /// [`Self::ton_unlanded`] of a message with no stored send, as a multisig
    /// order's approval is: `sender`'s, taking `seqno` until `valid_until`.
    pub(in crate::service) async fn ton_expired(
        &self,
        chain: Chain,
        sender: &str,
        seqno: u32,
        valid_until: u32,
    ) -> Result<crate::service::pending_status::UnlandedSend, SpectraBridgeError> {
        use crate::service::pending_status::UnlandedSend;
        let closes = u64::from(valid_until).saturating_add(UNLANDED_MARGIN_SECS);
        if crate::store::now_unix() < closes as f64 {
            return Ok(UnlandedSend::Open);
        }
        let nodes = self
            .endpoints_for(chain, &[EndpointCapability::Verification])
            .await?;
        Ok(UnlandedSend::prove(&nodes, |endpoint| async move {
            let (state, time) = ToncenterV2Client::new(Arc::new(vec![endpoint]))
                .fetch_dated_account_state(sender)
                .await?;
            if time < closes {
                return Err(ApiError::rejected(
                    "TON node's account state is not past the message's expiry",
                ));
            }
            if wallet_seqno(&state)? != seqno {
                return Err(ApiError::rejected(
                    "TON wallet's seqno is not the message's",
                ));
            }
            Ok(UnlandedSend::Expired)
        })
        .await?)
    }

    /// Whether a signed TON transaction can no longer land.
    pub(super) async fn ton_signature_expired(
        &self,
        stored: &StoredSend,
    ) -> Result<bool, SpectraBridgeError> {
        let now = crate::store::now_unix();
        Ok(match &stored.prepared {
            PreparedPayload::Ton { valid_until, .. } => now >= f64::from(*valid_until),
            _ => false,
        })
    }
}

/// The sender's jetton wallet for `master`: the one the master's TEP-74
/// `get_wallet_address` computes for `owner`, once that wallet's own
/// `get_wallet_data` names the same owner and master and holds `amount`.
/// The master is the reviewed token's contract, never an indexer's answer,
/// and no indexer row is read: it could only repeat what the master
/// computes, or name another contract.
async fn ton_transfer_wallet(
    client: &ToncenterV2Client,
    chain: Chain,
    owner: &str,
    master: &str,
    amount: u128,
) -> Result<String, SpectraBridgeError> {
    let canonical = |value: &str| {
        crate::catalog::tokens::normalize_token_identifier(Some(value.to_string()), chain)
            .ok_or_else(|| SpectraBridgeError::invalid("Invalid TON account identity"))
    };
    let master = canonical(master)?;
    let owner = canonical(owner)?;
    let wallet = client.fetch_jetton_wallet_address(&master, &owner).await?;
    let held = client.fetch_jetton_wallet_data(&wallet).await?;
    if held.owner != owner || held.jetton != master {
        return Err(SpectraBridgeError::invalid(
            "Jetton source wallet owner or master mismatch",
        ));
    }
    if held.balance < amount {
        return Err(SpectraBridgeError::failure("Insufficient jetton balance"));
    }
    Ok(wallet)
}

#[cfg(test)]
#[path = "../tests/send_stage_ton.rs"]
mod tests;
