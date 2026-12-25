//! The one shared `reqwest::Client`, which every HTTP request to a provider
//! takes with the Tor guard on it, and the retry policy of the requests made
//! here. An Internet Computer replica's and a Monero node's are made by their
//! own adapters, which take the client alone ([`HttpClient::reqwest_client`]).
//!
//! When moving a call site off Swift's URLSession: if the parsing already
//! lives here, export *transport + parse* as one async fn rather than handing
//! Swift a body to send back.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::RwLock;
use reqwest::{Client, Method, StatusCode};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::sync::LazyLock;
use tokio::time::sleep;

use crate::api::error::ApiError;

// ── Shared client

/// Process-wide shared `reqwest` client. Interior `RwLock` lets `tor.rs`
/// swap in a SOCKS5-proxied client at runtime without touching call sites.
static SHARED_CLIENT: LazyLock<Arc<HttpClient>> = LazyLock::new(|| Arc::new(HttpClient::new(None)));

pub struct HttpClient {
    inner: RwLock<Client>,
    /// The services whose requests take turns.
    spaced: Vec<Turns>,
}

/// The turns of requests to one service that limits how often a caller
/// without a key may ask.
struct Turns {
    host: &'static str,
    /// The least time between the starts of two requests.
    spacing: Duration,
    /// When the last request's turn came.
    last: tokio::sync::Mutex<Option<tokio::time::Instant>>,
}

impl Turns {
    fn new(host: &'static str, spacing: Duration) -> Self {
        Self {
            host,
            spacing,
            last: tokio::sync::Mutex::new(None),
        }
    }

    /// The services known to be limited so. TON Center documents one request
    /// a second. A request does not arrive as evenly as it leaves: 1.1
    /// seconds apart, one of eight was still refused on 2026-12-25, and 1.25
    /// apart none of ten, its two APIs' together. BlockCypher documents three
    /// a second.
    fn known() -> Vec<Self> {
        let ton_center = Duration::from_millis(1_250);
        vec![
            Self::new("toncenter.com", ton_center),
            Self::new("testnet.toncenter.com", ton_center),
            Self::new("api.blockcypher.com", Duration::from_millis(400)),
        ]
    }

    /// Wait for the next turn. Turns come in the order they were asked for,
    /// and a request dropped while it waits takes none.
    async fn next(&self) {
        let mut last = self.last.lock().await;
        if let Some(before) = *last {
            tokio::time::sleep_until(before + self.spacing).await;
        }
        *last = Some(tokio::time::Instant::now());
    }
}

/// How long a connection may take to open, a proxy's handshake included: an
/// HTTP request's, and a TCP dial's (`api::tcp`).
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The largest answer read whole, after decompression, where a caller names
/// no limit of its own. The largest a built-in endpoint gave on 2026-12-22
/// was 1.7 MB (CoinPaprika's tickers; Substrate metadata is 1.4 MB), and a
/// page of 25 Bitcoin transactions, each at the standard weight limit, is
/// 20 MB of witness hex.
const MAX_ANSWER_BYTES: usize = 32 * 1024 * 1024;

/// How much of a refusal's body is kept: a node's error object, not a page.
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

fn build_reqwest_client(proxy_url: Option<&str>) -> Client {
    or_blocked(try_build_client(proxy_url))
}

/// Fail closed: where the client meant for the requests cannot be built,
/// theirs is the blocked one. Any other would be a direct client without the
/// proxy, or without the rules below.
fn or_blocked(built: reqwest::Result<Client>) -> Client {
    built.unwrap_or_else(|_| BLOCKED_CLIENT.clone())
}

fn try_build_client(proxy_url: Option<&str>) -> reqwest::Result<Client> {
    // `https_only` is not set: loopback nodes and a node on the user's own
    // network are plain HTTP. A user's endpoint is held to
    // `allows_plain_http` where it is added, and a test of the catalog holds
    // that no row of it is plain HTTP.
    let mut builder = Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(Duration::from_secs(30))
        .gzip(true)
        // A request, with the addresses or the signed transaction in it, goes
        // to the endpoint it was made for or nowhere.
        .redirect(reqwest::redirect::Policy::none())
        // Only the proxy core was told to use: not one the process inherits.
        .no_proxy()
        .user_agent(concat!("spectra-core/", env!("CARGO_PKG_VERSION")));
    // Under test, keep no idle connections.
    //
    // This client is a process-wide singleton, and hyper binds each pooled
    // connection's dispatch task to whichever tokio runtime first drove it.
    // The app has one runtime for its lifetime, so pooling is free there. A
    // test binary has one runtime *per test*, each dropped when its test ends,
    // so a later test reusing a pooled connection gets "runtime dropped the
    // dispatch task" — a failure with nothing to do with what it was testing.
    //
    // Each request also asks the server to close the connection. The side
    // that closes first keeps its port in TIME_WAIT; left to the client,
    // that is one ephemeral port a request, and the suite's loopback
    // requests outrun the range.
    #[cfg(test)]
    {
        builder = builder.pool_max_idle_per_host(0).default_headers(
            reqwest::header::HeaderMap::from_iter([(
                reqwest::header::CONNECTION,
                reqwest::header::HeaderValue::from_static("close"),
            )]),
        );
    }
    // Listed first, so it sees every request before a user's proxy does.
    if LOOPBACK_JOURNAL.is_some() {
        builder = builder.proxy(reqwest::Proxy::custom(|url| {
            (!is_loopback(url) && refuse_non_loopback(url.as_str())).then_some(DEAD_PROXY)
        }));
    }
    builder = match proxy_url {
        Some(url) => builder.proxy(reqwest::Proxy::all(url)?),
        // Only a proxy reaches an onion service. Asked directly, the name
        // would go to a DNS resolver, whose answer is no onion service.
        None => builder.proxy(reqwest::Proxy::custom(|url| {
            url.host_str().is_some_and(is_onion).then_some(DEAD_PROXY)
        })),
    };
    builder.build()
}

/// The blocked client, built once — a request held back reaches for it.
static BLOCKED_CLIENT: LazyLock<Client> = LazyLock::new(build_blocked_client);

/// A proxy nothing listens on, so whatever is routed to it cannot connect.
const DEAD_PROXY: &str = "socks5h://127.0.0.1:1";

/// A client that cannot reach the network: every request is routed to a dead
/// loopback port. Used when a proxy was requested but could not be applied, so
/// connectivity breaks loudly instead of leaking over a direct connection.
///
/// Panics where even this cannot be built, which sends nothing either.
fn build_blocked_client() -> Client {
    Client::builder()
        .no_proxy()
        .proxy(reqwest::Proxy::all(DEAD_PROXY).expect("static proxy url is valid"))
        .build()
        .expect("the blocked client is built from constants")
}

