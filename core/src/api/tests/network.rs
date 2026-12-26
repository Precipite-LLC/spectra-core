use super::*;
use serde_json::json;
use std::time::Duration;
use wiremock::matchers::{any, body_partial_json, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// An Ethereum node answering `eth_chainId` with `chain_id`, asked exactly
/// `times` times before the server is dropped.
async fn evm_node(chain_id: &str, times: u64) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_partial_json(json!({"method": "eth_chainId"})))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"jsonrpc": "2.0", "id": 1, "result": chain_id})),
        )
        .expect(times)
        .mount(&server)
        .await;
    server
}

fn evm(server: &MockServer) -> Endpoint {
    Endpoint {
        api: EndpointApi::EvmJsonRpc,
        url: server.uri(),
    }
}

/// A node that names another network is never admitted, and is asked once:
/// its answer stands, however often its endpoints are asked for again.
#[tokio::test]
async fn an_endpoint_on_another_network_is_asked_once_and_never_admitted() {
    let checks = Arc::new(NetworkChecks::default());
    let sepolia = evm_node("0xaa36a7", 1).await;
    let mainnet = evm_node("0x1", 1).await;

    let refused = checks
        .admit(Chain::Ethereum, vec![evm(&sepolia)])
        .await
        .unwrap_err();
    assert!(matches!(refused, ApiError::WrongNetwork(_)), "{refused:?}");
    for _ in 0..3 {
        assert_eq!(
            checks
                .admit(Chain::Ethereum, vec![evm(&sepolia), evm(&mainnet)])
                .await,
            Ok(vec![evm(&mainnet)])
        );
    }
}

/// Requests that arrive while an endpoint's check is in flight wait for that
/// one check instead of each asking.
#[tokio::test]
async fn concurrent_requests_share_one_check() {
    let checks = Arc::new(NetworkChecks::default());
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"jsonrpc": "2.0", "id": 1, "result": "0x1"}))
                .set_delay(Duration::from_millis(200)),
        )
        .expect(1)
        .mount(&server)
        .await;
    let admitted = futures::future::join_all(
        (0..10).map(|_| checks.admit(Chain::Ethereum, vec![evm(&server)])),
    )
    .await;
    assert!(admitted.iter().all(|a| a == &Ok(vec![evm(&server)])));
}

/// Once an endpoint is admitted, a request does not wait for a slower
/// endpoint's check; that check runs on, once, and admits it for the
/// requests after it.
#[tokio::test]
async fn a_slow_check_runs_on_without_holding_up_requests() {
    let checks = Arc::new(NetworkChecks::default());
    let fast = evm_node("0x1", 1).await;
    let slow = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"jsonrpc": "2.0", "id": 1, "result": "0x1"}))
                .set_delay(Duration::from_millis(300)),
        )
        .expect(1)
        .mount(&slow)
        .await;
    let both = vec![evm(&fast), evm(&slow)];
    assert_eq!(
        checks.admit(Chain::Ethereum, both.clone()).await,
        Ok(vec![evm(&fast)])
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let admitted = checks.admit(Chain::Ethereum, both.clone()).await.unwrap();
        if admitted.len() == 2 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the slow check never ended"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A check that runs on ends with the checks that started it: once they
/// are dropped, an endpoint that has not answered is sent no retry.
#[tokio::test]
async fn a_check_ends_when_its_checks_are_dropped() {
    let checks = Arc::new(NetworkChecks::default());
    let fast = evm_node("0x1", 1).await;
    let failing = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&failing)
        .await;
    assert_eq!(
        checks
            .admit(Chain::Ethereum, vec![evm(&fast), evm(&failing)])
            .await,
        Ok(vec![evm(&fast)])
    );
    let asked = || async { failing.received_requests().await.unwrap().len() };
    tokio::time::timeout(Duration::from_secs(10), async {
        while asked().await == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the failing endpoint is asked");
    drop(checks);
    // Past the first retry's delay (`RetryProfile::ChainRead`, at most 420 ms).
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(asked().await, 1);
}

/// A request that weighs every endpoint waits for each one's check, and
/// gets them in the order it gave, whichever answered first; one that
/// answers nothing is left out.
#[tokio::test]
async fn a_request_for_every_endpoint_waits_for_each_check() {
    let checks = Arc::new(NetworkChecks::default());
    let fast = evm_node("0x1", 1).await;
    let slow = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"jsonrpc": "2.0", "id": 1, "result": "0x1"}))
                .set_delay(Duration::from_millis(300)),
        )
        .expect(1)
        .mount(&slow)
        .await;
    let silent = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&silent)
        .await;
    assert_eq!(
        checks
            .admit_every(Chain::Ethereum, vec![evm(&slow), evm(&silent), evm(&fast)])
            .await,
        Ok(vec![evm(&slow), evm(&fast)])
    );
    assert!(matches!(
        checks
            .admit_every(Chain::Ethereum, vec![evm(&silent)])
            .await,
        Err(ApiError::Status { status: 404, .. })
    ));
}

