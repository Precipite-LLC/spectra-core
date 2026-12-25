//! Embedded Tor client (Arti) + local SOCKS5 proxy.
//!
//! ## Lifecycle
//!
//! A process starts without knowing what the user chose: until a store opens
//! and names the policy, no request leaves the device ([`Policy`]).
//! WalletService reconciles committed settings after runtime registration.
//! Front ends provide a cache directory, render status and request reconnects.
//! Superseded bootstrap completions cannot reinstall a stopped proxy.
//!
//! ## Stream isolation
//!
//! The embedded client never carries two destinations on one circuit
//! ([`Destination`]). An exit then sees the traffic of one provider, and two
//! providers do not see one address at one time, which would tell them that
//! the wallets they serve belong together. Requests to the same provider may
//! share a circuit, and share a connection while it is kept open: a provider
//! can still tell that the addresses it is asked for belong together. A proxy
//! the user runs isolates, or does not, by its own rules.

use arti_client::config::CfgPath;
use arti_client::isolation::IsolationHelper;
use arti_client::{StreamPrefs, TorClient, TorClientConfig};
use parking_lot::Mutex;
use std::io;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, LazyLock};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::compat::FuturesAsyncReadCompatExt;
use tor_rtcompat::PreferredRuntime;

// ── Public FFI types ─────────────────────────────────────────────────────────

/// Tor lifecycle status surfaced to Swift via UniFFI.
#[derive(Debug, Clone, PartialEq, serde::Serialize, uniffi::Enum)]
pub enum TorStatus {
    /// Tor is not running. Requests go direct where the stored settings turn
    /// Tor off, and nowhere otherwise.
    Stopped,
    /// Arti is bootstrapping. `percent` is 0–100.
    Bootstrapping { percent: u8 },
    /// Tor is up; all HTTP routes through the SOCKS5 proxy.
    Ready,
    /// Bootstrap or proxy failed. `message` has the detail.
    Error { message: String },
}

enum TorInternalState {
    Stopped,
    Bootstrapping {
        percent: Arc<AtomicU8>,
        task: tokio::task::JoinHandle<()>,
    },
    Running {
        // Keep the client alive so the Tor circuits stay open.
        _client: Arc<TorClient<PreferredRuntime>>,
        proxy_task: tokio::task::JoinHandle<()>,
    },
    /// User supplied their own SOCKS5 proxy (e.g. Orbot). Arti is not running.
    CustomProxy,
    Error {
        message: String,
    },
}

static TOR_STATE: LazyLock<Mutex<TorInternalState>> =
    LazyLock::new(|| Mutex::new(TorInternalState::Stopped));

// ── Policy ───────────────────────────────────────────────────────────────────
//
// What the user asked for, as opposed to what Tor is currently doing.
// `AppSettings::tor_enabled` is core state; the service pushes it here when it
// opens a store and whenever the setting changes, so the HTTP layer can
// consult it without reading the store on every request.
//
// Tor on means nothing goes out in the clear. There is no setting that lets a
// request fall back to a direct connection while Tor connects or is down: the
// kill switch is what asking for Tor means, not an option beside it.
//
// The policy is the process's, not a service's: a `WalletService` with no
// store has none to state, and changing its settings states none either.

/// What the stored settings say about Tor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Policy {
    /// No store has been opened, or the one there is failed to open: the
    /// user may have asked for Tor, so nothing leaves the device.
    Unknown,
    Off,
    On,
}

/// The policy a process starts with. Core's own unit tests start with Tor
/// off, stated here for all of them: most ask a loopback server and open no
/// store. `core/tests/` links the crate as the apps and the CLI do.
const INITIAL_POLICY: Policy = if cfg!(test) {
    Policy::Off
} else {
    Policy::Unknown
};

static POLICY: Mutex<Policy> = Mutex::new(INITIAL_POLICY);

/// What a request is refused with while the policy is unknown.
pub(crate) const UNKNOWN_POLICY_MESSAGE: &str = "Nothing was sent: Spectra has not read its stored settings, so it does not know whether to use Tor. Reopen Spectra and try again.";

/// What a request is refused with while Tor was asked for and is not carrying
/// traffic, rather than sent in the clear.
pub(crate) const KILL_SWITCH_MESSAGE: &str =
    "Tor is not connected yet, so the request was not sent.";

