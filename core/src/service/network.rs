//! Endpoint health, contract probes and transaction status reads.
use super::*;
use crate::api::endpoint::EndpointApi;

/// One endpoint and whether it answered.
#[derive(Debug, Clone, serde::Serialize, uniffi::Record)]
pub struct EndpointProbe {
    pub api: EndpointApi,
    pub chain_id: crate::registry::Chain,
    pub endpoint: String,
    /// Operations the endpoint declares.
    pub capabilities: Vec<EndpointCapability>,
    /// False when nothing knows how to probe this endpoint. Not a pass.
    pub checked: bool,
    pub reachable: bool,
    pub detail: String,
}

pub(super) fn evm_network(chain: Chain) -> Result<Chain, SpectraBridgeError> {
    if chain.is_evm() {
        Ok(chain)
    } else {
        Err(SpectraBridgeError::failure(format!(
            "unsupported EVM chain_id: {chain}"
        )))
    }
}

#[cfg(test)]
#[path = "tests/network.rs"]
mod tests;

#[uniffi::export(async_runtime = "tokio")]
impl WalletService {
    // UniFFI exports every method of a `#[uniffi::export]` impl block,
    // whatever its visibility, so internal helpers live in plain
    // `impl WalletService` blocks of their own modules.

    /// Check every endpoint `chain` is read and sent through, all at once:
    /// that it answers, as the network it is configured for where core can
    /// ask. Read-only; a pass never promises a broadcast will be accepted.
    pub async fn probe_chain_endpoints(
        &self,
        chain: crate::registry::Chain,
    ) -> Result<Vec<EndpointProbe>, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let records = this.endpoint_records(chain).await;
            let out: Vec<EndpointProbe> =
                futures::future::join_all(records.into_iter().map(|record| async move {
                    let endpoint = crate::api::endpoint::Endpoint {
                        api: record.api,
                        url: record.endpoint.clone(),
                    };
                    let (checked, reachable, detail) =
                        crate::api::health::probe(chain, &endpoint, &record.capabilities).await;
                    EndpointProbe {
                        api: record.api,
                        chain_id: chain,
                        endpoint: record.endpoint,
                        capabilities: record.capabilities,
                        checked,
                        reachable,
                        detail,
                    }
                }))
                .await;
            this.diagnostic_runs.record_endpoints(chain, out.clone());
            Ok(out)
        })
        .await
    }
}

impl WalletService {
    // ── Reads that decide a send

    /// What two of `urls`, `chain`'s servers of `api`, give alike, or the
    /// only one there is ([`crate::api::http::agreed`]): for a value that
    /// decides a send and that the network has one of. Each is read as soon
    /// as it is known to be on the network, so a send waits for the second
    /// to answer and not for the slowest. Where core holds the value itself,
    /// `known`, one that gives it is enough.
    pub(super) async fn agreed_read<T, Fut>(
        &self,
        chain: Chain,
        api: EndpointApi,
        urls: &[String],
        known: Option<T>,
        same: impl Fn(&T, &T) -> bool,
        read: impl Fn(Arc<Vec<String>>) -> Fut,
    ) -> Result<T, SpectraBridgeError>
    where
        Fut: std::future::Future<Output = Result<T, crate::api::error::ApiError>>,
    {
        let read = &read;
        Ok(
            crate::api::http::agreed_with(urls, known, same, |url| async move {
                self.on_network(chain, api, &url).await?;
                read(Arc::new(vec![url])).await
            })
            .await?,
        )
    }

    /// [`Self::agreed_read`] over `chain`'s EVM nodes that serve `required`.
    pub(super) async fn agreed_evm_read<T, Fut>(
        &self,
        chain: Chain,
        required: EndpointCapability,
        known: Option<T>,
        same: impl Fn(&T, &T) -> bool,
        read: impl Fn(EvmClient) -> Fut,
    ) -> Result<T, SpectraBridgeError>
    where
        Fut: std::future::Future<Output = Result<T, crate::api::error::ApiError>>,
    {
        let chain_id = chain.evm_chain_id()?;
        let urls = self.evm_node_urls(chain, required).await;
        self.agreed_read(chain, EndpointApi::EvmJsonRpc, &urls, known, same, |url| {
            read(EvmClient::new(url, chain_id))
        })
        .await
    }