/// A read two servers have to answer alike waits for two of them, and not
/// for a third that does not answer its check.
#[tokio::test]
async fn a_request_for_two_servers_does_not_wait_for_a_third() {
    let checks = Arc::new(NetworkChecks::default());
    let (one, other) = (evm_node("0x1", 1).await, evm_node("0x1", 1).await);
    let silent = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(20)))
        .mount(&silent)
        .await;
    let endpoints = vec![evm(&silent), evm(&one), evm(&other)];
    assert_eq!(
        tokio::time::timeout(
            Duration::from_secs(10),
            checks.admit_two(Chain::Ethereum, endpoints)
        )
        .await
        .unwrap(),
        Ok(vec![evm(&one), evm(&other)])
    );
    // One that is on the network is not the only one there is while another
    // has given no answer.
    let failing = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&failing)
        .await;
    let endpoints = vec![evm(&one), evm(&failing)];
    assert!(checks.admit_two(Chain::Ethereum, endpoints).await.is_err());
}

/// A check that got no answer naming a network is not one: it is reported
/// apart from a wrong network, ahead of it, and asked again next time,
/// when the endpoint may answer.
#[tokio::test]
async fn a_check_without_an_answer_is_asked_again_and_reported_apart() {
    let checks = Arc::new(NetworkChecks::default());
    let flaky = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(404))
        .up_to_n_times(1)
        .expect(1)
        .mount(&flaky)
        .await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"jsonrpc": "2.0", "id": 1, "result": "0x1"})),
        )
        .expect(1)
        .mount(&flaky)
        .await;
    let sepolia = evm_node("0xaa36a7", 1).await;

    let refused = checks
        .admit(Chain::Ethereum, vec![evm(&sepolia), evm(&flaky)])
        .await
        .unwrap_err();
    assert!(
        matches!(refused, ApiError::Status { status: 404, .. }),
        "{refused:?}"
    );
    assert_eq!(
        checks
            .admit(Chain::Ethereum, vec![evm(&sepolia), evm(&flaky)])
            .await,
        Ok(vec![evm(&flaky)])
    );
    assert!(matches!(
        checks.admit(Chain::Ethereum, vec![evm(&sepolia)]).await,
        Err(ApiError::WrongNetwork(_))
    ));
}

/// An endpoint of an API that cannot name its network is admitted without
/// a request, as the health probe reports it; nothing configured is no
/// refusal.
#[tokio::test]
async fn an_api_that_cannot_name_its_network_is_admitted_unasked() {
    let checks = Arc::new(NetworkChecks::default());
    let explorer = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&explorer)
        .await;
    let fastnear = Endpoint {
        api: EndpointApi::Fastnear,
        url: explorer.uri(),
    };
    assert!(!asks_network(EndpointApi::Fastnear));
    assert_eq!(
        checks.admit(Chain::Near, vec![fastnear.clone()]).await,
        Ok(vec![fastnear.clone()])
    );
    assert_eq!(checks.admit(Chain::Near, vec![]).await, Ok(vec![]));
    // It is no server of a proof either.
    assert_eq!(
        checks.admit_agreeing(Chain::Near, vec![fastnear]).await,
        Ok(vec![])
    );
}

