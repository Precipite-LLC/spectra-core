//! Transport lifecycle follows committed service settings, not UI projections.
use super::*;

#[uniffi::export(async_runtime = "tokio")]
impl WalletService {
    pub async fn configure_network_runtime(
        &self,
        cache_dir: String,
    ) -> Result<crate::api::tor::TorStatus, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let this = &this;
            let _writer = this.state_writer.lock().await;
            this.bound_database().await?;
            let settings = this.wallet_state.read().await.settings.clone();
            *this.transport_cache_dir.lock() = Some(cache_dir);
            this.reconcile_transport(&settings, false);
            Ok(crate::api::tor::tor_status())
        })
        .await
    }

    /// Restart the transport the stored settings ask for. Without a store
    /// there are none, and nothing is started or stopped.
    pub async fn reconnect_tor(&self) -> crate::api::tor::TorStatus {
        let this = self.clone();
        crate::service::worker::run(async move {
            let this = &this;
            let _writer = this.state_writer.lock().await;
            if this.bound_database().await.is_ok() {
                let settings = this.wallet_state.read().await.settings.clone();
                this.reconcile_transport(&settings, true);
            }
            crate::api::tor::tor_status()
        })
        .await
    }
}

impl WalletService {
    /// Short-lived clients must await bootstrap before their first network
    /// request. Refused while no store has said whether to use Tor, as every
    /// request made after it would be.
    pub async fn await_network_ready(&self) -> Result<(), SpectraBridgeError> {
        crate::service::worker::run(async move {
            crate::api::tor::require_known_policy()?;
            tokio::time::timeout(std::time::Duration::from_secs(120), async {
                loop {
                    match crate::api::tor::tor_status() {
                        crate::api::tor::TorStatus::Bootstrapping { .. } => {
                            tokio::time::sleep(std::time::Duration::from_millis(100)).await
                        }
                        crate::api::tor::TorStatus::Error { message } => {
                            return Err(SpectraBridgeError::Network { reason: message });
                        }
                        _ => return Ok(()),
                    }
                }
            })
            .await
            .map_err(|_| SpectraBridgeError::failure("Tor bootstrap timed out"))?
        })
        .await
    }
}

impl WalletService {
    /// Route requests as `settings` say. They are a store's: a service with
    /// none open holds defaults nobody chose, which must not state a policy.
    pub(super) fn reconcile_transport(
        &self,
        settings: &crate::store::state::AppSettings,
        restart: bool,
    ) {
        if let Some(dir) = self.transport_cache_dir.lock().as_ref() {
            crate::api::tor::reconcile(settings, dir, restart);
        } else {
            crate::api::tor::apply_policy(settings.tor_enabled);
        }
    }
}
