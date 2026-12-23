//! Separate process: what leaves the device before a store has opened, which
//! a process can be asked only once. The library's own unit tests start with
//! the policy stated; this links the crate as the apps and the CLI do.
use spectra_core::{
    api::endpoint::{EndpointApi, endpoint_capability_options},
    api::tor::{TorStatus, tor_status},
    catalog::endpoints::EndpointRecord,
    derivation::funds_finder::FundsFinderRequest,
    error::SpectraBridgeError,
    registry::Chain,
    service::{WalletService, dapp_browser_opens},
    store::state::{AppSettingUpdate, StateCommand},
};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The host and port of a node on this device that answers nothing, and how
/// many connections were made to it.
async fn node() -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let connections = Arc::new(AtomicUsize::new(0));
    let counted = connections.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            counted.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    (address, connections)
}

/// A network on each way core connects: HTTP, gRPC and a raw connection.
const NETWORKS: [(Chain, EndpointApi, &str); 3] = [
    (Chain::Ethereum, EndpointApi::EvmJsonRpc, "http"),
    (Chain::Zcash, EndpointApi::Lightwalletd, "http"),
    (Chain::Litecoin, EndpointApi::LitecoinP2p, "tcp"),
];

/// Until a store opens nobody knows whether the user asked for Tor, so no
/// request leaves the device: not over HTTP, nor over the raw connections
/// gRPC and Litecoin's peers are dialled with, nor by asking a service without
/// a store to change or restart its transport. A store that fails to open
/// leaves it so, and the store's own answer ends it.
#[tokio::test]
async fn nothing_leaves_the_device_before_a_store_says_whether_to_use_tor() {
    const HELD: &str = "Nothing was sent: Spectra has not read its stored settings";
    let (node, connections) = node().await;
    let service = WalletService::new(
        NETWORKS
            .iter()
            .map(|(chain, api, scheme)| EndpointRecord {
                id: chain.str_id().into(),
                api: *api,
                chain_id: *chain,
                endpoint: format!("{scheme}://{node}"),
                capabilities: endpoint_capability_options(*chain, *api),
            })
            .collect(),
    )
    .unwrap();
    let connected = || connections.load(Ordering::SeqCst);
    let address = format!("0x{}", "11".repeat(20));
    let held = async || {
        let error = service
            .fetch_native_balance_summary(Chain::Ethereum, address.clone())
            .await
            .unwrap_err();
        assert!(error.to_string().starts_with(HELD), "{error}");
        assert!(
            matches!(error, SpectraBridgeError::Network { .. }),
            "{error:?}"
        );
        let client = spectra_core::api::http::HttpClient::shared().reqwest_client();
        assert!(client.get(format!("http://{node}")).send().await.is_err());
        let error = service.await_network_ready().await.unwrap_err();
        assert!(error.to_string().starts_with(HELD), "{error}");
        let scan = service.begin_funds_scan(
            FundsFinderRequest {
                seed_phrase: format!("{}about", "abandon ".repeat(11)),
                passphrase: None,
            },
            Some(Chain::Ethereum),
        );
        let error = scan.err().unwrap();
        assert!(error.to_string().starts_with(HELD), "{error}");
        assert!(!dapp_browser_opens());
        for (chain, ..) in NETWORKS {
            assert_eq!(service.probe_chain_endpoints(chain).await.unwrap().len(), 1);
            assert_eq!(connected(), 0, "{chain}");
        }
    };
    held().await;

    // A service without a store has settings nobody chose, and states no
    // policy with them.
    service
        .apply_state_command(StateCommand::SetAppSetting {
            update: AppSettingUpdate::UsePriceAlerts { value: false },
        })
        .await
        .unwrap();
    held().await;
    assert_eq!(service.reconnect_tor().await, TorStatus::Stopped);
    held().await;

    // A store that does not open states none either.
    let directory = tempfile::Builder::new()
        .prefix("spectra-test-")
        .tempdir()
        .unwrap();
    let damaged = directory.path().join("damaged.sqlite");
    std::fs::write(&damaged, b"not a database").unwrap();
    assert!(
        service
            .open_state(damaged.to_string_lossy().into())
            .await
            .is_err()
    );
    held().await;

    // One that opens does: a new store has Tor off.
    let store = directory.path().join("state.sqlite");
    service
        .open_state(store.to_string_lossy().into())
        .await
        .unwrap();
    service.await_network_ready().await.unwrap();
    assert!(dapp_browser_opens());
    for (chain, ..) in NETWORKS {
        let before = connected();
        service.probe_chain_endpoints(chain).await.unwrap();
        assert!(connected() > before, "{chain}");
    }

    // Tor on, with no transport yet: held back again, as before.
    let before = connected();
    service
        .apply_state_command(StateCommand::SetAppSetting {
            update: AppSettingUpdate::TorEnabled { value: true },
        })
        .await
        .unwrap();
    let error = service
        .fetch_native_balance_summary(Chain::Ethereum, address)
        .await
        .unwrap_err();
    assert!(
        error.to_string().starts_with("Tor is not connected yet"),
        "{error}"
    );
    assert!(!dapp_browser_opens());
    assert_eq!(tor_status(), TorStatus::Stopped);
    for (chain, ..) in NETWORKS {
        service.probe_chain_endpoints(chain).await.unwrap();
    }
    assert_eq!(connected(), before);
}