/// Adopt the policy of the store a service has open, on opening it and on
/// change.
pub(crate) fn apply_policy(tor_enabled: bool) {
    *POLICY.lock() = if tor_enabled { Policy::On } else { Policy::Off };
}

/// Whether the stored settings are known to say Tor is off, which is what a
/// connection core cannot route waits for.
pub(crate) fn is_known_off() -> bool {
    *POLICY.lock() == Policy::Off
}

/// Refuse while the policy is unknown.
pub(crate) fn require_known_policy() -> Result<(), crate::error::SpectraBridgeError> {
    match *POLICY.lock() {
        Policy::Unknown => Err(crate::error::SpectraBridgeError::failure(
            UNKNOWN_POLICY_MESSAGE,
        )),
        Policy::Off | Policy::On => Ok(()),
    }
}

/// Why no request may leave the device now, or `None` when one may.
pub(crate) fn held_back() -> Option<&'static str> {
    with_routing_guard(|held| held)
}

/// Keep routing policy and the HTTP client snapshot in the same critical
/// section as transport switches. Otherwise a request can observe Ready,
/// then clone the direct client installed by a concurrent stop.
pub(crate) fn with_routing_guard<T>(read: impl FnOnce(Option<&'static str>) -> T) -> T {
    let state = TOR_STATE.lock();
    let carrying = matches!(
        *state,
        TorInternalState::Running { .. } | TorInternalState::CustomProxy
    );
    let policy = *POLICY.lock();
    read(verdict(policy, carrying))
}

/// The rule itself, over values rather than globals, so it can be asserted
/// without engaging a process-wide switch other tests share.
fn verdict(policy: Policy, carrying: bool) -> Option<&'static str> {
    match policy {
        Policy::Unknown => Some(UNKNOWN_POLICY_MESSAGE),
        Policy::On if !carrying => Some(KILL_SWITCH_MESSAGE),
        Policy::On | Policy::Off => None,
    }
}

// ── FFI surface ──────────────────────────────────────────────────────────────

#[derive(Clone, PartialEq, Eq)]
enum RuntimeConfiguration {
    Off,
    Embedded(String),
    Proxy(String),
}
static CONFIGURATION: LazyLock<Mutex<Option<RuntimeConfiguration>>> =
    LazyLock::new(|| Mutex::new(None));

/// Reconcile policy and transport atomically with respect to other reconciles.
/// The service calls this only with committed settings, under its state writer.
pub(crate) fn reconcile(
    settings: &crate::store::state::AppSettings,
    data_dir: &str,
    restart: bool,
) {
    let desired = if !settings.tor_enabled {
        RuntimeConfiguration::Off
    } else if settings.tor_use_custom_proxy {
        RuntimeConfiguration::Proxy(force_remote_dns(&settings.tor_custom_proxy_address))
    } else {
        RuntimeConfiguration::Embedded(data_dir.into())
    };
    let mut configuration = CONFIGURATION.lock();
    if !restart && configuration.as_ref() == Some(&desired) {
        apply_policy(settings.tor_enabled);
        return;
    }
    let mut state = TOR_STATE.lock();
    stop_runtime(&mut state);
    match &desired {
        RuntimeConfiguration::Off => {}
        RuntimeConfiguration::Proxy(url) => {
            crate::api::http::set_socks5_proxy(Some(url));
            *state = TorInternalState::CustomProxy;
        }
        // Arti dials the Tor network itself, past the HTTP client's guard.
        RuntimeConfiguration::Embedded(_)
            if crate::api::http::refuse_non_loopback("tor: embedded bootstrap") =>
        {
            *state = TorInternalState::Error {
                message: "loopback-only mode refused the embedded Tor bootstrap".into(),
            };
        }
        RuntimeConfiguration::Embedded(dir) => {
            let percent = Arc::new(AtomicU8::new(0));
            let task = tokio::spawn(bootstrap_tor(dir.clone(), percent.clone()));
            *state = TorInternalState::Bootstrapping { percent, task };
        }
    }
    // Under the state lock, once the transport it names is in place: a
    // request sees the old policy over the old transport or the new over the
    // new, never Tor wanted over a proxy that is not there yet.
    apply_policy(settings.tor_enabled);
    *configuration = Some(desired);
    drop(state);
    drop(configuration);
    publish_status();
}

