//! A bounded scan session. Only addresses survive candidate generation.
//!
//! A scan sends every candidate address to a provider before any wallet
//! exists, so it never starts on its own: a front end begins it, can show
//! whom it will ask (`endpoints`) first, and advances it one batch at a time.
use super::*;
use crate::api::endpoint::EndpointApi;
use crate::derivation::funds_finder::{
    FundsFinderCandidate, FundsFinderRequest, SCANNED_ACCOUNTS, chain_candidates,
    generate_funds_finder_candidates,
};
use futures::{StreamExt, stream};

/// What a scan asks an endpoint of `api` on `chain`, of what the endpoint
/// declares: its [`FundsScan::read`]s, and nothing it does not contact.
fn asked_of(chain: Chain, api: EndpointApi) -> &'static [EndpointCapability] {
    use EndpointCapability::{Balance, History, TokenHistory};
    match api {
        // They serve the shielded scans of a wallet that exists.
        EndpointApi::Lightwalletd | EndpointApi::LitecoinP2p => &[],
        // An account's record on its nodes says whether it was used.
        _ if chain.is_cosmos() => &[Balance],
        // Token transfers are read apart from the coin's.
        EndpointApi::ToncenterV3 | EndpointApi::Nearblocks => &[History, TokenHistory],
        _ => &[Balance, History],
    }
}

#[derive(Clone, uniffi::Record)]
pub struct FundsScanRead {
    pub candidate: FundsFinderCandidate,
    pub balance: Option<NativeBalanceSummary>,
    pub funded: bool,
    /// Whether the account has been used: it holds funds, or its history
    /// has a transaction — an emptied account was still used. Without a
    /// history endpoint on the network, the balance alone decides.
    pub used: bool,
    /// Why this address could not be read. Typed, so a front end words it as
    /// it words any other failed call rather than showing transport detail.
    pub error: Option<SpectraBridgeError>,
}

/// One endpoint a scan will send candidate addresses to.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FundsScanEndpoint {
    pub chain_id: crate::registry::Chain,
    pub endpoint: String,
    pub capabilities: Vec<EndpointCapability>,
}
#[derive(Clone, uniffi::Record)]
pub struct FundsScanProgress {
    pub total: u32,
    pub checked: u32,
    pub complete: bool,
    pub reads: Vec<FundsScanRead>,
}
#[derive(Clone, uniffi::Object)]
pub struct FundsScan {
    service: WalletService,
    candidates: Arc<Vec<FundsFinderCandidate>>,
    checked: Arc<tokio::sync::Mutex<usize>>,
}
#[uniffi::export]
impl WalletService {
    /// Begin a scan of `request`'s phrase: on one network, its derivation
    /// profiles at the first accounts — the network page's "find used
    /// accounts" — or with no network, every mainnet that restores BIP-39 —
    /// Funds Finder. Derives the candidates and contacts nothing. Refused
    /// until a store has opened: a front end begins a scan without waiting for
    /// one, and only the store says whether to use Tor and which endpoints the
    /// user allows.
    pub fn begin_funds_scan(
        &self,
        request: FundsFinderRequest,
        chain_id: Option<crate::registry::Chain>,
    ) -> Result<Arc<FundsScan>, SpectraBridgeError> {
        // Only addresses outlive this call, however it ends.
        let request = zeroize::Zeroizing::new(request);
        crate::api::tor::require_known_policy()?;
        let candidates = match chain_id {
            Some(chain) => {
                // One account per phrase has nothing to find among: a
                // chain that walks no path, or a phrase that is one
                // account's key.
                if (chain.derivation_profiles().is_empty()
                    || crate::derivation::phrase::is_single_key(chain, &request.seed_phrase))
                    && !chain.has_wallet_versions()
                {
                    return Err(crate::derivation::error::DerivationError::refused(
                        "%@ derives one account from a phrase; there are no others to find.",
                        [chain.chain_display_name()],
                    )
                    .into());
                }
                crate::derivation::phrase::check_phrase(
                    chain,
                    &request.seed_phrase,
                    request.passphrase.as_deref(),
                )?;
                chain_candidates(
                    chain,
                    &request.seed_phrase,
                    request.passphrase.as_deref(),
                    SCANNED_ACCOUNTS,
                )
            }
            None => generate_funds_finder_candidates(&request)?,
        };
        if candidates.is_empty() {
            return Err(SpectraBridgeError::failure(
                "no scan candidates for this chain",
            ));
        }
        Ok(Arc::new(FundsScan {
            service: self.clone(),
            candidates: Arc::new(candidates),
            checked: Arc::new(tokio::sync::Mutex::new(0)),
        }))
    }
}
#[uniffi::export(async_runtime = "tokio")]
impl FundsScan {
    pub fn candidates(&self) -> Vec<FundsFinderCandidate> {
        self.candidates.to_vec()
    }
    /// The endpoints the scan may send its candidate addresses to, by
    /// network: those configured now, each asked only once it is found on its
    /// network. The scan does not wait for a front end to name them.
    pub async fn endpoints(&self) -> Vec<FundsScanEndpoint> {
        let mut chains: Vec<crate::registry::Chain> = Vec::new();
        for candidate in self.candidates.iter() {
            if !chains.contains(&candidate.chain_id) {
                chains.push(candidate.chain_id);
            }
        }
        let mut endpoints = Vec::new();
        for chain in chains {
            endpoints.extend(self.asked_on(chain).await);
        }
        endpoints
    }
    /// Cancellation leaves this batch unconsumed; a caller may retry it.
    pub async fn next_batch(&self) -> FundsScanProgress {
        let this = self.clone();
        crate::service::worker::run(async move {
            let this = &this;
            let mut checked = this.checked.lock().await;
            let end = (*checked + 4).min(this.candidates.len());
            // `buffered` keeps the candidates' order: the default profile
            // first, accounts ascending.
            let reads = stream::iter(this.candidates[*checked..end].iter().cloned())
                .map(|candidate| async { this.read(candidate).await })
                .buffered(4)
                .collect()
                .await;
            *checked = end;
            FundsScanProgress {
                total: this.candidates.len() as u32,
                checked: end as u32,
                complete: end == this.candidates.len(),
                reads,
            }
        })
        .await
    }
}
impl FundsScan {
    /// The endpoints on `chain` the scan contacts, each with what it is asked.
    async fn asked_on(&self, chain: Chain) -> Vec<FundsScanEndpoint> {
        self.service
            .configured_endpoints_on(chain)
            .await
            .into_iter()
            .filter_map(|endpoint| {
                let mut capabilities = endpoint.capabilities;
                capabilities.retain(|read| asked_of(chain, endpoint.api).contains(read));
                (!capabilities.is_empty()).then_some(FundsScanEndpoint {
                    chain_id: chain,
                    endpoint: endpoint.endpoint,
                    capabilities,
                })
            })
            .collect()
    }

