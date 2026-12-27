//! Proving that an endpoint serves the network it is configured for, through
//! the client of the API it speaks: what the health probe reports, and what
//! [`NetworkChecks`] requires of an endpoint before a wallet's request is sent
//! to it, where its API can be asked.

use std::collections::HashMap;
use std::sync::Arc;

use crate::api::endpoint::{Endpoint, EndpointApi};
use crate::api::error::ApiError;
use crate::registry::Chain;

/// Whether an endpoint of `api` can be asked which network it serves. Every
/// one can but FastNEAR's, which names no network and no block of it, and an
/// Internet Computer replica's, whose answers are certified under the
/// network's root key instead.
pub(crate) fn asks_network(api: EndpointApi) -> bool {
    !matches!(
        api,
        EndpointApi::Fastnear | EndpointApi::IcpReplica | EndpointApi::Bcmr
    )
}

/// Check that `url`, speaking `api`, answers as `chain`.
///
/// `Ok(false)` when the API gives core no way to ask the network who it is
/// ([`asks_network`]), or the server answered without naming one
/// ([`named_as`]); the caller decides whether an endpoint it cannot verify
/// is acceptable.
pub(crate) async fn verify_network(
    chain: Chain,
    api: EndpointApi,
    url: &str,
) -> Result<bool, ApiError> {
    use crate::api::*;
    use EndpointApi as Api;
    let urls = Arc::new(vec![url.to_string()]);
    match api {
        Api::EvmJsonRpc => {
            evm_json_rpc::EvmClient::new(urls, chain.evm_chain_id()?)
                .verify_network()
                .await?
        }
        Api::CosmosRest => {
            cosmos_rest::CosmosClient::new(urls)
                .verify_network(chain)
                .await?
        }
        Api::SubstrateJsonRpc => {
            substrate_json_rpc::SubstrateClient::new(urls)
                .verify_substrate_genesis(chain)
                .await?;
        }
        // The address book's own mirror node.
        Api::HederaHapi => {
            hedera_hapi::HederaHapiClient::new(chain, urls)
                .verify_network()
                .await?
        }
        Api::HederaMirror => {
            hedera_mirror::HederaMirrorClient::new(urls)
                .verify_network(chain)
                .await?
        }
        Api::SuiGraphql => {
            sui_graphql::SuiClient::new(urls)
                .verify_network(chain)
                .await?
        }
        Api::SolanaJsonRpc => {
            solana_json_rpc::SolanaClient::new(urls)
                .verify_network(chain)
                .await?
        }
        Api::NearJsonRpc => {
            near_json_rpc::NearClient::new(urls)
                .verify_network(chain)
                .await?
        }
        Api::Horizon => {
            horizon::HorizonClient::new(urls)
                .verify_network(chain)
                .await?
        }
        Api::XrplJsonRpc => {
            xrpl_json_rpc::XrplClient::new(urls)
                .verify_network(chain)
                .await?
        }
        Api::Koios => koios::KoiosClient::new(urls).verify_network(chain).await?,
        Api::ThorRest => {
            thor_rest::ThorClient::new(urls)
                .verify_network(chain)
                .await?
        }
        Api::TronHttp => {
            tron_http::TronHttpClient::new(urls)
                .verify_network(chain)
                .await?
        }
        Api::ToncenterV2 => {
            toncenter_v2::ToncenterV2Client::new(urls)
                .verify_network(chain)
                .await?
        }
        Api::ToncenterV3 => {
            toncenter_v3::ToncenterV3Client::new(urls)
                .verify_network(chain)
                .await?
        }
        Api::AptosRest => {
            aptos_rest::AptosClient::new(urls)
                .verify_network(chain)
                .await?
        }
        Api::AptosIndexer => {
            aptos_indexer::AptosIndexerClient::new(urls)
                .verify_network(chain)
                .await?
        }
        Api::StarknetJsonRpc => {
            starknet_json_rpc::StarknetClient::new(urls)
                .verify_network(chain)
                .await?
        }
        Api::Blockbook if chain.mainnet_counterpart() == Chain::Peercoin => {
            blockbook::BlockbookClient::new(urls, chain)
                .verify_peercoin_network()
                .await?
        }
        // dcrdata says only whether its node is on the test network.
        Api::Insight if !chain.uses_utxo_client() => {
            return insight::InsightClient::new(urls)
                .verify_network(chain)
                .await;
        }
        // The indexer names the network's identity block: its genesis block,
        // or a later one where networks share it.
        Api::Esplora
        | Api::Blockbook
        | Api::Blockcypher
        | Api::Chronik
        | Api::UnisatOpenApi
        | Api::Insight => {
            utxo::UtxoClient::new(
                chain,
                vec![Endpoint {
                    api,
                    url: url.to_string(),
                }],
            )
            .verify_network()
            .await?
        }
        Api::IcpRosetta => icp_rosetta::IcpClient::new(urls).verify_network().await?,
        Api::Algod => algod::AlgodClient::new(urls).verify_network(chain).await?,
        Api::AlgorandIndexer => {
            algorand_indexer::AlgorandIndexerClient::new(urls)
                .verify_network(chain)
                .await?
        }
        Api::LotusJsonRpc => {
            lotus_json_rpc::LotusClient::new(urls)
                .verify_network(chain)
                .await?
        }
        Api::TezosRpc => {
            tezos_rpc::TezosClient::new(urls)
                .verify_network(chain)
                .await?
        }
        Api::Tzkt => tzkt::TzktClient::new(urls).verify_network(chain).await?,
        Api::MoneroDaemonRpc => monero_daemon_rpc::verify_network(url, chain).await?,
        // The server's chain name and Sapling activation height.
        Api::Lightwalletd => {
            lightwalletd::LightwalletdClient::new(urls)
                .verify_network(chain)
                .await?
        }
        // The node's headers, checked back to the network's checkpoint.
        Api::LitecoinP2p => {
            litecoin_p2p::LitecoinP2pClient::new(urls)
                .session(chain, &Default::default())
                .await?;
        }
        Api::Whatsonchain => {
            return whatsonchain::WhatsonchainClient::new(urls)
                .verify_network(chain)
                .await;
        }
        Api::BchRestV2 => {
            return bch_rest_v2::BchRestClient::new(urls)
                .verify_network(chain)
                .await;
        }
        Api::KaspaRest => {
            return kaspa_rest::KaspaClient::new(urls)
                .verify_network(chain)
                .await;
        }
        Api::Blockscout => {
            return blockscout::BlockscoutClient::new()
                .verify_network(chain, url)
                .await;
        }
        // The account API names no network; the node API TronGrid serves on
        // the same host does.
        Api::TrongridV1 => {
            let Some(host) = url.trim_end_matches('/').strip_suffix("/v1/accounts") else {
                return Ok(false);
            };
            let node = tron_http::TronHttpClient::new(Arc::new(vec![host.to_string()]));
            match node.verify_network(chain).await {
                Err(ApiError::Status { status: 404, .. }) => return Ok(false),
                asked => asked?,
            }
        }
        Api::Nearblocks => {
            return nearblocks::NearblocksClient::new(urls)
                .verify_network(chain)
                .await;
        }
        Api::Filfox => {
            return filfox::FilfoxClient::new(urls).verify_network(chain).await;
        }
        // A category is a transaction of one network: a registry of another
        // knows none of this one's.
        Api::Fastnear | Api::IcpReplica | Api::Bcmr => return Ok(false),
    }
    Ok(true)
}