// ── Plain HTTP

/// What a person reads when an endpoint is refused by [`allows_plain_http`].
pub(crate) const PLAIN_HTTP_MESSAGE: &str = "Use https:// for a remote endpoint. Plain http:// is only for this device, a private network address or an .onion host.";

/// Whether plain HTTP to `host` crosses no network a stranger can read or
/// rewrite it on: this device; an address of a private network (RFC 1918,
/// RFC 4193), where a person's own node is and no certificate authority
/// issues a certificate for it; or an onion service, which Tor encrypts to
/// the service itself. A name is none of these whatever it resolves to
/// today, `.local` ones included.
pub(crate) fn allows_plain_http(host: &str) -> bool {
    use std::net::IpAddr;
    is_loopback_host(host)
        || is_onion(host)
        || match bare_host(host).parse::<IpAddr>() {
            Ok(IpAddr::V4(address)) => address.is_private(),
            Ok(IpAddr::V6(address)) => address.is_unique_local(),
            Err(_) => false,
        }
}

/// Whether `host` names an onion service (RFC 7686).
pub(crate) fn is_onion(host: &str) -> bool {
    host.trim_end_matches('.')
        .rsplit_once('.')
        .is_some_and(|(_, last)| last.eq_ignore_ascii_case("onion"))
}

/// `host` without the brackets a URL puts around an IPv6 address.
fn bare_host(host: &str) -> &str {
    host.trim_start_matches('[').trim_end_matches(']')
}

