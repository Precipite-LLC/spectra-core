//! Solana: building, revalidating, signing and expiring its staged
//! transactions.
use super::protocols::{StagedAmount, protocol_u64, require_reviewed_fee};
use super::*;
use crate::send::payload::SignedPayload;
use base64::{Engine, engine::general_purpose::STANDARD};

/// How many blocks past a transaction's last valid height a node's finalized
/// block must be before the node's not finding its signature shows it never
/// landed. The rule needs one; this is about a minute more. One address can
/// be several nodes, each request answered by another, and by then one that
/// trails the rest has the transaction's window too.
const UNLANDED_MARGIN_BLOCKS: u64 = 150;

/// The blocks from the one a blockhash is read at through the last that can
/// hold a transaction built on it: Agave gives the hash of a block at height
/// H the last valid height H + 150 (`MAX_PROCESSING_AGE`), and the last block
/// that takes it is [one above that](past_last_valid).
const LANDING_WINDOW_BLOCKS: usize = 152;

impl WalletService {
    /// Recheck a prepared Solana transaction against the chain.
    pub(super) async fn validate_solana_state(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<(), SpectraBridgeError> {
        match &stored.prepared {
            PreparedPayload::Solana(prepared) if stored.view.staking.is_none() => {
                if let Some(token) = &prepared.token {
                    // Read every rule again: a fee, a hook account or an
                    // account state changed since review is a new transfer.
                    let client = SolanaClient::new(
                        self.endpoints_for(
                            chain,
                            &[
                                EndpointCapability::Verification,
                                EndpointCapability::TokenBalance,
                            ],
                        )
                        .await?,
                    );
                    let owner = crate::derivation::solana::decode_b58_32(&stored.view.sender)?;
                    let recipient =
                        crate::derivation::solana::decode_b58_32(&stored.view.recipient)?;
                    let fresh = crate::send::solana_token::PreparedSolanaTokenTransfer::plan(
                        &client,
                        &owner,
                        &recipient,
                        &token.mint,
                        token.decimals,
                        token.amount,
                    )
                    .await?;
                    // The review states the rent of the recipient's account
                    // the transfer opens; opened or closed since, or at
                    // another rent, it would state what is not paid.
                    if fresh.account_rent != token.account_rent {
                        return Err(SpectraBridgeError::failure(
                            "The recipient's token account or its rent changed; build and review again",
                        ));
                    }
                    if !fresh.same_transfer(token)
                        || token.message(&owner, &recipient, &prepared.blockhash)?
                            != prepared.message
                    {
                        return Err(SpectraBridgeError::failure(
                            "The token's transfer fee or hook accounts changed; build and review again",
                        ));
                    }
                } else if prepared.account_seed.is_none() && prepared.stake_rent.is_none() {
                    // A SOL transfer: what its recipient is, and the
                    // sender's SOL, may have changed since review.
                    let client = SolanaClient::new(
                        self.endpoints_for(chain, &[EndpointCapability::Verification])
                            .await?,
                    );
                    let amount = protocol_u64(crate::amount::input::parse_raw_amount(
                        &stored.view.amount,
                        u32::from(chain.native_decimals()),
                    )?)?;
                    crate::send::solana::native_transfer_can_land(
                        &client,
                        &crate::derivation::solana::decode_b58_32(&stored.view.sender)?,
                        &crate::derivation::solana::decode_b58_32(&stored.view.recipient)?,
                        amount,
                    )
                    .await?;
                }
            }
            PreparedPayload::SolanaAccountClosure(closure) => {
                let client = SolanaClient::new(
                    self.endpoints_for(chain, &[EndpointCapability::Verification])
                        .await?,
                );
                // One account that can no longer be closed fails the whole
                // transaction, so each is held to what its build checked.
                let owner = &stored.view.sender;
                let held = client.fetch_token_accounts(owner).await?;
                for (address, program) in &closure.accounts {
                    let account = held
                        .iter()
                        .find(|held| held.address == *address && held.program == *program)
                        .ok_or_else(|| {
                            SpectraBridgeError::refused(
                                "%@ is not a token account of this wallet.",
                                [address],
                            )
                        })?;
                    if let Some(reason) = account.closure_blocked(owner) {
                        return Err(SpectraBridgeError::invalid(reason));
                    }
                }
                // The owner's SOL may have changed since review: the fee is
                // taken, and what it leaves checked, before the closed
                // accounts' rent comes back.
                let fee = client
                    .fetch_staking_message_fee(&closure.transaction.message)
                    .await?;
                if closure.transaction.network_fee != Some(fee) {
                    return Err(SpectraBridgeError::failure(
                        "Network fee changed; build and review again",
                    ));
                }
                let rent = protocol_u64(crate::amount::input::parse_raw_amount(
                    &stored.view.amount,
                    u32::from(chain.native_decimals()),
                )?)?;
                crate::send::solana::sender_pays_fee(
                    &client,
                    &closure.transaction.payer,
                    fee,
                    crate::send::solana::SolDebit::Credit(rent),
                )
                .await?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Build a transfer of SOL or of a token. What it costs beside the amount
    /// is its fee and, for a recipient with no account for the token, that
    /// account's rent; the quote states the two together, and the review the
    /// fee, with the rent among the transfer's terms.
    pub(super) async fn prepare_solana(
        &self,
        chain: Chain,
        request: &mut crate::send::SendExecutionRequest,
        sender: &str,
        staged: StagedAmount,
    ) -> Result<PreparedPayload, SpectraBridgeError> {
        let StagedAmount {
            decimals, amount, ..
        } = staged;
        let amount_u64 = protocol_u64(amount)?;
        let to = request.to_address.as_str();
        let prepared = match chain.mainnet_counterpart() {
            Chain::Solana => {
                crate::send::solana::prepare_transfer(
                    &SolanaClient::new(
                        self.endpoints_for(
                            chain,
                            if request.contract_address.is_some() {
                                &[
                                    EndpointCapability::Verification,
                                    EndpointCapability::TokenBalance,
                                ]
                            } else {
                                &[EndpointCapability::Verification]
                            },
                        )
                        .await?,
                    ),
                    sender,
                    to,
                    amount_u64,
                    request
                        .contract_address
                        .as_deref()
                        .map(|mint| (mint, decimals as u8)),
                )
                .await?
            }
            _ => {
                return Err(SpectraBridgeError::failure("Not a Solana network"));
            }
        };
        let fee = crate::send::solana::message_fee_at_most(&prepared.message)
            .ok_or_else(|| SpectraBridgeError::failure("Solana transaction fee unavailable"))?;
        let rent = prepared
            .token
            .as_ref()
            .and_then(|token| token.account_rent)
            .unwrap_or(0);
        require_reviewed_fee(chain, request, u128::from(fee) + u128::from(rent))?;
        request.fee_amount = Some(crate::amount::decimal::from_units(
            u128::from(fee),
            u32::from(chain.native_decimals()),
        ));
        Ok(PreparedPayload::Solana(prepared))
    }

    pub(super) async fn sign_staged_solana(
        &self,
        chain: Chain,
        stored: &StoredSend,
        signer: &crate::service::send_identity::ResolvedSendIdentity,
    ) -> Result<(SignedPayload, Option<String>), SpectraBridgeError> {
        let transaction = solana_transaction(&stored.prepared)
            .ok_or_else(|| SpectraBridgeError::failure("Not a Solana transaction"))?;
        if !SolanaClient::new(
            self.endpoints_for(chain, &[EndpointCapability::Verification])
                .await?,
        )
        .blockhash_is_valid(&transaction.blockhash)
        .await?
        {
            return Err(SpectraBridgeError::failure(
                "Solana blockhash expired; build and review again",
            ));
        }
        let raw = transaction.sign(&crate::send::keys::Ed25519Seed::from_hex(
            &signer.private_key_hex,
        )?)?;
        Ok((
            SignedPayload::Base64(STANDARD.encode(&raw)),
            Some(bs58::encode(&raw[1..65]).into_string()),
        ))
    }

    /// The lamports a payment of `mint` to `recipient` deposits to open the
    /// recipient's associated token account, read as the build reads it:
    /// the rent-exempt minimum of the account the mint's program creates,
    /// and at least one lamport. `None` when that account exists.
    pub(in crate::service) async fn solana_account_rent(
        &self,
        chain: Chain,
        recipient: &str,
        mint: &str,
    ) -> Result<Option<u64>, SpectraBridgeError> {
        let client = SolanaClient::new(
            self.endpoints_for(
                chain,
                &[
                    EndpointCapability::Verification,
                    EndpointCapability::TokenBalance,
                ],
            )
            .await?,
        );
        let transfer_mint = client.fetch_transfer_mint(mint).await?;
        let account = crate::send::solana::derive_associated_token_account(
            &crate::derivation::solana::decode_b58_32(recipient)?,
            &crate::derivation::solana::decode_b58_32(mint)?,
            &transfer_mint.program,
        )?;
        if client
            .fetch_transfer_token_account(&bs58::encode(account).into_string())
            .await?
            .is_some()
        {
            return Ok(None);
        }
        Ok(Some(
            client
                .fetch_rent_exemption(transfer_mint.account_len)
                .await?
                .max(1),
        ))
    }

    /// Whether a signed transaction that a status read did not find landed.
    /// Every one core builds names a recent blockhash, never a durable
    /// nonce, so one verified node proves it never landed when its finalized
    /// block is [`UNLANDED_MARGIN_BLOCKS`] [past the blockhash](past_last_valid)
    /// and its own ledger's history has no such signature and every block
    /// that could hold it. Those blocks are the [`LANDING_WINDOW_BLOCKS`] from
    /// the slot the blockhash was read at, and the last one's height shows
    /// that none is missing. That block is read before the signature, so the
    /// history was complete through it at the lookup; the ledger's start is
    /// read after, since it only moves up, so what it covers then it covered
    /// at the lookup. The history holding the signature gives its outcome,
    /// whatever it lacks. Open until then, and while no node has all of it.
    pub(in crate::service) async fn solana_unlanded(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<crate::service::pending_status::UnlandedSend, SpectraBridgeError> {
        use crate::api::error::ApiError;
        use crate::api::transaction_status::TransactionStatus;
        use crate::service::pending_status::UnlandedSend;
        let Some(transaction) = solana_transaction(&stored.prepared) else {
            return Ok(UnlandedSend::Open);
        };
        let Some(signature) = stored
            .submission
            .as_ref()
            .and_then(|submission| submission.transaction_hash.as_deref())
        else {
            return Ok(UnlandedSend::Open);
        };
        let endpoints = self
            .endpoints_for(chain, &[EndpointCapability::Verification])
            .await?;
        Ok(UnlandedSend::prove(&endpoints, |endpoint| async move {
            let node = SolanaClient::new(Arc::new(vec![endpoint]));
            let finalized = node.fetch_finalized_block().await?;
            if finalized.height
                <= transaction
                    .last_valid_block_height
                    .saturating_add(UNLANDED_MARGIN_BLOCKS)
            {
                return Err(ApiError::rejected(
                    "Solana node's finalized block is not past the transaction's last valid height",
                ));
            }
            let window_end = node
                .fetch_finalized_height_after(transaction.blockhash_slot, LANDING_WINDOW_BLOCKS)
                .await;
            match node
                .fetch_finalized_status_through(signature, finalized.slot)
                .await?
            {
                TransactionStatus::Pending => {}
                status => return Ok(UnlandedSend::Landed(status)),
            }
            if window_end? != transaction.last_valid_block_height.saturating_add(1)
                || node.fetch_minimum_ledger_slot().await? > transaction.blockhash_slot
            {
                return Err(ApiError::rejected(
                    "Solana node does not hold every block of the transaction's window",
                ));
            }
            Ok(UnlandedSend::Expired)
        })
        .await?)
    }

    /// Whether a signed Solana transaction can no longer land: some verified
    /// node's finalized block is past its blockhash.
    pub(super) async fn solana_signature_expired(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<bool, SpectraBridgeError> {
        let Some(transaction) = solana_transaction(&stored.prepared) else {
            return Ok(false);
        };
        self.agreed_expiry(chain, |node| async move {
            let finalized = SolanaClient::new(node).fetch_finalized_block().await?;
            Ok(past_last_valid(transaction, finalized))
        })
        .await
    }
}

/// Whether no block after `finalized` can take `transaction`. Agave gives a
/// blockhash of height H the last valid height H + 150, and a block takes it
/// while its parent is at most 150 blocks above H, so the last block that can
/// is one above the last valid height. A finalized block at that height is
/// itself the last chance, and is part of the history read through it.
fn past_last_valid(
    transaction: &crate::send::solana::PreparedSolanaTransaction,
    finalized: crate::api::solana_json_rpc::SolanaFinalizedBlock,
) -> bool {
    finalized.height > transaction.last_valid_block_height
}

#[cfg(test)]
#[path = "../tests/send_stage_solana.rs"]
mod tests;

/// The transaction a Solana payload signs: a transfer's own, or the one that
/// closes token accounts.
fn solana_transaction(
    prepared: &PreparedPayload,
) -> Option<&crate::send::solana::PreparedSolanaTransaction> {
    match prepared {
        PreparedPayload::Solana(transaction) => Some(transaction),
        PreparedPayload::SolanaAccountClosure(closure) => Some(&closure.transaction),
        _ => None,
    }
}