/// Whether the server at `url` named `chain`'s network, `expected` in its
/// API's words, where it gave `named` when asked. `Ok(false)` when it
/// answered without naming one, as a server of the API by another author, or
/// an older one, can: it has no such route, or leaves the name out of an
/// answer that is otherwise the API's.
pub(crate) fn named_as(
    chain: Chain,
    url: &str,
    named: Result<Option<String>, ApiError>,
    expected: &str,
) -> Result<bool, ApiError> {
    match named {
        Ok(Some(named)) if named == expected => Ok(true),
        Ok(Some(named)) => Err(ApiError::wrong_network(format!(
            "{url} serves the {named} network, not {}",
            chain.chain_display_name()
        ))),
        Ok(None) | Err(ApiError::Status { status: 404, .. }) => Ok(false),
        Err(error) => Err(error),
    }
}

/// An endpoint as [`NetworkChecks`] keys it: the network it is configured
/// for, the API it is asked through and its URL.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Key {
    chain: Chain,
    api: EndpointApi,
    url: String,
}

/// What an endpoint's network check came to: `Ok(true)` when it named the
/// network it is configured for, `Ok(false)` when it answered without naming
/// any ([`named_as`]), [`ApiError::WrongNetwork`] when it named another, and
/// any other error when it gave no answer.
type Outcome = Result<bool, ApiError>;