fn is_loopback_host(host: &str) -> bool {
    let host = bare_host(host);
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

// ── Loopback-only mode

/// Names a journal file and confines the process to loopback hosts.
///
/// Set by `tests/acceptance`, which promises no external network: a
/// check that reached a live provider would pass or fail on the day's chain
/// state rather than on core's rules. Endpoint selection leaves remote
/// endpoints out ([`may_contact`]), so a chain is served by its loopback
/// fixtures alone. Any other destination is refused, never sent, and
/// journaled with the command that tried it, so the suite fails naming it
/// even when the refusal resembled the offline error the check expected.
const LOOPBACK_ONLY_ENV: &str = "SPECTRA_LOOPBACK_ONLY";

static LOOPBACK_JOURNAL: LazyLock<Option<std::path::PathBuf>> = LazyLock::new(|| {
    std::env::var_os(LOOPBACK_ONLY_ENV)
        .filter(|path| !path.is_empty())
        .map(Into::into)
});

fn is_loopback(url: &reqwest::Url) -> bool {
    url.host_str().is_some_and(is_loopback_host)
}

/// Whether this process may contact `url`: always, unless loopback-only
/// mode confines it to loopback hosts.
pub(crate) fn may_contact(url: &str) -> bool {
    LOOPBACK_JOURNAL.is_none() || reqwest::Url::parse(url).is_ok_and(|url| is_loopback(&url))
}

/// Set when a refusal could not be journaled, which the executable checks
/// before it exits ([`loopback_refusal_unjournaled`]).
static UNJOURNALED_REFUSAL: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Whether loopback-only mode refused a destination it could not journal.
/// A refusal nobody hears about is the silent pass the mode exists to
/// prevent, so an executable that confines itself fails when this is true:
/// the CLI exits 70. Core itself never exits the process.
pub fn loopback_refusal_unjournaled() -> bool {
    UNJOURNALED_REFUSAL.load(std::sync::atomic::Ordering::SeqCst)
}

/// In loopback-only mode, journal `target` and return true: the caller must
/// not reach it. Outside that mode, return false.
pub(crate) fn refuse_non_loopback(target: &str) -> bool {
    let Some(journal) = LOOPBACK_JOURNAL.as_ref() else {
        return false;
    };
    journal_refusal(journal, target);
    true
}

/// Append `target` to `journal` with the command that tried it, or mark the
/// refusal unjournaled.
fn journal_refusal(journal: &std::path::Path, target: &str) {
    use std::io::Write;
    let command = std::env::args().collect::<Vec<_>>().join(" ");
    // One write per line: raced requests journal concurrently, and an
    // appended write is only whole when it is a single one.
    let line = format!("{target}\t{command}\n");
    let written = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(journal)
        .and_then(|mut file| file.write_all(line.as_bytes()));
    if written.is_err() {
        eprintln!("{LOOPBACK_ONLY_ENV}: refused {target} and could not journal it");
        UNJOURNALED_REFUSAL.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

impl HttpClient {
    /// Read a REST resource from whichever base URL answers first.
    pub(crate) async fn get_path<T: serde::de::DeserializeOwned>(
        &self,
        endpoints: &[String],
        path: &str,
    ) -> Result<T, ApiError> {
        race(endpoints, |base| async move {
            self.get_json(
                &format!("{}{}", base.trim_end_matches('/'), path),
                RetryProfile::ChainRead,
            )
            .await
        })
        .await
    }

    fn new(proxy_url: Option<&str>) -> Self {
        Self {
            inner: RwLock::new(build_reqwest_client(proxy_url)),
            spaced: Turns::known(),
        }
    }

    /// Returns the process-wide singleton.
    pub fn shared() -> Arc<HttpClient> {
        SHARED_CLIENT.clone()
    }

    /// Rebuild the inner reqwest client with a new proxy setting.
    /// Called by `tor.rs` when Tor comes up or is stopped.
    pub(crate) fn set_proxy(&self, proxy_url: Option<&str>) {
        *self.inner.write() = build_reqwest_client(proxy_url);
    }

    /// Clone the inner reqwest client (cheap — it is an Arc internally).
    /// Callers must NOT hold this across a lock boundary.
    fn get_client(&self) -> Client {
        // The one choke point every HTTP request passes through, so a caller
        // that reaches for a client without checking the guards below still
        // cannot send in the clear, or before the stored Tor setting is known.
        // A connection that is not HTTP (gRPC, a Litecoin peer) is dialled by
        // `api::tcp`, under the same guard.
        crate::api::tor::with_routing_guard(|held| {
            if held.is_some() {
                BLOCKED_CLIENT.clone()
            } else {
                self.inner.read().clone()
            }
        })
    }

    /// The underlying reqwest client, for an adapter whose requests the
    /// helpers here do not cover (a CBOR status read, Monero's RPC transport).
    pub fn reqwest_client(&self) -> Client {
        self.get_client()
    }

    // ── Core request method

    /// The turns a request to `url` waits for, where its service has any.
    fn turns(&self, url: &str) -> Option<&Turns> {
        let url = reqwest::Url::parse(url).ok()?;
        let host = url.host_str()?;
        self.spaced.iter().find(|turns| turns.host == host)
    }

    /// Send one request to `url`, retrying transport failures, 429 and 5xx as
    /// `profile` allows, and return the first success. Any other status, a
    /// redirect included, is the service's answer and is not retried. Each
    /// attempt waits its turn at a service that has turns ([`Turns`]).
    async fn send_with_retry(
        &self,
        url: &str,
        build: impl Fn(&Client) -> reqwest::RequestBuilder,
        profile: RetryProfile,
    ) -> Result<reqwest::Response, ApiError> {
        if let Some(held) = crate::api::tor::held_back() {
            return Err(ApiError::Transport(held.into()));
        }
        let max_attempts = profile.max_attempts();
        let turns = self.turns(url);
        let mut last_err = String::new();
        let mut rate_limited = false;

        for attempt in 0..max_attempts {
            if attempt > 0 {
                sleep(profile.delay_for_attempt(attempt, rate_limited)).await;
            }
            if let Some(turns) = turns {
                turns.next().await;
            }
            match build(&self.get_client()).send().await {
                Err(e) => {
                    last_err = format_reqwest_error(&e);
                    rate_limited = e.status() == Some(StatusCode::TOO_MANY_REQUESTS);
                    if !profile.is_retryable_error(&e) {
                        break;
                    }
                }
                Ok(resp) => {
                    let status = resp.status();
                    let answered = profile == RetryProfile::GatewayRead
                        && status == StatusCode::INTERNAL_SERVER_ERROR;
                    if status == StatusCode::TOO_MANY_REQUESTS
                        || (status.is_server_error() && !answered)
                    {
                        last_err = format!("HTTP {status}");
                        rate_limited = status == StatusCode::TOO_MANY_REQUESTS;
                        continue;
                    }
                    if status.is_redirection() {
                        let to = resp
                            .headers()
                            .get(reqwest::header::LOCATION)
                            .map(|to| String::from_utf8_lossy(to.as_bytes()).into_owned())
                            .unwrap_or_default();
                        return Err(ApiError::Status {
                            status: status.as_u16(),
                            body: format!("redirect to {to}, not followed"),
                        });
                    }
                    if !status.is_success() {
                        return Err(ApiError::Status {
                            status: status.as_u16(),
                            body: error_body(resp).await,
                        });
                    }
                    return Ok(resp);
                }
            }
        }
        Err(ApiError::Transport(format!(
            "all {max_attempts} attempts failed: {last_err}"
        )))
    }

    async fn request_with_retry<T: DeserializeOwned>(
        &self,
        method: Method,
        url: &str,
        json_body: Option<&serde_json::Value>,
        headers: &HashMap<&str, &str>,
        profile: RetryProfile,
    ) -> Result<T, ApiError> {
        let resp = self
            .send_with_retry(
                url,
                |client| {
                    let mut req = client.request(method.clone(), url);
                    for (key, value) in headers {
                        req = req.header(*key, *value);
                    }
                    if let Some(body) = json_body {
                        req = req.json(body);
                    }
                    req
                },
                profile,
            )
            .await?;
        read_json(resp).await
    }

    // ── Convenience wrappers

    /// GET a file's bytes, refusing one larger than `limit`.
    pub(crate) async fn get_bytes(&self, url: &str, limit: usize) -> Result<Vec<u8>, ApiError> {
        let response = self
            .send_with_retry(url, |client| client.get(url), RetryProfile::ChainRead)
            .await?;
        read_whole(response, limit).await
    }

    /// GET a JSON response.
    pub async fn get_json<T: DeserializeOwned>(
        &self,
        url: &str,
        profile: RetryProfile,
    ) -> Result<T, ApiError> {
        self.request_with_retry(Method::GET, url, None, &HashMap::new(), profile)
            .await
    }

    /// Read provider pagination metadata without discarding response headers.
    pub(crate) async fn get_json_with_response_headers<T: DeserializeOwned>(
        &self,
        url: &str,
        profile: RetryProfile,
    ) -> Result<(T, reqwest::header::HeaderMap), ApiError> {
        let response = self
            .send_with_retry(url, |client| client.get(url), profile)
            .await?;
        let headers = response.headers().clone();
        Ok((read_json(response).await?, headers))
    }

    /// GET a JSON response with custom headers.
    pub async fn get_json_with_headers<T: DeserializeOwned>(
        &self,
        url: &str,
        headers: &HashMap<&str, &str>,
        profile: RetryProfile,
    ) -> Result<T, ApiError> {
        self.request_with_retry(Method::GET, url, None, headers, profile)
            .await
    }

    /// POST a JSON body and decode the JSON response.
    pub async fn post_json<B: Serialize, T: DeserializeOwned>(
        &self,
        url: &str,
        body: &B,
        profile: RetryProfile,
    ) -> Result<T, ApiError> {
        let json_body = serde_json::to_value(body).map_err(ApiError::invalid)?;
        self.request_with_retry(
            Method::POST,
            url,
            Some(&json_body),
            &HashMap::new(),
            profile,
        )
        .await
    }

    /// POST a raw body and return the successful answer's status and bytes.
    pub(crate) async fn post_bytes(
        &self,
        url: &str,
        content_type: &str,
        body: Vec<u8>,
        profile: RetryProfile,
    ) -> Result<(u16, Vec<u8>), ApiError> {
        let resp = self
            .send_with_retry(
                url,
                |client| {
                    client
                        .post(url)
                        .header("Content-Type", content_type)
                        .body(body.clone())
                },
                profile,
            )
            .await?;
        let status = resp.status().as_u16();
        Ok((status, read_whole(resp, MAX_ANSWER_BYTES).await?))
    }

    /// POST a text body (for broadcast endpoints that want a hex string).
    pub async fn post_text(
        &self,
        url: &str,
        body: String,
        profile: RetryProfile,
    ) -> Result<String, ApiError> {
        let (_, bytes) = self
            .post_bytes(url, "text/plain", body.into_bytes(), profile)
            .await?;
        String::from_utf8(bytes).map_err(ApiError::decode)
    }
}

// ── Retry profiles

/// Retry behaviour profiles, selected per call site by how costly a retry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryProfile {
    /// Standard chain read (balance, history, UTXO). 3 attempts.
    ChainRead,
    /// Send / broadcast. 2 attempts (less aggressive — avoid double-spend).
    ChainWrite,
    /// Health probe / diagnostics. 2 attempts with shorter delays.
    Diagnostics,
    /// A Cosmos SDK node's gRPC gateway: a chain read, except that an HTTP
    /// 500 is how the gateway writes an error the application returned (an
    /// unknown account, a failed simulation, a pruned height). That is an
    /// answer, with its reason in the body, not an outage to retry.
    GatewayRead,
}

impl RetryProfile {
    pub fn max_attempts(self) -> usize {
        match self {
            Self::ChainRead | Self::GatewayRead => 3,
            Self::ChainWrite => 2,
            Self::Diagnostics => 2,
        }
    }

    /// Delay before `attempt` (0-indexed; attempt 0 has no delay): the
    /// profile's base, doubling each retry, and after a 429 at least a
    /// second, doubling too — a rate limit's window is a second or more
    /// (TON Center's anonymous one is), so an earlier retry only spends
    /// another request inside it. Up to 20% jitter keeps requests refused
    /// together from retrying together.
    pub fn delay_for_attempt(self, attempt: usize, rate_limited: bool) -> Duration {
        let (base_ms, max_ms) = match self {
            Self::ChainRead | Self::GatewayRead => (350, 2000),
            Self::ChainWrite => (250, 1000),
            Self::Diagnostics => (200, 800),
        };
        let raw = base_ms * 2_u64.saturating_pow(attempt as u32 - 1);
        let mut clamped = raw.min(max_ms);
        if rate_limited {
            clamped = clamped.max(1000 << (attempt - 1).min(3));
        }
        let jitter = rand::Rng::gen_range(&mut rand::thread_rng(), 0..=clamped / 5);
        Duration::from_millis(clamped + jitter)
    }

    /// Whether the given reqwest error warrants a retry.
    pub fn is_retryable_error(self, err: &reqwest::Error) -> bool {
        if err.is_timeout() || err.is_connect() {
            return true;
        }
        if let Some(status) = err.status() {
            return status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error();
        }
        false
    }
}

// ── Tor proxy switch (called by tor.rs)

/// Replace the shared reqwest client with one that routes all traffic
/// through the given SOCKS5 URL, or remove the proxy when `None`.
/// Called by `crate::api::tor` when Arti finishes bootstrapping / is stopped.
pub(crate) fn set_socks5_proxy(proxy_url: Option<&str>) {
    *PROXY.write() = proxy_url.map(str::to_string);
    SHARED_CLIENT.set_proxy(proxy_url);
}

/// The proxy every request is routed through, as `set_socks5_proxy` last set
/// it: transports other than this client's, such as `grpc`, dial through it
/// too.
static PROXY: RwLock<Option<String>> = RwLock::new(None);

/// The SOCKS5 proxy in force, if any.
pub(crate) fn current_proxy() -> Option<String> {
    PROXY.read().clone()
}

// ── Fallback helpers

/// A response's body, read a chunk at a time; `None` once it passes `limit`
/// bytes, without reading the rest.
pub(crate) async fn read_limited(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Option<Vec<u8>>, ApiError> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| ApiError::Transport(format_reqwest_error(&error)))?
    {
        if bytes.len().saturating_add(chunk.len()) > limit {
            return Ok(None);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(Some(bytes))
}

/// A response's body, refused past `limit` bytes.
async fn read_whole(response: reqwest::Response, limit: usize) -> Result<Vec<u8>, ApiError> {
    let url = response.url().clone();
    let too_large = || ApiError::Decode(format!("{url}: larger than expected"));
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(too_large());
    }
    read_limited(response, limit).await?.ok_or_else(too_large)
}

/// A JSON answer of at most [`MAX_ANSWER_BYTES`].
async fn read_json<T: DeserializeOwned>(response: reqwest::Response) -> Result<T, ApiError> {
    Ok(serde_json::from_slice(
        &read_whole(response, MAX_ANSWER_BYTES).await?,
    )?)
}

/// The start of a refusal's body, up to [`MAX_ERROR_BODY_BYTES`]; what was
/// read of it where the connection fails, since the status is the answer.
async fn error_body(mut response: reqwest::Response) -> String {
    let mut bytes = Vec::new();
    while bytes.len() < MAX_ERROR_BODY_BYTES
        && let Ok(Some(chunk)) = response.chunk().await
    {
        let room = MAX_ERROR_BODY_BYTES - bytes.len();
        bytes.extend_from_slice(&chunk[..chunk.len().min(room)]);
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn format_reqwest_error(e: &reqwest::Error) -> String {
    let mut parts = vec![e.to_string()];
    let mut source: Option<&dyn std::error::Error> = std::error::Error::source(e);
    while let Some(s) = source {
        parts.push(s.to_string());
        source = s.source();
    }
    let mut flags = Vec::new();
    if e.is_timeout() {
        flags.push("timeout");
    }
    if e.is_connect() {
        flags.push("connect");
    }
    if e.is_request() {
        flags.push("request");
    }
    if e.is_body() {
        flags.push("body");
    }
    if e.is_decode() {
        flags.push("decode");
    }
    if !flags.is_empty() {
        parts.push(format!("flags=[{}]", flags.join(",")));
    }
    parts.join(" | ")
}

/// Ask every URL in `endpoints` at once and answer with the first success.
///
/// No endpoint is preferred and none waits for another to fail: a dead one
/// costs nothing while any other answers. The result is an error only when
/// every endpoint failed, and then it is the last failure.
pub async fn race<F, Fut, T, E>(endpoints: &[String], f: F) -> Result<T, E>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
    E: From<ApiError>,
{
    first_success(endpoints.iter().cloned().map(f)).await
}

/// Run every request at once; the first `Ok` wins and the rest are dropped.
pub(crate) async fn first_success<Fut, T, E>(
    requests: impl IntoIterator<Item = Fut>,
) -> Result<T, E>
where
    Fut: std::future::Future<Output = Result<T, E>>,
    E: From<ApiError>,
{
    use futures::StreamExt;
    let mut pending: futures::stream::FuturesUnordered<Fut> = requests.into_iter().collect();
    let mut last_err = None;
    while let Some(result) = pending.next().await {
        match result {
            Ok(value) => return Ok(value),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| ApiError::NoEndpoint.into()))
}

/// How many servers `endpoints` name: two URLs of one host and port are one.
pub(crate) fn servers(endpoints: &[String]) -> usize {
    endpoints
        .iter()
        .map(|endpoint| server(endpoint))
        .collect::<std::collections::BTreeSet<_>>()
        .len()
}

/// The host and port `endpoint` names.
pub(crate) fn server(endpoint: &str) -> String {
    let url = reqwest::Url::parse(endpoint).ok();
    url.as_ref()
        .and_then(|url| {
            Some(format!(
                "{}:{}",
                url.host_str()?,
                url.port_or_known_default()?
            ))
        })
        .unwrap_or_else(|| endpoint.to_string())
}

/// [`race`] where one answer is worth less than waiting: an answer `doubted`
/// names is taken only once two servers gave one, or the only server there
/// is. Any other answer still wins at once. With one such answer and no
/// second, the read fails as the last of the others did.
pub(crate) async fn race_agreed<F, Fut, T, E>(
    endpoints: &[String],
    doubted: impl Fn(&T) -> bool,
    f: F,
) -> Result<T, E>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
    E: From<ApiError>,
{
    use futures::StreamExt;
    let needed = servers(endpoints).min(2);
    let mut pending: futures::stream::FuturesUnordered<_> = endpoints
        .iter()
        .map(|endpoint| {
            let answer = f(endpoint.clone());
            async move { (server(endpoint), answer.await) }
        })
        .collect();
    let mut agreed = std::collections::BTreeSet::new();
    let mut last_err = None;
    while let Some((server, answer)) = pending.next().await {
        match answer {
            Ok(value) if doubted(&value) => {
                agreed.insert(server);
                if agreed.len() >= needed {
                    return Ok(value);
                }
            }
            Ok(value) => return Ok(value),
            Err(error) => last_err = Some(error),
        }
    }
    Err(last_err.unwrap_or_else(|| ApiError::NoEndpoint.into()))
}

/// How long the other servers have to answer once one has, where one
/// server's answer alone is refused ([`Answers::only`]): both retries of a
/// server that rate limits.
pub(crate) const AGREED_WITHIN: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });

/// The same where the answers there are will do without the others: each
/// build of a send waits this long for a server that never answers.
pub(crate) const WEIGHED_WITHIN: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 2 });

