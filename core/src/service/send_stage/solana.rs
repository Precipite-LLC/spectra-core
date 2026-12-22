//! Solana: building, revalidating, signing and expiring its staged
//! transactions.
use super::protocols::{StagedAmount, protocol_u64};
use super::*;
use crate::send::payload::SignedPayload;
use base64::{Engine, engine::general_purpose::STANDARD};

/// How far apart, in seconds, a transaction's build and each time compared
/// with it must be before the comparison is relied on: the build is dated by
/// this device's clock, the blocks by the cluster's. A blockhash is taken
/// for 150 blocks, about a minute, so waiting this long delays little.
const UNLANDED_MARGIN_SECS: f64 = 600.0;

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
                // The owner's SOL may have changed since review: the fee is
                // taken, and what it leaves checked, before the closed
                // accounts' rent comes back.
                let client = SolanaClient::new(
                    self.endpoints_for(chain, &[EndpointCapability::Verification])
                        .await?,
                );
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
        Ok(match chain.mainnet_counterpart() {
            Chain::Solana => PreparedPayload::Solana(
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
                .await?,
            ),
            _ => {
                return Err(SpectraBridgeError::failure("Not a Solana network"));
            }
        })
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
    /// nonce, and a bank takes it only while that blockhash is among its
    /// last 150. From [`UNLANDED_MARGIN_SECS`] after its build, one verified
    /// node proves it never landed when its finalized bank refuses the
    /// blockhash, that bank's block is dated that long after the build, and
    /// the finalized history it holds, from a block dated that long before
    /// the build through that bank's, has no such signature. The bank's date
    /// is needed because a bank short of the blockhash refuses it as well;
    /// the first block's, because a node that has dropped the blocks of that
    /// time finds nothing in them. The history holding the signature gives
    /// its outcome. Open until then, and while no node has all of it.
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
        let built = stored.view.created_at;
        if crate::store::now_unix() < built + UNLANDED_MARGIN_SECS {
            return Ok(UnlandedSend::Open);
        }
        let endpoints = self
            .endpoints_for(chain, &[EndpointCapability::Verification])
            .await?;
        Ok(crate::api::http::race(&endpoints, |endpoint| async move {
            let node = SolanaClient::new(Arc::new(vec![endpoint]));
            let Some(finalized) = node
                .blockhash_invalid_at_finalized(&transaction.blockhash)
                .await?
            else {
                return Err(ApiError::rejected(
                    "Solana node still takes the transaction's blockhash",
                ));
            };
            if (node.fetch_block_time(finalized).await? as f64) < built + UNLANDED_MARGIN_SECS {
                return Err(ApiError::rejected(
                    "Solana node's finalized block is not past the transaction's window",
                ));
            }
            let first = node.fetch_first_available_block().await?;
            if node.fetch_block_time(first).await? as f64 > built - UNLANDED_MARGIN_SECS {
                return Err(ApiError::rejected(
                    "Solana node no longer holds the transaction's window",
                ));
            }
            Ok(
                match node
                    .fetch_finalized_status_through(signature, finalized)
                    .await?
                {
                    TransactionStatus::Pending => UnlandedSend::Expired,
                    status => UnlandedSend::Landed(status),
                },
            )
        })
        .await?)
    }

    /// Whether a signed Solana transaction can no longer land.
    pub(super) async fn solana_signature_expired(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<bool, SpectraBridgeError> {
        let Some(transaction) = solana_transaction(&stored.prepared) else {
            return Ok(false);
        };
        Ok(!SolanaClient::new(
            self.endpoints_for(chain, &[EndpointCapability::Verification])
                .await?,
        )
        .blockhash_is_valid(&transaction.blockhash)
        .await?)
    }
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
