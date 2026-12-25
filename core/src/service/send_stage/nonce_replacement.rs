//! Replacing the wallet's own pending Filecoin or Starknet send: a second
//! transaction at its nonce, at a bid a node's pool takes it in the first's
//! place at. A chain runs one transaction of an account at each nonce, so
//! one of the two alone can land, whether or not any node still holds the
//! first; `evm_replacement` settles which.

use super::*;
use crate::service::owned_send::send_total;

/// Why nothing replaces a send whose nonce the chain has run.
pub(super) const NONCE_USED: &str =
    "The transaction is confirmed, or another took its nonce; there is nothing to replace";

#[uniffi::export(async_runtime = "tokio")]
impl WalletService {
    /// Build a replacement of the wallet's own pending Filecoin or Starknet
    /// send whose history record is `transaction_id`, at its nonce and at a
    /// fee core prices past its own: a speed-up makes the same payment; a
    /// cancel sends nothing of the network's coin to the wallet itself. A
    /// cancel can only be cancelled again.
    pub async fn build_nonce_replacement(
        &self,
        transaction_id: String,
        cancel: bool,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(
            async move { this.nonce_replacement(&transaction_id, cancel).await },
        )
        .await
    }
}

impl WalletService {
    async fn nonce_replacement(
        &self,
        transaction_id: &str,
        cancel: bool,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let refused = || {
            SpectraBridgeError::invalid(
                "Only a pending Filecoin or Starknet send this wallet signed can be replaced",
            )
        };
        let original = self.load_send_artifact(transaction_id.to_string()).await?;
        original.validate()?;
        let chain = original.view.chain_id;
        let cancelled = match &original.view.operation {
            None => false,
            Some(WalletOperation::ReplaceTransaction { cancel, .. }) => *cancel,
            Some(_) => return Err(refused()),
        };
        let replaced = original.view.transaction_hash.clone().ok_or_else(refused)?;
        if !chain.replaces_at_nonce()
            || original.view.stage != SendStage::Signed
            || original.view.staking.is_some()
            || self
                .history_record(transaction_id)
                .await?
                .is_none_or(|record| record.status != TransactionStatus::Pending)
        {
            return Err(refused());
        }
        if cancelled && !cancel {
            return Err(SpectraBridgeError::invalid(
                "A cancelled send can only be cancelled again",
            ));
        }
        let wallet = original.view.wallet_id.clone();
        // Any of them may be the one a node holds, or the one whose
        // reservation the replacement takes over.
        let held = {
            let (database, wallet) = (self.bound_database().await?, wallet.clone());
            tokio::task::spawn_blocking(move || {
                crate::wallet_db::signed_sends_for_wallet(&database, chain, &wallet)
            })
            .await??
        };
        let (prepared, units) = match &original.prepared {
            PreparedPayload::Filecoin(message) => {
                let prepared = self.replace_filecoin(chain, message, &held, cancel).await?;
                let fee = prepared.maximum_fee();
                (PreparedPayload::Filecoin(prepared), fee)
            }
            PreparedPayload::Starknet(transfer) => {
                let prepared = self
                    .replace_starknet(chain, &wallet, transfer, &held, cancel)
                    .await?;
                let fee = prepared.max_fee()?;
                (PreparedPayload::Starknet(prepared), Some(fee))
            }
            _ => return Err(refused()),
        };
        let network_fee = NetworkFee::of_units(
            chain,
            units.ok_or_else(|| SpectraBridgeError::failure("Amount overflow"))?,
            FeeBound::AtMost,
        );
        let mut request = original.request.clone();
        request.fee_amount = Some(network_fee.amount.clone());
        let (mut asset, mut symbol) = (original.view.asset.clone(), original.view.symbol.clone());
        if cancel {
            request.to_address = original.view.sender.clone();
            request.amount_str = "0".into();
            request.contract_address = None;
            request.token_standard = None;
            request.token_decimals = None;
            request.expires_at = None;
            (asset, symbol) = (chain.coin_symbol().into(), chain.coin_symbol().into());
        }
        self.save_prepared_send(NewArtifact {
            sender: original.view.sender.clone(),
            asset,
            symbol,
            staking: None,
            operation: Some(WalletOperation::ReplaceTransaction {
                replaced,
                cancel,
                asset: None,
            }),
            review: SendArtifactReview {
                total: send_total(
                    chain.pays_own_fee(request.contract_address.as_deref()),
                    &request.amount_str,
                    Some(&network_fee.amount),
                ),
                network_fee: Some(network_fee),
                ..SendArtifactReview::default()
            },
            signing_payload_hex: String::new(),
            request,
            prepared,
        })
        .await
    }
}