fn stop_runtime(state: &mut TorInternalState) {
    match std::mem::replace(state, TorInternalState::Stopped) {
        TorInternalState::Running { proxy_task, .. } => proxy_task.abort(),
        TorInternalState::Bootstrapping { task, .. } => task.abort(),
        _ => {}
    }
    crate::api::http::set_socks5_proxy(None);
}

/// Force proxy-side ("remote") DNS resolution by upgrading a plain `socks5://`
/// URL to `socks5h://`. With the leaky `socks5://` form, reqwest resolves the
/// target hostname *locally* before connecting to the proxy, so every chain
/// provider lookup leaks to the device resolver / ISP even while Tor is up —
/// defeating the whole point of routing through Tor. `socks5h://` makes the
/// proxy (Tor) perform the lookup. Any other scheme is passed through untouched.
fn force_remote_dns(socks5_url: &str) -> String {
    match socks5_url.strip_prefix("socks5://") {
        Some(rest) => format!("socks5h://{rest}"),
        None => socks5_url.to_string(),
    }
}

/// The last published status, for subscribers. Every change to `TOR_STATE` or
/// the bootstrap percentage publishes, so a front end is told rather than
/// polling.
static STATUS: LazyLock<tokio::sync::watch::Sender<TorStatus>> =
    LazyLock::new(|| tokio::sync::watch::channel(TorStatus::Stopped).0);

/// Publish the current status if it changed. Call with `TOR_STATE` released.
fn publish_status() {
    let status = tor_status();
    STATUS.send_if_modified(|current| {
        let changed = *current != status;
        if changed {
            *current = status;
        }
        changed
    });
}

/// Status changes as they happen, starting from the current one.
pub(crate) fn subscribe_status() -> tokio::sync::watch::Receiver<TorStatus> {
    STATUS.subscribe()
}

/// Read the current Tor state. Cheap — just reads an atomic.
pub fn tor_status() -> TorStatus {
    match &*TOR_STATE.lock() {
        TorInternalState::Stopped => TorStatus::Stopped,
        TorInternalState::Bootstrapping { percent, .. } => TorStatus::Bootstrapping {
            percent: percent.load(Ordering::Relaxed),
        },
        TorInternalState::Running { .. } | TorInternalState::CustomProxy => TorStatus::Ready,
        TorInternalState::Error { message } => TorStatus::Error {
            message: message.clone(),
        },
    }
}

// ── Bootstrap task ───────────────────────────────────────────────────────────

fn is_current_bootstrap(state: &TorInternalState, percent: &Arc<AtomicU8>) -> bool {
    matches!(state, TorInternalState::Bootstrapping { percent: current, .. } if Arc::ptr_eq(current, percent))
}

async fn bootstrap_tor(data_dir: String, percent: Arc<AtomicU8>) {
    finish_bootstrap(data_dir, percent).await;
    publish_status();
}

async fn finish_bootstrap(data_dir: String, percent: Arc<AtomicU8>) {
    let result = async {
        let client = try_bootstrap(&data_dir, &percent).await?;
        // Bind before publishing Ready; use a free port to avoid collisions
        // with another Spectra process or a previous listener being aborted.
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|e| e.to_string())?;
        Ok::<_, String>((client, listener))
    }
    .await;
    let mut state = TOR_STATE.lock();
    if !is_current_bootstrap(&state, &percent) {
        return;
    }
    match result {
        Ok((client, listener)) => {
            let port = match listener.local_addr() {
                Ok(addr) => addr.port(),
                Err(error) => {
                    *state = TorInternalState::Error {
                        message: error.to_string(),
                    };
                    return;
                }
            };
            let proxy_task = tokio::spawn(run_socks5_proxy(client.clone(), listener));
            crate::api::http::set_socks5_proxy(Some(&format!("socks5h://127.0.0.1:{port}")));
            *state = TorInternalState::Running {
                _client: client,
                proxy_task,
            };
        }
        Err(message) => *state = TorInternalState::Error { message },
    }
}