    /// One candidate's balance, and when the balance is empty whether the
    /// account was used, where the network has an endpoint that says so. A
    /// failed read is reported as unread, never as an unused account.
    async fn read(&self, candidate: FundsFinderCandidate) -> FundsScanRead {
        let chain = candidate.chain_id;
        let address = candidate.address.clone();
        let result = async {
            let balance = self
                .service
                .fetch_native_balance_summary(chain, address.clone())
                .await?;
            let is_funded = funded(&balance.smallest_unit)?;
            let has_history = !is_funded
                && (chain.is_cosmos()
                    || self
                        .asked_on(chain)
                        .await
                        .iter()
                        .any(|e| e.capabilities.contains(&EndpointCapability::History)));
            let used =
                is_funded || (has_history && self.service.has_history(chain, &address).await?);
            Ok::<_, SpectraBridgeError>((balance, is_funded, used))
        }
        .await;
        match result {
            Ok((balance, funded, used)) => FundsScanRead {
                candidate,
                balance: Some(balance),
                funded,
                used,
                error: None,
            },
            Err(error) => FundsScanRead {
                candidate,
                balance: None,
                funded: false,
                used: false,
                error: Some(error),
            },
        }
    }
}

fn funded(raw: &str) -> Result<bool, SpectraBridgeError> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(SpectraBridgeError::failure("invalid smallest-unit balance"));
    }
    Ok(raw.bytes().any(|b| b != b'0'))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scan_distinguishes_zero_funds_and_invalid_reads() {
        assert!(!funded("000").unwrap());
        assert!(funded("100000000000000000000000000000000000000000000000001").unwrap());
        for raw in ["", "-1", "NaN", "0.1"] {
            assert!(funded(raw).is_err());
        }
    }
}