    /// A client over `chain`'s nodes that serve `required`, for a read that
    /// weighs what `servers` of them answer: it waits until so many are
    /// known to be on the network, where `endpoints_for` is content with
    /// one, but no longer than such a read waits for them.
    async fn weighing_evm_client(
        &self,
        chain: Chain,
        required: EndpointCapability,
        servers: usize,
    ) -> Result<EvmClient, SpectraBridgeError> {
        let urls = self.evm_node_urls(chain, required).await;
        let known = crate::api::http::answers(
            &urls,
            crate::api::http::WEIGHED_WITHIN,
            |known: &[()], _| known.len() >= servers,
            |url| async move { self.on_network(chain, EndpointApi::EvmJsonRpc, &url).await },
        )
        .await;
        if known.given.is_empty() {
            return Err(known.failure().into());
        }
        Ok(EvmClient::new(
            self.endpoints_for(chain, &[required]).await?,
            chain.evm_chain_id()?,
        ))
    }

    /// The client a transaction is priced and built through
    /// ([`EvmClient::fetch_fee_estimate`]).
    pub(super) async fn evm_build_client(
        &self,
        chain: Chain,
    ) -> Result<EvmClient, SpectraBridgeError> {
        let servers = crate::api::evm_json_rpc::FEE_SERVERS;
        self.weighing_evm_client(chain, EndpointCapability::Fee, servers)
            .await
    }

    /// The client an account's nonce is read through
    /// ([`EvmClient::fetch_nonce`]).
    pub(super) async fn evm_nonce_client(
        &self,
        chain: Chain,
    ) -> Result<EvmClient, SpectraBridgeError> {
        self.weighing_evm_client(chain, EndpointCapability::Verification, 2)
            .await
    }

    async fn evm_node_urls(&self, chain: Chain, required: EndpointCapability) -> Vec<String> {
        self.configured_chain_endpoints(chain, &[required])
            .await
            .into_iter()
            .map(|node| node.url)
            .collect()
    }

    async fn on_network(
        &self,
        chain: Chain,
        api: EndpointApi,
        url: &str,
    ) -> Result<(), crate::api::error::ApiError> {
        let node = crate::api::endpoint::Endpoint {
            api,
            url: url.to_owned(),
        };
        self.network_checks.names(chain, &node).await.map(|_| ())
    }

    // ── ENS resolution

    /// Resolve an ENS name to an Ethereum address, on chain through the
    /// network-checked Ethereum nodes ([`EvmClient::resolve_ens`]), two of
    /// which must name the same one. Returns the resolved address, or `None`
    /// if the name has no registered address.
    ///
    /// Not exported: `WalletService::resolve_send_destination` is the entry
    /// point, because *when* a typed name is a name to look up is
    /// `Chain::resolves_ens_names` and every lookup reads the provider again. A front end
    /// calling this directly is a front end deciding both.
    pub(crate) async fn resolve_ens_name(
        &self,
        name: String,
    ) -> Result<Option<String>, SpectraBridgeError> {
        let name = &name;
        self.agreed_evm_read(
            Chain::Ethereum,
            EndpointCapability::Verification,
            None,
            |one: &Option<String>, other| one == other,
            |node| async move { node.resolve_ens(name).await },
        )
        .await
    }

    /// Fetch confirmation status for a UTXO chain transaction.
    ///
    /// Not exported: the pending-status poll is core's own loop, and its only
    /// caller.
    pub async fn fetch_utxo_tx_status(
        &self,
        chain: crate::registry::Chain,
        txid: String,
    ) -> Result<UtxoTxStatus, SpectraBridgeError> {
        if chain.uses_utxo_client() {
            return Ok(self
                .utxo_client(chain, &[EndpointCapability::Verification])
                .await?
                .fetch_tx_status(&txid)
                .await?);
        }
        let (api, endpoints) = self
            .fetch_endpoints(chain, &[EndpointCapability::Verification])
            .await?;
        use EndpointApi as Api;
        let status: UtxoTxStatus = match api {
            Api::Insight => {
                let client = InsightClient::new(endpoints);
                client.fetch_tx_status(&txid).await?
            }
            Api::KaspaRest => {
                let client = KaspaClient::new(endpoints);
                client.fetch_tx_status(&txid).await?
            }

            c => {
                return Err(SpectraBridgeError::failure(format!(
                    "fetch_utxo_tx_status: unsupported API: {c:?}"
                )));
            }
        };
        Ok(status)
    }

    // Internal JSON-returning helpers (not exported to Swift — the typed
    // wrappers above in the exported impl block call these and translate
    // the JSON into UniFFI records at the boundary).

    // ── EVM paginated history (native + ERC-20 token transfers)
}

impl WalletService {
    pub(crate) async fn fetch_evm_has_contract_code(
        &self,
        chain_id: crate::registry::Chain,
        address: String,
    ) -> Result<bool, SpectraBridgeError> {
        let chain = evm_network(chain_id)?;
        let eps = self
            .endpoints_for(chain, &[EndpointCapability::Verification])
            .await?;
        let client = EvmClient::new(eps, chain.evm_chain_id()?);
        let code = client.fetch_code(&address).await?;
        Ok(crate::send::flow::evm_has_contract_code(code))
    }
}
