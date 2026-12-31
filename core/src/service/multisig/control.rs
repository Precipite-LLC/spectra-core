//! Whether a wallet's own key still moves what its account holds.
//!
//! On a few networks an account's owner can hand it to other keys while the
//! first key still opens it. A scammer does so, then gives the first key's
//! phrase away with money showing in the account: whoever imports it sees
//! funds they cannot move, and loses what they send there for the fee.

use super::*;

use crate::send::tron_multisig::TRANSFER_CONTRACT;

#[uniffi::export(async_runtime = "tokio")]
impl WalletService {
    /// Whether spending from the wallet's account takes a key the wallet does
    /// not hold, read from its network: a Tron account whose permissions, an
    /// XRP Ledger account whose master key, or a Stellar account whose
    /// signers no longer let the wallet's key pay from it alone. The owner of
    /// a multisig account set it up so; anyone else must not fund it.
    ///
    /// `false` for a watched address, which holds no key at all, and on every
    /// network where an account cannot be taken from its key this way.
    pub async fn wallet_needs_other_keys(
        &self,
        wallet_id: String,
    ) -> Result<bool, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let wallet = this.stored_wallet(&wallet_id).await?;
            if wallet.is_watch_only() {
                return Ok(false);
            }
            let chain = wallet.chain_id;
            let address = || account_address(&wallet);
            Ok(match chain.mainnet_counterpart() {
                Chain::Tron => {
                    let address = address()?;
                    let policy = this.tron_policy(chain, &address, false).await?;
                    policy
                        .permissions
                        .alone(&address, TRANSFER_CONTRACT)
                        .is_none()
                }
                Chain::Xrp => this.xrp_policy(chain, &address()?).await?.master_disabled,
                Chain::Stellar => {
                    let address = address()?;
                    this.stellar_signers(chain, &address)
                        .await?
                        .is_some_and(|account| {
                            account.signers.weight_of(&address)
                                < account.signers.payment_threshold()
                        })
                }
                _ => false,
            })
        })
        .await
    }
}