/// An indexer that names no network but names blocks is checked by one of
/// the network's own, and an explorer of an EVM network by its chain id: one
/// of another network answers nothing.
#[tokio::test]
async fn an_indexer_is_checked_by_its_networks_own_block_or_chain_id() {
    use EndpointApi as Api;
    use wiremock::matchers::path;
    // A block by height, as Blockbook, Insight, BlockCypher and NearBlocks
    // give it.
    let block = |hash: &str| json!({"blockHash": hash, "hash": hash, "data": {"block_hash": hash}});
    let genesis = |chain: Chain| json!({"height": 0, "blocks": [{"cid": chain.filecoin_genesis_cid().unwrap()}]});
    let tron = |chain: Chain| json!({"blockID": chain.tron_genesis_block_id().unwrap()});
    let chain_id = |id: &str| json!({"jsonrpc": "2.0", "id": 1, "result": id});
    for (chain, api, base, at, own, other) in [
        // Bitcoin Cash's first block after eCash split from it, and eCash's.
        (
            Chain::BitcoinCash,
            Api::Blockbook,
            "",
            "/api/v2/block-index/661648",
            block("0000000000000000029e471c41818d24b8b74c911071c4ef0b4a0509f9b5a8ce"),
            block("000000000000000004284c9d8b2c8ff731efeaec6be50729bdc9bd07f910757d"),
        ),
        (
            Chain::BitcoinGold,
            Api::Blockbook,
            "",
            "/api/v2/block-index/640650",
            block("000000059ec8884fa4fbbdbe46c09cfb4ecba281dfa2351a05084e817c1200ae"),
            block(&"0".repeat(64)),
        ),
        (
            Chain::Dogecoin,
            Api::Blockcypher,
            "",
            "/blocks/0",
            block("1a91e3dace36e2be3bf030a65679fe821aa1d6ef92e7c9902eb318182c355691"),
            block("bb0a78264637406b6360aad926284d544d7049f45189db5664f3c4d07350559e"),
        ),
        (
            Chain::Dash,
            Api::Blockbook,
            "",
            "/api/v2/block-index/0",
            block("00000ffd590b1485b3caadc19b22e6379c733355108f107a430458cdf3407ab6"),
            block("00000bafbc94add76cb75e2ec92894837288a481e5c005f6563d91623bf8bc2c"),
        ),
        // BitPay's Insight, which names blocks as Blockbook does.
        (
            Chain::DashTestnet,
            Api::Insight,
            "/insight-api",
            "/insight-api/block-index/0",
            block("00000bafbc94add76cb75e2ec92894837288a481e5c005f6563d91623bf8bc2c"),
            block("00000ffd590b1485b3caadc19b22e6379c733355108f107a430458cdf3407ab6"),
        ),
        // The testnet starts at a later height than mainnet's genesis.
        (
            Chain::Near,
            Api::Nearblocks,
            "",
            "/blocks/9820210",
            block("EPnLgE7iEq9s7yTkos96M3cWymH5avBAPm3qx3NXqR8H"),
            json!({"data": null}),
        ),
        (
            Chain::NearTestnet,
            Api::Nearblocks,
            "",
            "/blocks/42376888",
            block("FWJ9kR6KFWoyMoNjpLXXGHeuiy7tEY6GmoFeCA5yuc6b"),
            block("EPnLgE7iEq9s7yTkos96M3cWymH5avBAPm3qx3NXqR8H"),
        ),
        (
            Chain::Filecoin,
            Api::Filfox,
            "",
            "/tipset/0",
            genesis(Chain::Filecoin),
            genesis(Chain::FilecoinCalibration),
        ),
        // The node API beside the account API it is configured by.
        (
            Chain::Tron,
            Api::TrongridV1,
            "/v1/accounts",
            "/wallet/getblockbynum",
            tron(Chain::Tron),
            tron(Chain::TronNile),
        ),
        (
            Chain::Ethereum,
            Api::Blockscout,
            "",
            "/api/eth-rpc",
            chain_id("0x1"),
            chain_id("0xaa36a7"),
        ),
    ] {
        for (answer, on_it) in [(own, true), (other, false)] {
            let server = MockServer::start().await;
            Mock::given(path(at))
                .respond_with(ResponseTemplate::new(200).set_body_json(answer))
                .expect(1)
                .mount(&server)
                .await;
            match verify_network(chain, api, &format!("{}{base}", server.uri())).await {
                Ok(named) => assert!(named && on_it, "{chain}"),
                Err(ApiError::WrongNetwork(_)) => assert!(!on_it, "{chain}"),
                Err(error) => panic!("{chain}: {error}"),
            }
        }
    }
    // Routescan's URL names the network, and its server none: a URL of
    // another network's is refused unasked.
    let routescan = "http://127.0.0.1:1/v2/network/mainnet/evm/43114/etherscan";
    assert_eq!(
        verify_network(Chain::Avalanche, Api::Blockscout, routescan).await,
        Ok(false)
    );
    assert!(matches!(
        verify_network(Chain::AvalancheFuji, Api::Blockscout, routescan).await,
        Err(ApiError::WrongNetwork(_))
    ));
}