/// Whether `outcome` is the endpoint's answer, which stands for the process,
/// rather than a check that got none.
fn answered(outcome: &Outcome) -> bool {
    matches!(outcome, Ok(_) | Err(ApiError::WrongNetwork(_)))
}

enum Slot {
    /// The endpoint answered, as its network, as another or as none.
    Answered(Outcome),
    /// A check in flight: its task, and the outcome it sends once it ends.
    Asking {
        outcome: tokio::sync::watch::Receiver<Option<Outcome>>,
        task: tokio::task::AbortHandle,
    },
}

/// Where an endpoint's check stands when a request would go to it.
enum Standing {
    Known(Outcome),
    Asking(tokio::sync::watch::Receiver<Option<Outcome>>),
}

/// The outcome of a check in flight, once it ends.
async fn ended(mut outcome: tokio::sync::watch::Receiver<Option<Outcome>>) -> Outcome {
    let found = outcome
        .wait_for(Option::is_some)
        .await
        .ok()
        .and_then(|found| found.clone());
    found.unwrap_or_else(|| {
        Err(ApiError::Transport(
            "The endpoint's network check ended without an answer".into(),
        ))
    })
}

/// Each endpoint's network, asked once per process before any request for a
/// wallet is sent to it. The health probe and a network's self-test ask an
/// endpoint directly: its network is what they report, and they name no
/// address.
///
/// The first time an endpoint would be asked anything for a wallet, it is
/// asked its network through [`verify_network`], in a task of its own; every
/// later request waits for that check or reads its outcome. An answer, as the
/// network or as another, stands for the process. A check that got no answer
/// (the endpoint was unreachable, refused the question or answered something
/// else) is asked again the next time. An endpoint of an API that cannot name
/// its network ([`asks_network`]) is admitted unasked, as the health probe
/// reports it. One that answered without naming any is read from too, but is
/// no confirmed server of the network: it counts towards no proof
/// ([`Self::admit_agreeing`]), and takes a broadcast only where it is built in
/// ([`Self::names`]).
///
/// A check runs on after the request that started it, but not after these
/// checks: dropping them, with the service that holds them, aborts every
/// check in flight, so no retry reaches an endpoint once they are gone.
#[derive(Default)]
pub(crate) struct NetworkChecks {
    slots: parking_lot::Mutex<HashMap<Key, Slot>>,
}

impl Drop for NetworkChecks {
    fn drop(&mut self) {
        for slot in self.slots.get_mut().values() {
            if let Slot::Asking { task, .. } = slot {
                task.abort();
            }
        }
    }
}

impl NetworkChecks {
    /// The endpoints in `endpoints` known to be on `chain`'s network.
    ///
    /// Starts a check for each endpoint not yet asked. When none is known to
    /// be on the network yet, waits until a check admits one and answers with
    /// it, while the other checks run on. `Err` when no endpoint is: the error
    /// of a check that got no answer, which a later one may get, before that
    /// of an endpoint on another network.
    pub(crate) async fn admit(
        self: &Arc<Self>,
        chain: Chain,
        endpoints: Vec<Endpoint>,
    ) -> Result<Vec<Endpoint>, ApiError> {
        self.admit_waiting(chain, endpoints, 1).await
    }