async fn try_bootstrap(
    data_dir: &str,
    percent: &Arc<AtomicU8>,
) -> Result<Arc<TorClient<PreferredRuntime>>, String> {
    let mut builder = TorClientConfig::builder();
    builder
        .storage()
        .cache_dir(CfgPath::new(format!("{data_dir}/tor_cache")))
        .state_dir(CfgPath::new(format!("{data_dir}/tor_state")));
    let config = builder.build().map_err(|e| e.to_string())?;

    percent.store(5, Ordering::Relaxed);
    publish_status();

    let client = TorClient::builder()
        .config(config)
        .create_bootstrapped()
        .await
        .map_err(|e| e.to_string())?;

    percent.store(100, Ordering::Relaxed);
    publish_status();
    Ok(Arc::new(client))
}

// ── SOCKS5 proxy server ──────────────────────────────────────────────────────
//
// A minimal SOCKS5 CONNECT-only server. reqwest sends CONNECT requests for
// HTTPS targets; we parse the target address and open a Tor circuit to it,
// then relay bytes bidirectionally.

/// The host a stream goes to: streams to one may share a circuit, streams to
/// two never do. By host rather than by connection: a circuit each is what
/// Arti warns against, since it loads the network for no more privacy.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Destination(String);

impl IsolationHelper for Destination {
    fn compatible_same_type(&self, other: &Self) -> bool {
        self == other
    }
    fn join_same_type(&self, other: &Self) -> Option<Self> {
        (self == other).then(|| self.clone())
    }
}

/// The preferences of a stream to `host`. A host name is the same one in any
/// case and with or without its root's dot.
fn prefs_for(host: &str) -> StreamPrefs {
    let mut prefs = StreamPrefs::new();
    prefs.set_isolation(Destination(host.trim_end_matches('.').to_ascii_lowercase()));
    prefs
}

async fn run_socks5_proxy(tor: Arc<TorClient<PreferredRuntime>>, listener: TcpListener) {
    while let Ok((stream, _)) = listener.accept().await {
        let tor = tor.clone();
        tokio::spawn(async move {
            let _ = handle_socks5(stream, tor).await;
        });
    }
}