/// What the servers asked by [`answers`] came to.
pub(crate) struct Answers<T, E> {
    /// One answer from each server that gave one, in the order they came.
    pub given: Vec<T>,
    /// The error of each server that gave none.
    pub failed: Vec<E>,
    /// How many servers had not answered when the wait ended.
    pub late: usize,
}

/// Ask every URL in `endpoints` at once and take the first answer of each
/// server, for a value the answers are weighed for together. Ends once
/// `settled` finds the answers so far enough, told them and how many servers
/// have still to answer; once every server has answered or failed; or
/// `patience` after the first answer, so that a dead server does not hold up
/// the others.
pub(crate) async fn answers<F, Fut, T, E>(
    endpoints: &[String],
    patience: Duration,
    settled: impl Fn(&[T], usize) -> bool,
    f: F,
) -> Answers<T, E>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
{
    use futures::StreamExt;
    // How many of each server's URLs have still to answer.
    let mut waiting = std::collections::BTreeMap::<String, usize>::new();
    for endpoint in endpoints {
        *waiting.entry(server(endpoint)).or_default() += 1;
    }
    let mut pending: futures::stream::FuturesUnordered<_> = endpoints
        .iter()
        .map(|endpoint| {
            let answer = f(endpoint.clone());
            async move { (server(endpoint), answer.await) }
        })
        .collect();
    let (mut given, mut failed) = (Vec::new(), Vec::new());
    let mut deadline = None;
    while !waiting.is_empty() && !settled(&given, waiting.len()) {
        let next = match deadline {
            None => pending.next().await,
            Some(deadline) => tokio::time::timeout_at(deadline, pending.next())
                .await
                .unwrap_or(None),
        };
        let Some((server, answer)) = next else {
            break;
        };
        // A second URL of a server that has answered says nothing more.
        let Some(urls) = waiting.get_mut(&server) else {
            continue;
        };
        *urls -= 1;
        let last = *urls == 0;
        match answer {
            Ok(value) => {
                waiting.remove(&server);
                given.push(value);
                deadline.get_or_insert_with(|| tokio::time::Instant::now() + patience);
            }
            Err(error) if last => {
                waiting.remove(&server);
                failed.push(error);
            }
            Err(_) => {}
        }
    }
    Answers {
        given,
        failed,
        late: waiting.len(),
    }
}

