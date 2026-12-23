//! EVM: building, revalidating, signing and expiring its staged
//! transactions.
use super::*;

impl WalletService {
    /// Recheck a prepared EVM transaction against the chain.
    pub(super) async fn validate_evm_state(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<(), SpectraBridgeError> {
        let PreparedPayload::Evm(prepared) = &stored.prepared else {
            return Ok(());
        };
        let client = EvmClient::new(
            self.endpoints_for(chain, &[EndpointCapability::Verification])
                .await?,
            chain.evm_chain_id()?,
        );
        let explicit_nonce = stored
            .request
            .evm_overrides
            .as_ref()
            .and_then(|overrides| overrides.nonce)
            .is_some();
        let nonce = if explicit_nonce {
            client.fetch_latest_nonce(&stored.view.sender).await?
        } else {
            client.fetch_nonce(&stored.view.sender).await?
        };
        if prepared.chain_id != chain.evm_chain_id()? || nonce > prepared.nonce {
            return Err(SpectraBridgeError::failure(
                "Prepared nonce or network is stale; build and review again",
            ));
        }
        if explicit_nonce {
            self.refuse_evm_nonce_gap(chain, &stored.view.sender, prepared.nonce)
                .await?;
        }
        self.validate_evm_fee_budget(chain, prepared).await?;
        self.validate_evm_funds(chain, &stored.view.sender, prepared)
            .await?;
        self.validate_nft_transfer_state(stored).await?;
        self.validate_safe_execution(stored).await?;
        Ok(())
    }

    /// Refuses a nonce a caller set past the account's next: the node's
    /// pending count, or one past a send of this wallet's still pending or
    /// signed, whichever is higher ([`Self::next_send_nonce`]). Such a
    /// transaction waits for the nonces before it, and lands whenever they
    /// fill. A replacement takes the nonce of a send already pending, below
    /// the next.
    pub(super) async fn refuse_evm_nonce_gap(
        &self,
        chain: Chain,
        sender: &str,
        nonce: u64,
    ) -> Result<(), SpectraBridgeError> {
        let next = self.next_send_nonce(chain, sender).await?;
        if nonce > next {
            return Err(SpectraBridgeError::refused(
                "Nonce %@ is past this account's next, %@: the transaction would wait until the nonces before it are used.",
                [nonce, next],
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "../tests/send_stage_evm.rs"]
mod tests;