#[cfg(test)]
mod scan_tests {
    use super::*;
    use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::method};

    /// A TON mnemonic holds one account per wallet version, the default
    /// first, each the fixture's; a chain with one account per phrase still
    /// has nothing to find.
    #[test]
    fn a_ton_phrase_is_scanned_as_each_wallet_version() {
        use crate::derivation::ton::TonWalletVersion;
        use crate::registry::Chain;
        let mnemonics: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/fixtures/ton-mnemonics.json")).unwrap();
        let w5: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/fixtures/ton-w5.json")).unwrap();
        let mnemonic = mnemonics["mnemonics"][0]["mnemonic"].as_str().unwrap();
        let service = WalletService::new(Vec::new()).unwrap();
        let request = || FundsFinderRequest {
            seed_phrase: mnemonic.into(),
            passphrase: None,
        };
        let candidates = service
            .begin_funds_scan(request(), Some(Chain::Ton))
            .unwrap()
            .candidates();
        let found: Vec<_> = candidates
            .iter()
            .map(|c| (c.ton_wallet_version, c.address.as_str(), c.profile))
            .collect();
        assert_eq!(
            found,
            [
                (
                    Some(TonWalletVersion::W5),
                    w5["addresses"][0]["mainnet"].as_str().unwrap(),
                    None
                ),
                (
                    Some(TonWalletVersion::V4R2),
                    mnemonics["mnemonics"][0]["address"].as_str().unwrap(),
                    None
                ),
            ]
        );
        for chain in [Chain::Polkadot, Chain::Monero] {
            assert!(service.begin_funds_scan(request(), Some(chain)).is_err());
        }
    }
    #[tokio::test]
    async fn scan_reports_failed_reads_separately_and_finishes_batches() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(|request: &Request| {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let result = match body["params"][0].as_str().unwrap().chars().last().unwrap() {
                    '1' => json!("0x0"),
                    '2' => json!("0x1"),
                    _ => json!("invalid"),
                };
                ResponseTemplate::new(200)
                    .set_body_json(json!({"jsonrpc":"2.0","id":1,"result":result}))
            })
            .mount(&server)
            .await;
        let service = WalletService::serving(vec![ChainEndpoints {
            capabilities: EndpointCapability::ALL.to_vec(),
            chain_id: crate::registry::Chain::Ethereum,
            endpoints: vec![server.uri()],
        }])
        .unwrap();
        // No history endpoint on the network: the balance alone decides.
        let scan = FundsScan {
            service: (*service).clone(),
            checked: Arc::new(tokio::sync::Mutex::new(0)),
            candidates: Arc::new(
                (1..=3)
                    .map(|n| FundsFinderCandidate {
                        chain_id: crate::registry::Chain::Ethereum,
                        profile: None,
                        account: 0,
                        ton_wallet_version: None,
                        derivation_path: "fixture".into(),
                        address: format!("0x{n:040x}"),
                    })
                    .collect(),
            ),
        };
        let batch = scan.next_batch().await;
        assert_eq!(batch.checked, 3);
        assert!(batch.complete);
        assert!(!batch.reads[0].funded);
        assert!(batch.reads[0].error.is_none());
        assert!(batch.reads[1].funded);
        assert!(batch.reads[2].error.is_some());
        assert!(batch.reads[1].used && !batch.reads[0].used);
        assert!(scan.next_batch().await.reads.is_empty());
    }

    fn candidate(chain: Chain, account: u32, address: &str) -> FundsFinderCandidate {
        FundsFinderCandidate {
            chain_id: chain,
            profile: Some(crate::catalog::chains::DerivationProfile::Standard),
            account,
            ton_wallet_version: None,
            derivation_path: String::new(),
            address: address.into(),
        }
    }

    fn scan_of(service: &WalletService, candidates: Vec<FundsFinderCandidate>) -> FundsScan {
        FundsScan {
            service: service.clone(),
            checked: Arc::new(tokio::sync::Mutex::new(0)),
            candidates: Arc::new(candidates),
        }
    }

    /// Of the catalog's servers a scan names those it asks: not the nodes and
    /// servers that only a shielded wallet scans, and the one that lists a TON
    /// address's token transfers.
    #[tokio::test]
    async fn a_scan_names_no_server_it_does_not_ask() {
        let service = WalletService::new_catalog().unwrap();
        for (chain, api, named) in [
            (Chain::Litecoin, EndpointApi::LitecoinP2p, false),
            (Chain::Litecoin, EndpointApi::Blockbook, true),
            (Chain::Zcash, EndpointApi::Lightwalletd, false),
            (Chain::Zcash, EndpointApi::Blockbook, true),
            (Chain::Ton, EndpointApi::ToncenterV2, true),
            (Chain::Ton, EndpointApi::ToncenterV3, true),
        ] {
            let servers = service.configured_api_endpoints(chain, api, &[]).await;
            assert!(!servers.is_empty(), "{chain:?} {api:?}");
            let scan = scan_of(&service, vec![candidate(chain, 0, "address")]);
            let endpoints = scan.endpoints().await;
            for server in servers {
                assert_eq!(
                    endpoints.iter().any(|named| named.endpoint == server),
                    named,
                    "{server}"
                );
            }
        }
    }

    /// A Cosmos account's record says that it was used, on a node that keeps
    /// no transaction index too.
    #[tokio::test]
    async fn an_emptied_cosmos_account_is_used_without_a_history_endpoint() {
        use wiremock::matchers::path;
        let server = MockServer::start().await;
        for address in ["emptied", "unused"] {
            Mock::given(path(format!(
                "/cosmos/bank/v1beta1/balances/{address}/by_denom"
            )))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"balance": {"denom": "uatom", "amount": "0"}})),
            )
            .mount(&server)
            .await;
        }
        Mock::given(path("/cosmos/auth/v1beta1/accounts/emptied"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"account": {
                "@type": "/cosmos.auth.v1beta1.BaseAccount",
                "address": "emptied", "account_number": "7", "sequence": "3"
            }})))
            .mount(&server)
            .await;
        Mock::given(path("/cosmos/auth/v1beta1/accounts/unused"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "code": 5, "message": "account unused not found"
            })))
            .mount(&server)
            .await;
        let chain = Chain::CosmosHub;
        let service = WalletService::serving(vec![ChainEndpoints {
            capabilities: vec![EndpointCapability::Balance],
            chain_id: chain,
            endpoints: vec![server.uri()],
        }])
        .unwrap();
        let scan = scan_of(
            &service,
            vec![
                candidate(chain, 0, "emptied"),
                candidate(chain, 1, "unused"),
            ],
        );
        let reads = scan.next_batch().await.reads;
        assert!(reads.iter().all(|read| read.error.is_none()));
        assert_eq!(
            reads.iter().map(|read| read.used).collect::<Vec<_>>(),
            [true, false]
        );
    }

    /// An emptied account with history was used; a history read that fails
    /// is reported unread, not unused; the reads keep the candidates' order;
    /// and the scan names the endpoints it will ask before it asks them.
    #[tokio::test]
    async fn an_emptied_account_with_history_is_used_and_failures_stay_unread() {
        use wiremock::matchers::query_param;
        let server = MockServer::start().await;
        let address = |n: u8| format!("0x{n:040x}");
        Mock::given(method("POST"))
            .respond_with(move |request: &Request| {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let result = match body["params"][0].as_str() {
                    Some(address) if address.ends_with('2') => "0x5",
                    Some(_) => "0x0",
                    // The indexer's own `eth_chainId`.
                    None => "0x1",
                };
                ResponseTemplate::new(200)
                    .set_body_json(json!({"jsonrpc":"2.0","id":1,"result": result}))
            })
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(query_param("address", address(1)))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "1", "message": "OK", "result": [{
                    "hash": format!("0x{}", "ab".repeat(32)), "blockNumber": "42",
                    "timeStamp": "1700000000", "from": address(9), "to": address(1),
                    "value": "1", "gasPrice": "1", "gasUsed": "21000", "isError": "0",
                    "txreceipt_status": "1"
                }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(query_param("address", address(3)))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let chain = crate::registry::Chain::Ethereum;
        let service = WalletService::serving(vec![ChainEndpoints {
            capabilities: EndpointCapability::ALL.to_vec(),
            chain_id: chain,
            endpoints: vec![server.uri()],
        }])
        .unwrap();
        // The indexer at its own path: one URL is one endpoint.
        let indexer = format!("{}/scout", server.uri());
        {
            let mut state = service.wallet_state.write().await;
            state
                .settings
                .custom_endpoints
                .push(crate::service::CustomEndpoint {
                    chain_id: chain,
                    api: crate::api::endpoint::EndpointApi::Blockscout,
                    endpoint: indexer.clone(),
                    capabilities: vec![EndpointCapability::History],
                });
        }
        let candidates: Vec<_> = (1..=3)
            .map(|n| candidate(chain, u32::from(n) - 1, &address(n)))
            .collect();
        let scan = scan_of(&service, candidates.clone());
        assert_eq!(
            scan.endpoints().await,
            [
                FundsScanEndpoint {
                    chain_id: chain,
                    endpoint: indexer,
                    capabilities: vec![EndpointCapability::History],
                },
                FundsScanEndpoint {
                    chain_id: chain,
                    endpoint: server.uri(),
                    capabilities: vec![EndpointCapability::Balance],
                }
            ]
        );
        let reads = scan.next_batch().await.reads;
        assert_eq!(
            reads
                .iter()
                .map(|r| r.candidate.address.clone())
                .collect::<Vec<_>>(),
            candidates
                .iter()
                .map(|c| c.address.clone())
                .collect::<Vec<_>>()
        );
        assert!(!reads[0].funded && reads[0].used && reads[0].error.is_none());
        assert!(reads[1].funded && reads[1].used);
        assert!(!reads[2].used && reads[2].error.is_some());
    }
}