impl<T> Answers<T, ApiError> {
    /// Why no server answered. One that serves another network is the
    /// reason only where every one does.
    pub(crate) fn failure(self) -> ApiError {
        self.failed
            .into_iter()
            .min_by_key(|error| matches!(error, ApiError::WrongNetwork(_)))
            .unwrap_or(ApiError::NoEndpoint)
    }

    /// The one answer given, where no other server is there to give one:
    /// refused where another failed or was late, since the only one that
    /// can be asked is not the only one there is. A server on another
    /// network is not there.
    pub(crate) fn only(mut self) -> Result<T, ApiError> {
        let silent = self
            .failed
            .iter()
            .any(|error| !matches!(error, ApiError::WrongNetwork(_)));
        match self.given.pop() {
            None => Err(self.failure()),
            Some(answer) if !silent && self.late == 0 => Ok(answer),
            Some(_) => Err(one_of_several()),
        }
    }
}

/// Why one server's answer is refused where the network has another that
/// gave none.
pub(crate) fn one_of_several() -> ApiError {
    ApiError::Transport(
        "Only one of the network's servers answered, and this takes two that agree. Try again."
            .into(),
    )
}

/// Why two servers' answers for one value are refused where they differ.
pub(crate) fn servers_disagree() -> ApiError {
    ApiError::rejected("The network's servers disagree, so this cannot be relied on. Try again.")
}

/// The answer two servers give alike, or the only server there is gives,
/// for a value that is one value on the network, which [`race`] would take
/// from whichever server answered first. Servers that all answer
/// differently are refused.
pub(crate) async fn agreed<F, Fut, T>(
    endpoints: &[String],
    same: impl Fn(&T, &T) -> bool,
    f: F,
) -> Result<T, ApiError>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<T, ApiError>>,
{
    agreed_with(endpoints, None, same, f).await
}