    /// The endpoints in `endpoints` on `chain`'s network, in their order,
    /// once every one's check has ended: for a request that weighs the
    /// endpoints against each other, which one admitted endpoint cannot
    /// answer. `Err` as [`Self::admit`] when none is.
    pub(crate) async fn admit_every(
        self: &Arc<Self>,
        chain: Chain,
        endpoints: Vec<Endpoint>,
    ) -> Result<Vec<Endpoint>, ApiError> {
        self.admit_waiting(chain, endpoints, usize::MAX).await
    }

    /// [`Self::admit_every`] for a read that takes two servers' word where
    /// the network has two: `Err` while fewer than two servers are known to
    /// be on the network, unless the others all answered as another one, so
    /// that the only one that can be asked is not taken for the only one
    /// there is. One that named no network may be on another, which has none
    /// of this one's transactions, so it is not among those admitted; one
    /// whose API cannot name any ([`asks_network`]) is not counted at all.
    pub(crate) async fn admit_agreeing(
        self: &Arc<Self>,
        chain: Chain,
        endpoints: Vec<Endpoint>,
    ) -> Result<Vec<Endpoint>, ApiError> {
        self.admit_agreeing_waiting(chain, endpoints, usize::MAX)
            .await
    }

    /// [`Self::admit_agreeing`] without waiting for the other checks once
    /// two servers are known to be on the network: for a read made many
    /// times over, which one that does not answer its check would hold up
    /// each time.
    pub(crate) async fn admit_two(
        self: &Arc<Self>,
        chain: Chain,
        endpoints: Vec<Endpoint>,
    ) -> Result<Vec<Endpoint>, ApiError> {
        self.admit_agreeing_waiting(chain, endpoints, 2).await
    }

    async fn admit_agreeing_waiting(
        self: &Arc<Self>,
        chain: Chain,
        mut endpoints: Vec<Endpoint>,
        wanted: usize,
    ) -> Result<Vec<Endpoint>, ApiError> {
        endpoints.retain(|endpoint| asks_network(endpoint.api));
        let servers = |endpoints: &[Endpoint]| {
            let urls: Vec<String> = endpoints.iter().map(|e| e.url.clone()).collect();
            crate::api::http::servers(&urls)
        };
        let answer = |endpoint: &Endpoint| {
            let key = Key {
                chain,
                api: endpoint.api,
                url: endpoint.url.clone(),
            };
            match self.slots.lock().get(&key) {
                Some(Slot::Answered(outcome)) => Some(outcome.clone()),
                _ => None,
            }
        };
        let mut admitted = self.admit_waiting(chain, endpoints.clone(), wanted).await?;
        admitted.retain(|endpoint| answer(endpoint) != Some(Ok(false)));
        let mut there = endpoints;
        there.retain(|endpoint| !matches!(answer(endpoint), Some(Err(_))));
        if servers(&admitted) < servers(&there).min(2) {
            return Err(ApiError::Transport(
                "Too few servers could be confirmed to be on the network".into(),
            ));
        }
        Ok(admitted)
    }

    /// Whether `endpoint` named `chain`'s network: `false` where its API
    /// cannot be asked, or it answered without naming any. `Err` as
    /// [`Self::admit`].
    pub(crate) async fn names(self: &Arc<Self>, chain: Chain, endpoint: &Endpoint) -> Outcome {
        match self.standing(chain, endpoint) {
            Standing::Known(outcome) => outcome,
            Standing::Asking(outcome) => ended(outcome).await,
        }
    }