async fn handle_socks5(
    mut tcp: TcpStream,
    tor: Arc<TorClient<PreferredRuntime>>,
) -> io::Result<()> {
    // ── 1. Greeting ──────────────────────────────────────────────────────────
    let mut hdr = [0u8; 2];
    tcp.read_exact(&mut hdr).await?;
    if hdr[0] != 5 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "not SOCKS5"));
    }
    let nmethods = hdr[1] as usize;
    let mut methods = vec![0u8; nmethods];
    tcp.read_exact(&mut methods).await?;

    if !methods.contains(&0x00) {
        tcp.write_all(&[5, 0xFF]).await?;
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "no acceptable auth",
        ));
    }
    tcp.write_all(&[5, 0x00]).await?; // no-auth accepted

    // ── 2. CONNECT request ───────────────────────────────────────────────────
    let mut req = [0u8; 4];
    tcp.read_exact(&mut req).await?;
    // req: [VER=5, CMD, RSV, ATYP]
    if req[0] != 5 || req[1] != 0x01 {
        // Only CONNECT (0x01) is supported.
        tcp.write_all(&[5, 0x07, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "only CONNECT supported",
        ));
    }

    let host: String = match req[3] {
        0x01 => {
            // IPv4
            let mut a = [0u8; 4];
            tcp.read_exact(&mut a).await?;
            format!("{}.{}.{}.{}", a[0], a[1], a[2], a[3])
        }
        0x03 => {
            // Domain name
            let mut len = [0u8; 1];
            tcp.read_exact(&mut len).await?;
            let mut domain = vec![0u8; len[0] as usize];
            tcp.read_exact(&mut domain).await?;
            String::from_utf8(domain)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad domain encoding"))?
        }
        0x04 => {
            // IPv6
            let mut a = [0u8; 16];
            tcp.read_exact(&mut a).await?;
            std::net::Ipv6Addr::from(a).to_string()
        }
        _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "unknown ATYP")),
    };

    let mut port_buf = [0u8; 2];
    tcp.read_exact(&mut port_buf).await?;
    let port = u16::from_be_bytes(port_buf);

    // ── 3. Open Tor circuit to target ────────────────────────────────────────
    let tor_stream = tor
        .connect_with_prefs((host.as_str(), port), &prefs_for(&host))
        .await
        .map_err(|e| io::Error::new(io::ErrorKind::ConnectionRefused, e.to_string()))?;

    // ── 4. Success reply ─────────────────────────────────────────────────────
    // VER REP RSV ATYP BND.ADDR(0.0.0.0) BND.PORT(0)
    tcp.write_all(&[5, 0x00, 0, 0x01, 0, 0, 0, 0, 0, 0]).await?;

    // ── 5. Relay ─────────────────────────────────────────────────────────────
    // DataStream implements futures::AsyncRead/Write, not tokio's. Wrap it
    // with tokio_util::compat so copy_bidirectional gets its Unpin + tokio
    // trait bounds satisfied.
    let mut tor_compat = Box::pin(tor_stream.compat());
    tokio::io::copy_bidirectional(&mut tcp, &mut tor_compat).await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Nothing leaves while the policy is unknown, whatever transport is up,
    /// nor while Tor was asked for and carries no traffic: there is no setting
    /// to fall back to a direct connection.
    #[test]
    fn requests_are_held_back_until_the_policy_allows_them() {
        for (policy, carrying, held) in [
            (Policy::Unknown, false, Some(UNKNOWN_POLICY_MESSAGE)),
            (Policy::Unknown, true, Some(UNKNOWN_POLICY_MESSAGE)),
            (Policy::On, false, Some(KILL_SWITCH_MESSAGE)),
            (Policy::On, true, None),
            (Policy::Off, false, None),
            (Policy::Off, true, None),
        ] {
            assert_eq!(verdict(policy, carrying), held, "{policy:?} {carrying}");
        }
    }

    /// Streams to one host may share a circuit and streams to two may not,
    /// and a stream's preferences carry its host.
    #[test]
    fn a_circuit_carries_one_destination() {
        use arti_client::isolation::Isolation;
        let to = |host: &str| Destination(host.into());
        let (one, two) = (to("one.example"), to("two.example"));
        assert!(one.compatible(&to("one.example")));
        assert!(one.join(&to("one.example")).is_some());
        assert!(!one.compatible(&two));
        assert!(one.join(&two).is_none());
        for host in ["one.example", "ONE.example", "one.example."] {
            let prefs = format!("{:?}", prefs_for(host));
            assert!(prefs.contains(&format!("{one:?}")), "{prefs}");
        }
    }

    #[tokio::test]
    async fn stopped_or_replaced_bootstrap_cannot_publish_a_late_completion() {
        let old = Arc::new(AtomicU8::new(0));
        let task = tokio::spawn(std::future::pending());
        let abort = task.abort_handle();
        let mut state = TorInternalState::Bootstrapping {
            percent: old.clone(),
            task,
        };
        assert!(is_current_bootstrap(&state, &old));
        stop_runtime(&mut state);
        tokio::task::yield_now().await;
        assert!(abort.is_finished());
        assert!(!is_current_bootstrap(&state, &old));
        state = TorInternalState::CustomProxy;
        assert!(!is_current_bootstrap(&state, &old));
        let new = Arc::new(AtomicU8::new(0));
        state = TorInternalState::Bootstrapping {
            percent: new.clone(),
            task: tokio::spawn(std::future::pending()),
        };
        assert!(!is_current_bootstrap(&state, &old));
        assert!(is_current_bootstrap(&state, &new));
        stop_runtime(&mut state);
    }

    #[test]
    fn upgrades_leaky_socks5_scheme() {
        assert_eq!(
            force_remote_dns("socks5://127.0.0.1:9150"),
            "socks5h://127.0.0.1:9150"
        );
    }

    #[test]
    fn leaves_remote_dns_scheme_untouched() {
        assert_eq!(
            force_remote_dns("socks5h://127.0.0.1:9150"),
            "socks5h://127.0.0.1:9150"
        );
        // Non-socks schemes are passed through verbatim.
        assert_eq!(
            force_remote_dns("http://127.0.0.1:8080"),
            "http://127.0.0.1:8080"
        );
    }
}