/// [`agreed`], where core may hold a figure of its own for the value: one
/// server that gives `known` is enough, and any other answer still takes two.
pub(crate) async fn agreed_with<F, Fut, T>(
    endpoints: &[String],
    known: Option<T>,
    same: impl Fn(&T, &T) -> bool,
    f: F,
) -> Result<T, ApiError>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<T, ApiError>>,
{
    let alike = |given: &[T]| {
        given
            .iter()
            .enumerate()
            .find(|&(index, one)| {
                known.as_ref().is_some_and(|known| same(one, known))
                    || given[index + 1..].iter().any(|other| same(one, other))
            })
            .map(|(index, _)| index)
    };
    let enough = |given: &[T], _| alike(given).is_some();
    let mut asked = answers(endpoints, AGREED_WITHIN, enough, f).await;
    if let Some(index) = alike(&asked.given) {
        return Ok(asked.given.swap_remove(index));
    }
    if asked.given.len() > 1 {
        return Err(servers_disagree());
    }
    asked.only()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// A doubted answer takes two servers, or the only one there is; any
    /// other wins alone, whatever the order they come in.
    #[tokio::test]
    async fn a_doubted_answer_takes_two_servers() {
        async fn read(endpoints: &[&str]) -> Result<char, ApiError> {
            let endpoints: Vec<String> = endpoints.iter().map(|e| e.to_string()).collect();
            race_agreed(
                &endpoints,
                |answer| *answer == 'x',
                |endpoint| async move {
                    // The last letter is what the endpoint answers.
                    match endpoint.chars().last().unwrap() {
                        '!' => Err(ApiError::rejected("cannot say")),
                        answer => Ok(answer),
                    }
                },
            )
            .await
        }
        let (a, b, c) = (
            "https://a.example/",
            "https://b.example/",
            "https://c.example/",
        );
        let of = |host: &str, answer: char| format!("{host}{answer}");
        for (endpoints, expected) in [
            (vec![of(a, 'x')], Some('x')),
            (vec![of(a, 'x'), of(b, 'x')], Some('x')),
            (vec![of(a, 'x'), of(b, '!')], None),
            (vec![of(a, 'x'), of(b, '!'), of(c, 'x')], Some('x')),
            (vec![of(a, 'x'), of(b, 'l')], Some('l')),
            (vec![of(a, '!'), of(b, 'l')], Some('l')),
            // One host twice is one server, whether or not it names its port.
            (
                vec![of(a, 'x'), of("https://a.example:443/v2/", 'x'), of(b, '!')],
                None,
            ),
            (
                vec![of(a, 'x'), of("https://a.example/v2/", 'x')],
                Some('x'),
            ),
            (
                vec![of(a, 'x'), of("https://a.example:8443/", 'x')],
                Some('x'),
            ),
        ] {
            let asked: Vec<&str> = endpoints.iter().map(String::as_str).collect();
            assert_eq!(read(&asked).await.ok(), expected, "{asked:?}");
        }
        assert!(read(&[]).await.is_err());
    }

    /// The last letter of each endpoint is what it answers: `!` fails, `?`
    /// serves another network, `~` never answers.
    async fn read_letter(endpoint: String) -> Result<char, ApiError> {
        match endpoint.chars().last().unwrap() {
            '!' => Err(ApiError::rejected("cannot say")),
            '?' => Err(ApiError::wrong_network("another network")),
            '~' => std::future::pending().await,
            answer => Ok(answer),
        }
    }

    /// `letters` as one server's endpoint each.
    fn lettered(letters: &str) -> Vec<String> {
        letters
            .chars()
            .enumerate()
            .map(|(host, letter)| format!("https://{host}.example/{letter}"))
            .collect()
    }

    /// A value the network has one of is taken from two servers that give
    /// it alike, or from the only server there is; two that differ are
    /// settled by a third or refused, and one that answers alone is refused
    /// where there is another. (The first answer was taken.)
    #[tokio::test]
    async fn a_value_is_agreed_by_two_servers() {
        const DISAGREE: &str = "The network's servers disagree";
        const ALONE: &str = "Only one of the network's servers answered";
        let cases = [
            ("x", Ok('x')),
            ("xx", Ok('x')),
            ("xy", Err(DISAGREE)),
            ("xyy", Ok('y')),
            ("xyz", Err(DISAGREE)),
            ("x!", Err(ALONE)),
            ("x~", Err(ALONE)),
            ("xy~", Err(DISAGREE)),
            ("~xx", Ok('x')),
            // The only server on the network.
            ("x?", Ok('x')),
            ("?!", Err("cannot say")),
            ("??", Err("another network")),
            ("", Err("No endpoint serves this request")),
        ];
        let read = |endpoints: Vec<String>| async move {
            agreed(&endpoints, |one, other| one == other, read_letter).await
        };
        // Together, since a server that never answers is waited for.
        let answers =
            futures::future::join_all(cases.iter().map(|(letters, _)| read(lettered(letters))))
                .await;
        for ((letters, expected), answer) in cases.into_iter().zip(answers) {
            match (answer, expected) {
                (Ok(answer), Ok(expected)) => assert_eq!(answer, expected, "{letters}"),
                (Err(error), Err(expected)) => {
                    assert!(error.to_string().contains(expected), "{letters}: {error}")
                }
                (answer, _) => panic!("{letters}: {answer:?}"),
            }
        }
        // Two endpoints of one host are one server's word.
        let one_host = ["https://a.example/x", "https://a.example/v2/x"].map(String::from);
        assert_eq!(read(one_host.to_vec()).await, Ok('x'));
        let mut two = one_host.to_vec();
        two.push("https://b.example/!".into());
        assert!(read(two).await.is_err());
    }

    /// The servers that answer are weighed without one that never does, once
    /// it has had its time; one that fails is not waited for.
    #[tokio::test]
    async fn a_silent_server_is_waited_for_only_so_long() {
        for (letters, waited) in [("x~y", true), ("x!y", false), ("xy", false)] {
            let started = std::time::Instant::now();
            let endpoints = lettered(letters);
            let asked = answers(&endpoints, WEIGHED_WITHIN, |_, _| false, read_letter).await;
            assert_eq!(asked.given, ['x', 'y'], "{letters}");
            assert_eq!(asked.late, usize::from(waited), "{letters}");
            assert_eq!(started.elapsed() >= WEIGHED_WITHIN, waited, "{letters}");
        }
    }

    /// Requests to a service with turns start its spacing apart, a retry
    /// among them, and one dropped while it waits takes no turn and holds up
    /// none after it. TON Center's two APIs share theirs; a host with no
    /// known limit, as every loopback one is, has none.
    #[tokio::test]
    async fn requests_to_a_limited_service_take_turns() {
        const SPACING: Duration = Duration::from_millis(100);
        let server = MockServer::start().await;
        Mock::given(path("/read"))
            .respond_with(ResponseTemplate::new(200).set_body_json(1))
            .mount(&server)
            .await;
        let client = HttpClient {
            inner: RwLock::new(build_reqwest_client(None)),
            spaced: vec![Turns::new("127.0.0.1", SPACING)],
        };
        let url = format!("{}/read", server.uri());
        let read = || client.get_json::<u32>(&url, RetryProfile::ChainRead);
        let started = tokio::time::Instant::now();
        let answers = futures::future::join_all([read(), read(), read()]).await;
        assert!(answers.iter().all(Result::is_ok), "{answers:?}");
        assert!(started.elapsed() >= SPACING * 2);

        let turns = Turns::new("a.example", SPACING);
        turns.next().await;
        let first = *turns.last.lock().await;
        let dropped = futures::future::join(turns.next(), turns.next());
        assert!(tokio::time::timeout(SPACING / 10, dropped).await.is_err());
        assert_eq!(*turns.last.lock().await, first);

        let client = HttpClient::new(None);
        let host = |url: &str| client.turns(url).map(|turns| turns.host);
        for (url, expected) in [
            ("https://toncenter.com/api/v2", Some("toncenter.com")),
            ("https://toncenter.com/api/v3/x?y=z", Some("toncenter.com")),
            (
                "https://testnet.toncenter.com/api/v2",
                Some("testnet.toncenter.com"),
            ),
            ("https://nottoncenter.com/api/v2", None),
            ("https://api.trongrid.io", None),
            (server.uri().as_str(), None),
        ] {
            assert_eq!(host(url), expected, "{url}");
        }
    }

    #[test]
    fn loopback_hosts_are_only_the_local_machine() {
        let loopback = |url: &str| is_loopback(&reqwest::Url::parse(url).unwrap());
        for url in [
            "http://127.0.0.1:8545",
            "http://127.9.9.9/",
            "http://localhost:3000/rpc",
            "http://LOCALHOST",
            "http://[::1]:9000",
        ] {
            assert!(loopback(url), "{url}");
        }
        for url in [
            "https://rpc.polkadot.io",
            "http://10.0.0.2:9050",
            "http://[::2]/",
            "http://localhost.example",
            "http://127.0.0.1.nip.io",
        ] {
            assert!(!loopback(url), "{url}");
        }
    }

    /// A refusal that cannot be journaled is marked for the executable to
    /// fail on, rather than ending the process from inside core.
    #[test]
    fn an_unjournaled_refusal_is_marked_not_exited() {
        let journal = crate::test_support::temp_path("loopback");
        journal_refusal(&journal, "https://written.invalid/");
        assert!(
            std::fs::read_to_string(&journal)
                .unwrap()
                .starts_with("https://written.invalid/\t")
        );
        assert!(!loopback_refusal_unjournaled());
        // A directory is no file to append to.
        journal_refusal(journal.parent().unwrap(), "https://unwritten.invalid/");
        assert!(loopback_refusal_unjournaled());
    }

    #[tokio::test]
    async fn post_bytes_sends_body_and_content_type() {
        use wiremock::matchers::header;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rpc"))
            .and(header("Content-Type", "application/cbor"))
            .respond_with(ResponseTemplate::new(202).set_body_string("ok"))
            .mount(&server)
            .await;
        let (status, body) = HttpClient::shared()
            .post_bytes(
                &format!("{}/rpc", server.uri()),
                "application/cbor",
                vec![1, 2],
                RetryProfile::Diagnostics,
            )
            .await
            .expect("ok");
        assert_eq!((status, body.as_slice()), (202, b"ok".as_slice()));
    }

    /// A 429 waits out the window — a second, then two — where any other
    /// retryable failure takes the profile's short doubling delay; jitter
    /// adds at most a fifth.
    #[test]
    fn a_rate_limit_waits_longer_than_a_failure() {
        let within =
            |delay: Duration, ms: u64| (ms..=ms + ms / 5).contains(&(delay.as_millis() as u64));
        for _ in 0..20 {
            assert!(within(
                RetryProfile::ChainRead.delay_for_attempt(1, false),
                350
            ));
            assert!(within(
                RetryProfile::ChainRead.delay_for_attempt(2, false),
                700
            ));
            assert!(within(
                RetryProfile::ChainRead.delay_for_attempt(1, true),
                1000
            ));
            assert!(within(
                RetryProfile::ChainRead.delay_for_attempt(2, true),
                2000
            ));
            assert!(within(
                RetryProfile::Diagnostics.delay_for_attempt(1, true),
                1000
            ));
        }
    }

    /// A refusal is the service's answer and keeps its status; only transport
    /// failures and 429/5xx are worth another attempt.
    #[tokio::test]
    async fn a_client_error_status_is_returned_not_retried() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404).set_body_string("gone"))
            .expect(1)
            .mount(&server)
            .await;
        let err = HttpClient::shared()
            .get_json::<serde_json::Value>(&server.uri(), RetryProfile::ChainRead)
            .await
            .unwrap_err();
        assert_eq!(
            err,
            ApiError::Status {
                status: 404,
                body: "gone".into()
            }
        );
        assert!(!err.is_transient());
    }

    /// Whether `client` reaches a server on this device.
    async fn reaches(client: Client) -> bool {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let answered = client.get(server.uri()).send().await.is_ok();
        assert_eq!(
            answered,
            !server.received_requests().await.unwrap().is_empty()
        );
        answered
    }

    /// A client that cannot be built, with a proxy asked for or without, is
    /// the blocked one, which reaches nothing, rather than a direct one.
    #[tokio::test]
    async fn a_client_that_fails_to_build_sends_nothing() {
        let unbuildable = || Client::builder().user_agent("\n").build();
        assert!(unbuildable().is_err());
        assert!(!reaches(or_blocked(unbuildable())).await);
        assert!(try_build_client(Some("not a proxy")).is_err());
        assert!(!reaches(build_reqwest_client(Some("not a proxy"))).await);
        assert!(reaches(build_reqwest_client(None)).await);
    }

    /// A redirect is the endpoint's answer: the host it names is not asked.
    #[tokio::test]
    async fn a_redirect_is_not_followed() {
        let other = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .mount(&other)
            .await;
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(
                ResponseTemplate::new(307)
                    .insert_header("Location", format!("{}/elsewhere", other.uri())),
            )
            .expect(2)
            .mount(&server)
            .await;
        let client = HttpClient::shared();
        for refused in [
            client
                .get_json::<serde_json::Value>(&server.uri(), RetryProfile::ChainRead)
                .await
                .unwrap_err(),
            client
                .post_text(&server.uri(), "signed".into(), RetryProfile::ChainWrite)
                .await
                .unwrap_err(),
        ] {
            assert_eq!(
                refused,
                ApiError::Status {
                    status: 307,
                    body: format!("redirect to {}/elsewhere, not followed", other.uri()),
                }
            );
        }
        assert!(other.received_requests().await.unwrap().is_empty());
    }

    /// A proxy in the environment does not carry the wallet's requests. The
    /// environment is read as a client is built, so the test runs itself
    /// again in a process that has one.
    #[tokio::test]
    async fn an_inherited_proxy_is_not_used() {
        const CHILD: &str = "SPECTRA_TEST_INHERITED_PROXY";
        if std::env::var_os(CHILD).is_some() {
            assert!(reaches(build_reqwest_client(None)).await);
            return;
        }
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "api::http::tests::an_inherited_proxy_is_not_used",
            ])
            .env(CHILD, "1");
        for name in ["http_proxy", "HTTP_PROXY", "all_proxy", "ALL_PROXY"] {
            child.env(name, "http://127.0.0.1:1");
        }
        for name in ["no_proxy", "NO_PROXY", "REQUEST_METHOD"] {
            child.env_remove(name);
        }
        let output = child.output().unwrap();
        let said = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && said.contains("1 passed"),
            "{said}"
        );
    }

    /// A loopback server that sends `head` and then body without end, and how
    /// many bytes of it were taken before the reader hung up.
    async fn endless(head: &'static str) -> (String, tokio::task::JoinHandle<usize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let sent = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request).await.unwrap();
            stream.write_all(head.as_bytes()).await.unwrap();
            let chunk = vec![b' '; 256 * 1024];
            let mut sent = 0;
            while sent < 4 * MAX_ANSWER_BYTES && stream.write_all(&chunk).await.is_ok() {
                sent += chunk.len();
            }
            sent
        });
        (url, sent)
    }

    /// An answer past the limit is refused without the rest being read: one
    /// that names its length before any of it, one that does not at the
    /// limit. A refusal's body is cut instead, since its status is the answer.
    #[tokio::test]
    async fn a_body_is_read_only_to_its_limit() {
        // What the sockets between the two hold beyond what was read.
        const BUFFERED: usize = 8 * 1024 * 1024;
        let client = HttpClient::shared();
        let (url, sent) = endless("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n").await;
        let refused = client
            .get_json::<serde_json::Value>(&url, RetryProfile::ChainRead)
            .await
            .unwrap_err();
        assert!(
            matches!(&refused, ApiError::Decode(message) if message.contains("larger than expected")),
            "{refused}"
        );
        assert!(sent.await.unwrap() < MAX_ANSWER_BYTES + BUFFERED);

        let (url, sent) = endless("HTTP/1.1 200 OK\r\nContent-Length: 99999999999\r\n\r\n").await;
        let refused = client
            .post_text(&url, String::new(), RetryProfile::ChainWrite)
            .await
            .unwrap_err();
        assert!(matches!(refused, ApiError::Decode(_)), "{refused}");
        assert!(sent.await.unwrap() < BUFFERED);

        let (url, sent) = endless("HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n").await;
        let refused = client
            .get_json::<serde_json::Value>(&url, RetryProfile::ChainRead)
            .await
            .unwrap_err();
        assert!(
            matches!(&refused, ApiError::Status { status: 400, body } if body.len() == MAX_ERROR_BODY_BYTES),
        );
        assert!(sent.await.unwrap() < MAX_ERROR_BODY_BYTES + BUFFERED);
    }

    /// The limit is on what a compressed answer opens to, not on what was
    /// sent.
    #[tokio::test]
    async fn a_compressed_answer_is_limited_as_it_opens() {
        // 1,000 spaces.
        let body =
            hex::decode("1f8b08000000000000ff53501805a360140c77000082e393cde8030000").unwrap();
        assert!(body.len() < 100);
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Encoding", "gzip")
                    .set_body_bytes(body),
            )
            .mount(&server)
            .await;
        for (limit, whole) in [(1000, true), (999, false)] {
            let response = HttpClient::shared()
                .reqwest_client()
                .get(server.uri())
                .send()
                .await
                .unwrap();
            assert_eq!(read_whole(response, limit).await.is_ok(), whole, "{limit}");
        }
    }

    #[test]
    fn plain_http_is_for_this_device_a_private_network_and_onion_hosts() {
        for host in [
            "localhost",
            "127.0.0.1",
            "[::1]",
            "::1",
            "10.0.0.2",
            "172.31.0.9",
            "192.168.1.20",
            "[fd12:3456::7]",
            "expyuzz4wqqyqhjn.onion",
            "node.EXAMPLE.Onion.",
        ] {
            assert!(allows_plain_http(host), "{host}");
        }
        for host in [
            "node.example",
            "8.8.8.8",
            "172.32.0.1",
            "192.169.0.1",
            // Shared by an ISP's customers, and link-local.
            "100.64.0.1",
            "169.254.1.1",
            "[2001:db8::1]",
            "192.168.1.20.nip.io",
            "node.local",
            "onion",
            "onion.example",
            "localhost.example",
        ] {
            assert!(!allows_plain_http(host), "{host}");
        }
    }

    /// Without a proxy an onion host is asked of no DNS resolver.
    #[tokio::test]
    async fn an_onion_host_is_not_resolved_without_a_proxy() {
        let error = build_reqwest_client(None)
            .get("http://expyuzz4wqqyqhjn.onion/")
            .send()
            .await
            .unwrap_err();
        let error = format_reqwest_error(&error);
        assert!(!error.contains("dns"), "{error}");
        assert!(error.contains("connect"), "{error}");
    }

    /// Every endpoint is asked at once: a slow or dead one listed first does
    /// not hold up one that answers, and only when all fail is it an error.
    #[tokio::test]
    async fn race_answers_with_whichever_endpoint_succeeds_first() {
        let slow = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string("slow")
                    .set_delay(Duration::from_secs(5)),
            )
            .mount(&slow)
            .await;
        let fast = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("fast"))
            .mount(&fast)
            .await;
        let get = |url: String| async move {
            HttpClient::shared()
                .reqwest_client()
                .get(url)
                .send()
                .await
                .map_err(|e| ApiError::Transport(e.to_string()))?
                .text()
                .await
                .map_err(|e| ApiError::Transport(e.to_string()))
        };
        let started = std::time::Instant::now();
        let answer = race(&[slow.uri(), fast.uri()], get).await.unwrap();
        assert_eq!(answer, "fast");
        assert!(started.elapsed() < Duration::from_secs(2));

        let failing = |url: String| async move { Err::<(), _>(ApiError::Transport(url)) };
        assert!(race(&["a".into(), "b".into()], failing).await.is_err());
        assert_eq!(race(&[], failing).await, Err(ApiError::NoEndpoint));
    }
}