    /// The endpoints admitted once they are on `wanted` servers, or every
    /// check has ended.
    async fn admit_waiting(
        self: &Arc<Self>,
        chain: Chain,
        endpoints: Vec<Endpoint>,
        wanted: usize,
    ) -> Result<Vec<Endpoint>, ApiError> {
        use futures::StreamExt;
        let mut admitted: Vec<(usize, Endpoint)> = Vec::new();
        let mut refusals = Vec::new();
        let mut asking = futures::stream::FuturesUnordered::new();
        for (position, endpoint) in endpoints.into_iter().enumerate() {
            match self.standing(chain, &endpoint) {
                Standing::Known(Ok(_)) => admitted.push((position, endpoint)),
                Standing::Known(Err(error)) => refusals.push(error),
                Standing::Asking(outcome) => {
                    asking.push(async move { (position, endpoint, ended(outcome).await) })
                }
            }
        }
        let servers = |admitted: &[(usize, Endpoint)]| {
            let urls: Vec<String> = admitted.iter().map(|(_, e)| e.url.clone()).collect();
            crate::api::http::servers(&urls)
        };
        while servers(&admitted) < wanted {
            let Some((position, endpoint, outcome)) = asking.next().await else {
                break;
            };
            match outcome {
                Ok(_) => admitted.push((position, endpoint)),
                Err(error) => refusals.push(error),
            }
        }
        if !admitted.is_empty() || refusals.is_empty() {
            admitted.sort_by_key(|(position, _)| *position);
            return Ok(admitted.into_iter().map(|(_, endpoint)| endpoint).collect());
        }
        refusals.sort_by_key(|error| matches!(error, ApiError::WrongNetwork(_)));
        Err(refusals.swap_remove(0))
    }

    /// `endpoint`'s check, started now if it has not been asked or its last
    /// check got no answer.
    fn standing(self: &Arc<Self>, chain: Chain, endpoint: &Endpoint) -> Standing {
        if !asks_network(endpoint.api) {
            return Standing::Known(Ok(false));
        }
        let key = Key {
            chain,
            api: endpoint.api,
            url: endpoint.url.clone(),
        };
        let mut slots = self.slots.lock();
        match slots.get(&key) {
            Some(Slot::Answered(outcome)) => return Standing::Known(outcome.clone()),
            // A check whose task ended without sending an outcome, as when
            // its runtime shut down, is asked again.
            Some(Slot::Asking { outcome, .. }) if outcome.has_changed().is_ok() => {
                return Standing::Asking(outcome.clone());
            }
            _ => {}
        }
        let (sender, outcome) = tokio::sync::watch::channel(None);
        // Held weakly, so that the checks can drop, and abort the task, while
        // it runs. The slot is filled before the lock is released, which the
        // task waits for before it records its outcome.
        let checks = Arc::downgrade(self);
        let slot = key.clone();
        let task = tokio::spawn(async move {
            let found = verify_network(key.chain, key.api, &key.url).await;
            if let Some(checks) = checks.upgrade() {
                let mut slots = checks.slots.lock();
                if answered(&found) {
                    slots.insert(key, Slot::Answered(found.clone()));
                } else {
                    slots.remove(&key);
                }
            }
            sender.send_replace(Some(found));
        });
        slots.insert(
            slot,
            Slot::Asking {
                outcome: outcome.clone(),
                task: task.abort_handle(),
            },
        );
        Standing::Asking(outcome)
    }

    /// Forget every answer, as a new process would: each endpoint is asked
    /// again.
    #[cfg(test)]
    pub(crate) fn forget(&self) {
        self.slots.lock().clear();
    }

    /// Take `endpoint` to be on `chain`'s network without asking it: a
    /// test's own endpoints are, by construction.
    #[cfg(test)]
    pub(crate) fn assume(&self, chain: Chain, endpoint: &Endpoint) {
        self.slots.lock().insert(
            Key {
                chain,
                api: endpoint.api,
                url: endpoint.url.clone(),
            },
            Slot::Answered(Ok(true)),
        );
    }
}

#[cfg(test)]
#[path = "tests/network.rs"]
mod tests;