/// The key is the network an endpoint is configured for: one URL saved for
/// two networks is admitted for the one it names alone.
#[tokio::test]
async fn an_endpoint_is_checked_for_each_network_it_is_configured_for() {
    let checks = Arc::new(NetworkChecks::default());
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"jsonrpc": "2.0", "id": 1, "result": "0x1"})),
        )
        .expect(2)
        .mount(&server)
        .await;
    assert_eq!(
        checks.admit(Chain::Ethereum, vec![evm(&server)]).await,
        Ok(vec![evm(&server)])
    );
    assert!(matches!(
        checks
            .admit(Chain::EthereumSepolia, vec![evm(&server)])
            .await,
        Err(ApiError::WrongNetwork(_))
    ));
}

/// A read that takes two servers' word is refused while one of two could
/// not be asked its network, rather than taking the other for the only one
/// there is. A server on another network does not count, and neither does a
/// second URL of one.
#[tokio::test]
async fn two_servers_are_admitted_or_the_only_one_there_is() {
    let checks = Arc::new(NetworkChecks::default());
    let (first, second) = (evm_node("0x1", 1).await, evm_node("0x1", 1).await);
    let sepolia = evm_node("0xaa36a7", 1).await;
    let silent = Endpoint {
        api: EndpointApi::EvmJsonRpc,
        url: "http://127.0.0.1:1".into(),
    };
    let admit = |endpoints: Vec<Endpoint>| checks.admit_agreeing(Chain::Ethereum, endpoints);
    for alone in [
        vec![evm(&first)],
        vec![evm(&first), evm(&sepolia)],
        vec![evm(&first), evm(&second), silent.clone()],
    ] {
        let mut admitted = alone.clone();
        admitted.retain(|endpoint| *endpoint != silent && *endpoint != evm(&sepolia));
        assert_eq!(admit(alone).await, Ok(admitted));
    }
    let refused = admit(vec![evm(&first), silent]).await.unwrap_err();
    assert!(matches!(refused, ApiError::Transport(_)), "{refused:?}");
}

/// The APIs that name their network in their own words are asked for it: a
/// server that names the other network is refused.
#[tokio::test]
async fn an_api_is_asked_for_the_name_it_gives_its_network() {
    use wiremock::matchers::path;
    let main = json!({"chain": "main", "blocks": 1});
    let test = json!({"chain": "test", "blocks": 1});
    for (chain, testnet, api, at, mainnet_answer, testnet_answer) in [
        (
            Chain::BitcoinSV,
            Chain::BitcoinSVTestnet,
            EndpointApi::Whatsonchain,
            "/chain/info",
            &main,
            &test,
        ),
        (
            Chain::BitcoinCash,
            Chain::BitcoinCashTestnet,
            EndpointApi::BchRestV2,
            "/blockchain/getBlockchainInfo",
            &main,
            &test,
        ),
        (
            Chain::Decred,
            Chain::DecredTestnet,
            EndpointApi::Insight,
            "/status",
            &json!({"testnet": false, "blocks": 1}),
            &json!({"testnet": true, "blocks": 1}),
        ),
        // BitPay's Insight.
        (
            Chain::Decred,
            Chain::DecredTestnet,
            EndpointApi::Insight,
            "/status",
            &json!({"info": {"testnet": false, "blocks": 1}}),
            &json!({"info": {"testnet": true, "blocks": 1}}),
        ),
        (
            Chain::Kaspa,
            Chain::KaspaTestnet,
            EndpointApi::KaspaRest,
            "/info/blockdag",
            &json!({"networkName": "kaspa-mainnet", "blockCount": "1"}),
            &json!({"networkName": "kaspa-testnet-10", "blockCount": "1"}),
        ),
    ] {
        for (asked, answer, other) in [
            (chain, mainnet_answer, testnet_answer),
            (testnet, testnet_answer, mainnet_answer),
        ] {
            assert!(asks_network(api));
            for (answer, on_it) in [(answer, true), (other, false)] {
                let server = MockServer::start().await;
                Mock::given(path(at))
                    .respond_with(ResponseTemplate::new(200).set_body_json(answer))
                    .expect(1)
                    .mount(&server)
                    .await;
                match verify_network(asked, api, &server.uri()).await {
                    Ok(asked) => assert!(asked && on_it),
                    Err(ApiError::WrongNetwork(_)) => assert!(!on_it, "{asked}"),
                    Err(error) => panic!("{asked}: {error}"),
                }
            }
        }
    }
}

/// A server of `api` that answers `at` with `answer`, or has no such route.
async fn naming(
    api: EndpointApi,
    at: &str,
    answer: Option<&serde_json::Value>,
) -> (MockServer, Endpoint) {
    let server = MockServer::start().await;
    if let Some(answer) = answer {
        Mock::given(wiremock::matchers::path(at))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer))
            .expect(1)
            .mount(&server)
            .await;
    }
    let url = server.uri();
    (server, Endpoint { api, url })
}

/// A server that answers without naming a network, as it has no such route
/// or leaves the name out, is read from, and counts towards nothing that
/// takes two servers' word: not beside one that named the network, and not
/// as the only one there is.
#[tokio::test]
async fn a_server_that_names_no_network_is_read_and_proves_nothing() {
    let main = json!({"chain": "main", "blocks": 1});
    for (chain, api, at, named, nameless) in [
        (
            Chain::BitcoinSV,
            EndpointApi::Whatsonchain,
            "/chain/info",
            &main,
            json!({"blocks": 1}),
        ),
        (
            Chain::BitcoinCash,
            EndpointApi::BchRestV2,
            "/blockchain/getBlockchainInfo",
            &main,
            json!({"blocks": 1}),
        ),
        (
            Chain::Decred,
            EndpointApi::Insight,
            "/status",
            &json!({"testnet": false, "blocks": 1}),
            json!({"info": {"blocks": 1}}),
        ),
        (
            Chain::Kaspa,
            EndpointApi::KaspaRest,
            "/info/blockdag",
            &json!({"networkName": "kaspa-mainnet", "blockCount": "1"}),
            json!({"blockCount": "1"}),
        ),
        // A Blockscout instance never told its chain id.
        (
            Chain::Ethereum,
            EndpointApi::Blockscout,
            "/api/eth-rpc",
            &json!({"jsonrpc": "2.0", "id": 1, "result": "0x1"}),
            json!({"jsonrpc": "2.0", "id": 1, "result": null}),
        ),
    ] {
        let checks = Arc::new(NetworkChecks::default());
        let (_first, first) = naming(api, at, Some(named)).await;
        let (_second, second) = naming(api, at, Some(named)).await;
        // Both at once: a server started after another was dropped can take
        // its address, and what the checks remember of it.
        let unnamed = [
            naming(api, at, None).await,
            naming(api, at, Some(&nameless)).await,
        ];
        for (_server, unnamed) in &unnamed {
            let one = || vec![unnamed.clone()];
            assert_eq!(checks.admit(chain, one()).await, Ok(one()));
            assert_eq!(checks.names(chain, unnamed).await, Ok(false));
            for too_few in [one(), vec![first.clone(), unnamed.clone()]] {
                let proof = checks.admit_agreeing(chain, too_few).await;
                assert!(matches!(proof, Err(ApiError::Transport(_))), "{proof:?}");
            }
            let two = vec![first.clone(), second.clone()];
            assert_eq!(
                checks
                    .admit_agreeing(chain, [one(), two.clone()].concat())
                    .await,
                Ok(two)
            );
        }
        assert_eq!(checks.names(chain, &first).await, Ok(true));
    }
}

/// Only a definite answer is remembered as naming no network: a server that
/// failed, refused the question or answered something else is asked again.
#[tokio::test]
async fn a_failed_network_check_is_not_an_answer_without_a_name() {
    let (chain, api) = (Chain::BitcoinSV, EndpointApi::Whatsonchain);
    for failure in [
        ResponseTemplate::new(503),
        ResponseTemplate::new(403),
        ResponseTemplate::new(200).set_body_string("<html>Welcome</html>"),
        ResponseTemplate::new(200).set_body_json(json!({"error": "busy"})),
    ] {
        let server = MockServer::start().await;
        let failing = Mock::given(any())
            .respond_with(failure)
            .mount_as_scoped(&server)
            .await;
        let checks = Arc::new(NetworkChecks::default());
        let endpoint = Endpoint {
            api,
            url: server.uri(),
        };
        let one = || vec![endpoint.clone()];
        assert!(checks.names(chain, &endpoint).await.is_err());
        assert!(checks.admit(chain, one()).await.is_err());
        drop(failing);
        Mock::given(any())
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"chain": "main", "blocks": 1})),
            )
            .mount(&server)
            .await;
        assert_eq!(checks.admit(chain, one()).await, Ok(one()));
        assert_eq!(checks.names(chain, &endpoint).await, Ok(true));
    }
}
