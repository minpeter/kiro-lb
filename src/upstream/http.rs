//! Kiro HTTP transport: retries, 403 token refresh, endpoint rotation, the
//! proxy chain, and the concurrency gate. The body is serialized once, in the
//! exact compact form the payload guard measured.

use bytes::Bytes;
use parking_lot::Mutex;
use rand::Rng;
use regex::Regex;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;

use crate::auth::{AuthError, KiroAuth};
use crate::errors::{is_suspension_error, reason_of};
use crate::upstream::endpoints;
use crate::{config, settings, store, utils};

pub struct UpstreamResponse {
    pub status: u16,
    pub headers: reqwest::header::HeaderMap,
    pub body: UpstreamBody,
    pub permits: Vec<ConcurrencyPermit>,
}

pub enum UpstreamBody {
    Stream(reqwest::Response),
    Bytes(Bytes),
}

impl UpstreamResponse {
    pub async fn bytes(self) -> Bytes {
        match self.body {
            UpstreamBody::Bytes(b) => b,
            UpstreamBody::Stream(r) => tokio::time::timeout(
                Duration::from_secs_f64(config::ERROR_BODY_READ_TIMEOUT),
                r.bytes(),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default(),
        }
    }

    pub async fn text(self) -> String {
        String::from_utf8_lossy(&self.bytes().await).into_owned()
    }

    pub fn into_stream(self) -> (crate::stream_core::ByteStream, Vec<ConcurrencyPermit>) {
        use futures_util::StreamExt;
        let permits = self.permits;
        let s: crate::stream_core::ByteStream = match self.body {
            UpstreamBody::Stream(r) => Box::pin(r.bytes_stream()),
            UpstreamBody::Bytes(b) => {
                Box::pin(futures_util::stream::once(async move { Ok(b) }).boxed())
            }
        };
        (s, permits)
    }
}

#[derive(Debug)]
pub enum TransportError {
    Http { status: u16, detail: String },
    Auth(AuthError),
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TransportError::Http { detail, .. } => f.write_str(detail),
            TransportError::Auth(e) => e.fmt(f),
        }
    }
}

// ----- proxy chain ---------------------------------------------------------------------

pub const PROXY_SCHEMES: [&str; 6] = ["http", "https", "socks5", "socks5h", "socks4", "socks4a"];
const PROXY_COOLDOWN: f64 = 60.0;

fn credentials_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"://([^:/@]+):([^@]*)@").unwrap())
}

pub fn mask_proxy(url: &str) -> String {
    credentials_re().replace(url, "://$1:***@").into_owned()
}

pub fn normalize_proxy(raw: &Value) -> Result<String, String> {
    let candidate = raw
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("proxy must be a non-empty string")?;
    let candidate = if candidate.contains('|') && !candidate.contains("://") {
        let (scheme, rest) = candidate.split_once('|').unwrap();
        let scheme = scheme.trim().to_lowercase();
        if !PROXY_SCHEMES.contains(&scheme.as_str()) {
            return Err(format!(
                "unsupported scheme '{scheme}'; use one of {}",
                PROXY_SCHEMES.join(", ")
            ));
        }
        format!("{scheme}://{}", rest.trim())
    } else if !candidate.contains("://") {
        format!("http://{candidate}")
    } else {
        candidate.to_owned()
    };
    let scheme = candidate.split("://").next().unwrap_or("").to_lowercase();
    if !PROXY_SCHEMES.contains(&scheme.as_str()) {
        return Err(format!(
            "unsupported scheme '{scheme}'; use one of {}",
            PROXY_SCHEMES.join(", ")
        ));
    }
    let parsed = reqwest::Url::parse(&candidate)
        .map_err(|e| format!("could not parse '{candidate}': {e}"))?;
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(format!("missing host in '{candidate}'"));
    }
    Ok(candidate)
}

pub fn validate_proxies(entries: &Value) -> Result<Vec<String>, String> {
    let list = match entries {
        Value::Null => return Ok(vec![]),
        Value::Array(a) => a,
        _ => return Err("expected a list of proxies".into()),
    };
    let mut seen: Vec<String> = Vec::new();
    for e in list {
        let url = normalize_proxy(e)?;
        if !seen.contains(&url) {
            seen.push(url);
        }
    }
    Ok(seen)
}

#[derive(Default)]
struct ProxyState {
    chain: Vec<String>,
    cooldowns: HashMap<String, Instant>,
    clients: HashMap<String, reqwest::Client>,
}

static PROXIES: Mutex<Option<ProxyState>> = Mutex::new(None);

fn with_proxies<T>(f: impl FnOnce(&mut ProxyState) -> T) -> T {
    f(PROXIES.lock().get_or_insert_with(ProxyState::default))
}

pub fn load_proxies() {
    let urls = store::load_setting("proxy_chain")
        .map(|v| validate_proxies(&v))
        .unwrap_or(Ok(vec![]));
    let urls = urls.unwrap_or_else(|e| {
        tracing::warn!("[Proxy] Ignoring persisted chain: {e}");
        vec![]
    });
    if !urls.is_empty() {
        tracing::info!(
            "[Proxy] Chain: {}",
            urls.iter()
                .map(|u| mask_proxy(u))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    with_proxies(|s| {
        s.chain = urls;
        s.cooldowns.clear();
    });
}

pub fn set_proxies(entries: &Value) -> Result<Result<Vec<String>, String>, String> {
    let urls = validate_proxies(entries)?;
    if let Err(e) = store::save_setting("proxy_chain", &serde_json::json!(urls)) {
        return Ok(Err(e.to_string()));
    }
    with_proxies(|s| {
        s.chain = urls.clone();
        s.cooldowns.clear();
    });
    Ok(Ok(urls))
}

fn proxy_cooling(s: &mut ProxyState, url: &str) -> bool {
    match s.cooldowns.get(url) {
        Some(until) if *until > Instant::now() => true,
        Some(_) => {
            s.cooldowns.remove(url);
            false
        }
        None => false,
    }
}

pub fn proxy_status() -> Vec<Value> {
    with_proxies(|s| {
        let chain = s.chain.clone();
        chain
            .iter()
            .map(|u| serde_json::json!({"url": mask_proxy(u), "cooling": proxy_cooling(s, u)}))
            .collect()
    })
}

fn proxy_attempt_order() -> Vec<String> {
    with_proxies(|s| {
        let chain = s.chain.clone();
        let (cooling, ready): (Vec<String>, Vec<String>) =
            chain.into_iter().partition(|u| proxy_cooling(s, u));
        ready.into_iter().chain(cooling).collect()
    })
}

/// A person reads a reply for longer than 90s, so the old idle timeout closed
/// the connection before almost every prompt and each one paid a fresh TLS
/// handshake to Kiro (~340ms). Kiro closes a silent HTTP/1.1 connection after
/// 250–400s (measured 2026-11-01), so HTTP/1.1 connections are retired at 240s,
/// before a request can be written to a socket Kiro is closing.
/// UPSTREAM_HTTP2=true restores HTTP/2 with a PING every 20s, which keeps a
/// connection alive for 30 minutes but is not what any Kiro client sends.
pub const POOL_IDLE_SECONDS: u64 = 30 * 60;
pub const HTTP1_POOL_IDLE_SECONDS: u64 = 240;
pub const HTTP2_PING_SECONDS: u64 = 20;
pub const HTTP2_PING_TIMEOUT_SECONDS: u64 = 10;

pub fn build_client(proxy: Option<&str>) -> reqwest::Client {
    upstream_builder(proxy).build().expect("http client")
}

/// The Kiro CLI speaks HTTP/1.1 and offers no ALPN at all, so the TLS config is
/// built here instead of letting the HTTP client advertise `http/1.1`.
fn tls_config(http2: bool) -> rustls::ClientConfig {
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("tls protocol versions")
    .with_root_certificates(roots)
    .with_no_client_auth();
    if http2 {
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    }
    config
}

/// The upstream client settings, exposed so tests can build the same client
/// against a local server.
pub fn upstream_builder(proxy: Option<&str>) -> reqwest::ClientBuilder {
    let http2 = config::get().upstream_http2;
    let mut b = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs_f64(
            config::get().streaming_read_timeout.max(1.0),
        ))
        .pool_idle_timeout(Duration::from_secs(if http2 {
            POOL_IDLE_SECONDS
        } else {
            HTTP1_POOL_IDLE_SECONDS
        }))
        .pool_max_idle_per_host(64)
        .tcp_nodelay(true)
        .tcp_keepalive(Duration::from_secs(30))
        .use_preconfigured_tls(tls_config(http2));
    b = if http2 {
        b.http2_keep_alive_interval(Duration::from_secs(HTTP2_PING_SECONDS))
            .http2_keep_alive_timeout(Duration::from_secs(HTTP2_PING_TIMEOUT_SECONDS))
            .http2_keep_alive_while_idle(true)
            .http2_adaptive_window(true)
    } else {
        b.http1_only()
    };
    if let Some(p) = proxy {
        if let Ok(px) = reqwest::Proxy::all(p) {
            b = b.proxy(px);
        }
    } else if !config::get().vpn_proxy_url.is_empty() {
        let raw = &config::get().vpn_proxy_url;
        let url = if raw.contains("://") {
            raw.clone()
        } else {
            format!("http://{raw}")
        };
        if let Ok(px) = reqwest::Proxy::all(&url) {
            b = b.proxy(px);
        }
    }
    b
}

fn client_for_proxy(url: &str) -> reqwest::Client {
    with_proxies(|s| {
        s.clients
            .entry(url.to_owned())
            .or_insert_with(|| build_client(Some(url)))
            .clone()
    })
}

// Separate pools from the legacy/injected clients: their redirect and retry
// policies cannot be inspected or safely changed after construction. None uses
// the same configured VPN/system proxy behavior as production build_client.
static ONCE_CLIENTS: Mutex<Option<HashMap<Option<String>, Arc<reqwest::Client>>>> =
    Mutex::new(None);

fn client_for_once(proxy: Option<&str>) -> Result<Arc<reqwest::Client>, TransportError> {
    let mut guard = ONCE_CLIENTS.lock();
    let clients = guard.get_or_insert_with(HashMap::new);
    let key = proxy.map(str::to_owned);
    if let Some(client) = clients.get(&key) {
        return Ok(client.clone());
    }
    let client = Arc::new(
        upstream_builder(proxy)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(|_| TransportError::Http {
                status: 502,
                detail: "Transport configuration failed.".into(),
            })?,
    );
    clients.insert(key, client.clone());
    Ok(client)
}

async fn send_once(
    request: reqwest::RequestBuilder,
    proxy: Option<&str>,
) -> Result<reqwest::Response, TransportError> {
    match request.send().await {
        Ok(response) => {
            if let Some(proxy) = proxy {
                with_proxies(|s| {
                    s.cooldowns.remove(proxy);
                });
            }
            Ok(response)
        }
        Err(error) => {
            if let Some(proxy) = proxy.filter(|_| is_transport(&error)) {
                with_proxies(|s| {
                    s.cooldowns.insert(
                        proxy.to_owned(),
                        Instant::now() + Duration::from_secs_f64(PROXY_COOLDOWN),
                    );
                });
            }
            let (status, detail) = network_detail(&error);
            Err(TransportError::Http { status, detail })
        }
    }
}

// ----- concurrency gate ----------------------------------------------------------------

struct GateState {
    limit: usize,
    held: usize,
}

struct DynamicGate {
    state: Mutex<GateState>,
    notify: Notify,
}

impl DynamicGate {
    fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(GateState { limit, held: 0 }),
            notify: Notify::new(),
        })
    }

    fn set_limit(&self, limit: usize) {
        let wake = {
            let mut state = self.state.lock();
            state.limit = limit;
            limit == 0 || state.held < limit
        };
        if wake {
            self.notify.notify_waiters();
        }
    }

    fn load(&self) -> (usize, usize) {
        let state = self.state.lock();
        (state.held, state.limit)
    }
}

pub struct ConcurrencyPermit {
    gate: Arc<DynamicGate>,
}

impl Drop for ConcurrencyPermit {
    fn drop(&mut self) {
        let wake = {
            let mut state = self.gate.state.lock();
            state.held = state.held.saturating_sub(1);
            state.limit == 0 || state.held < state.limit
        };
        if wake {
            self.gate.notify.notify_waiters();
        }
    }
}

#[derive(Default)]
struct Gates {
    global: Option<Arc<DynamicGate>>,
    accounts: HashMap<String, Arc<DynamicGate>>,
    waiting: HashMap<String, i64>,
}

static GATES: Mutex<Option<Gates>> = Mutex::new(None);

/// Updates an existing gate's limit in place instead of swapping in a fresh
/// semaphore, so in-flight permits always count against the new cap.
fn gate(slot: &mut Option<Arc<DynamicGate>>, limit: usize) -> Option<Arc<DynamicGate>> {
    if limit == 0 {
        if let Some(existing) = slot.as_ref() {
            existing.set_limit(0);
            if existing.load().0 == 0 && Arc::strong_count(existing) == 1 {
                *slot = None;
            }
        }
        return None;
    }
    match slot {
        Some(existing) => {
            existing.set_limit(limit);
            Some(existing.clone())
        }
        None => {
            let created = DynamicGate::new(limit);
            *slot = Some(created.clone());
            Some(created)
        }
    }
}

pub fn sync_concurrency_limits() {
    let t = settings::tunables();
    let global_limit = t.max_concurrency.max(0) as usize;
    let account_limit = t.max_account_concurrency.max(0) as usize;
    if let Some(gates) = GATES.lock().as_mut() {
        let _ = gate(&mut gates.global, global_limit);
        let keys: Vec<String> = gates.accounts.keys().cloned().collect();
        for key in keys {
            let mut slot = gates.accounts.remove(&key);
            let _ = gate(&mut slot, account_limit);
            if let Some(existing) = slot {
                gates.accounts.insert(key, existing);
            }
        }
    }
}

pub fn reset_concurrency() {
    *GATES.lock() = None;
    reset_rpm_buckets();
}

/// Current use of an account's generation slots. `None` means per-account
/// concurrency is unlimited.
pub fn account_concurrency_load(account: &str) -> Option<(usize, usize)> {
    let limit = settings::tunables().max_account_concurrency.max(0) as usize;
    if limit == 0 {
        return None;
    }
    let held = GATES
        .lock()
        .as_ref()
        .and_then(|gates| gates.accounts.get(account))
        .map(|gate| gate.load().0)
        .unwrap_or(0);
    Some((held, limit))
}

async fn acquire(
    gate: Arc<DynamicGate>,
    deadline: Instant,
    timeout: f64,
    label: &str,
) -> Result<ConcurrencyPermit, TransportError> {
    loop {
        let notified = gate.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let limit_snapshot = {
            let mut state = gate.state.lock();
            if state.limit == 0 || state.held < state.limit {
                state.held += 1;
                return Ok(ConcurrencyPermit { gate: gate.clone() });
            }
            state.limit
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || tokio::time::timeout(remaining, notified).await.is_err() {
            let msg =
                format!("waited {timeout:.0}s for a {label} slot with {limit_snapshot} in flight");
            tracing::warn!("[Concurrency] Rejected a request: {msg}");
            return Err(TransportError::Http {
                status: 503,
                detail: format!("Gateway is at capacity: {msg}"),
            });
        }
    }
}

fn queue_deadline() -> (Instant, f64) {
    let timeout = settings::tunables().queue_timeout_seconds.max(1) as f64;
    (Instant::now() + Duration::from_secs_f64(timeout), timeout)
}

pub async fn concurrency_slot(account: &str) -> Result<Vec<ConcurrencyPermit>, TransportError> {
    let (deadline, timeout) = queue_deadline();
    concurrency_slot_until(account, deadline, timeout).await
}

async fn concurrency_slot_until(
    account: &str,
    deadline: Instant,
    timeout: f64,
) -> Result<Vec<ConcurrencyPermit>, TransportError> {
    let t = settings::tunables();
    let (global_limit, account_limit) = (
        t.max_concurrency.max(0) as usize,
        t.max_account_concurrency.max(0) as usize,
    );
    if global_limit == 0 && account_limit == 0 {
        return Ok(vec![]);
    }
    let (g, a) = {
        let mut guard = GATES.lock();
        let gates = guard.get_or_insert_with(Gates::default);
        let g = gate(&mut gates.global, global_limit);
        let mut slot = gates.accounts.remove(account);
        let a = if account.is_empty() {
            None
        } else {
            gate(&mut slot, account_limit)
        };
        if let Some(s) = slot {
            gates.accounts.insert(account.to_owned(), s);
        }
        *gates.waiting.entry(account.to_owned()).or_insert(0) += 1;
        (g, a)
    };
    let _waiting = WaitingGuard(account.to_owned());
    let mut permits = Vec::new();
    let result = async {
        if let Some(g) = g {
            permits.push(acquire(g, deadline, timeout, "global").await?);
        }
        if let Some(a) = a {
            permits.push(acquire(a, deadline, timeout, "per-account").await?);
        }
        Ok::<(), TransportError>(())
    }
    .await;
    result.map(|_| permits)
}

/// Decrements the queue depth when acquisition ends, including when the
/// waiting future is dropped by a client disconnect.
struct WaitingGuard(String);

impl Drop for WaitingGuard {
    fn drop(&mut self) {
        if let Some(gates) = GATES.lock().as_mut() {
            if let Some(n) = gates.waiting.get_mut(&self.0) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    gates.waiting.remove(&self.0);
                }
            }
        }
    }
}

// ----- per-account token-bucket RPM pacer ----------------------------------------------

pub fn effective_rpm_burst(rpm: usize, configured_burst: usize) -> usize {
    if rpm == 0 {
        return 0;
    }
    if configured_burst > 0 {
        configured_burst
    } else {
        (rpm / 6).clamp(2, 10).min(rpm).max(1)
    }
}

#[derive(Clone, Debug)]
pub struct TokenBucket {
    tokens: f64,
    last_refill: Instant,
    last_dispatch: Option<Instant>,
}

impl TokenBucket {
    pub fn new(now: Instant, capacity: usize) -> Self {
        let cap = capacity.max(1) as f64;
        Self {
            tokens: cap,
            last_refill: now,
            last_dispatch: None,
        }
    }

    fn refill_at(&mut self, now: Instant, rpm: usize, burst: usize) {
        let cap = effective_rpm_burst(rpm, burst).max(1) as f64;
        let elapsed = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        if rpm > 0 && elapsed > 0.0 {
            let refill_per_sec = rpm as f64 / 60.0;
            self.tokens = (self.tokens + elapsed * refill_per_sec).min(cap);
        } else {
            self.tokens = self.tokens.min(cap);
        }
        self.last_refill = now;
    }

    pub fn wait_duration(
        &self,
        now: Instant,
        rpm: usize,
        burst: usize,
        min_spacing: Duration,
    ) -> Duration {
        let mut wait = Duration::ZERO;
        if !min_spacing.is_zero() {
            if let Some(last) = self.last_dispatch {
                let next_allowed = last + min_spacing;
                if next_allowed > now {
                    wait = wait.max(next_allowed.saturating_duration_since(now));
                }
            }
        }
        if rpm > 0 {
            let cap = effective_rpm_burst(rpm, burst).max(1) as f64;
            let elapsed = now
                .saturating_duration_since(self.last_refill)
                .as_secs_f64();
            let refill_per_sec = rpm as f64 / 60.0;
            let available = (self.tokens + elapsed * refill_per_sec).min(cap);
            if available < 1.0 {
                let deficit_secs = (1.0 - available) / refill_per_sec;
                wait = wait.max(Duration::from_secs_f64(deficit_secs.max(0.0)));
            }
        }
        wait
    }

    pub fn try_acquire(
        &mut self,
        now: Instant,
        rpm: usize,
        burst: usize,
        min_spacing: Duration,
    ) -> Result<(), Duration> {
        if rpm > 0 {
            self.refill_at(now, rpm, burst);
        }
        let wait = self.wait_duration(now, rpm, burst, min_spacing);
        if !wait.is_zero() {
            return Err(wait);
        }
        if rpm > 0 {
            self.tokens = (self.tokens - 1.0).max(0.0);
        }
        self.last_dispatch = Some(now);
        Ok(())
    }

    pub fn available_tokens(&self, now: Instant, rpm: usize, burst: usize) -> f64 {
        if rpm == 0 {
            return 0.0;
        }
        let cap = effective_rpm_burst(rpm, burst).max(1) as f64;
        let elapsed = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        (self.tokens + elapsed * (rpm as f64 / 60.0)).min(cap)
    }
}

static RPM_BUCKETS: Mutex<Option<HashMap<String, TokenBucket>>> = Mutex::new(None);
static RPM_NOTIFY: OnceLock<Notify> = OnceLock::new();

fn rpm_notify() -> &'static Notify {
    RPM_NOTIFY.get_or_init(Notify::new)
}

pub fn reset_rpm_buckets() {
    *RPM_BUCKETS.lock() = None;
    rpm_notify().notify_waiters();
}

/// Removes per-account / per-connection RPM bucket and idle concurrency gate
/// entries when an account or connection is deleted.
pub fn evict_account_pacing_state(account: &str) {
    if let Some(buckets) = RPM_BUCKETS.lock().as_mut() {
        buckets.remove(account);
    }
    if let Some(gates) = GATES.lock().as_mut() {
        let waiting = gates.waiting.get(account).copied().unwrap_or(0);
        if waiting <= 0 {
            gates.waiting.remove(account);
            let idle_gate = gates
                .accounts
                .get(account)
                .is_some_and(|g| g.load().0 == 0 && Arc::strong_count(g) == 1);
            if idle_gate {
                gates.accounts.remove(account);
            }
        }
    }
}

pub fn sync_rpm_limits() {
    rpm_notify().notify_waiters();
}

fn rpm_settings() -> (usize, usize, Duration) {
    let t = settings::tunables();
    (
        t.max_account_rpm.max(0) as usize,
        t.account_rpm_burst.max(0) as usize,
        Duration::from_millis(t.account_min_request_spacing_ms.max(0) as u64),
    )
}

/// True when an account has no immediately available RPM token or is within its
/// minimum inter-request spacing window, so pool routing prefers idle siblings.
pub fn account_rpm_saturated(account: &str) -> bool {
    if account.is_empty() {
        return false;
    }
    let (rpm, burst, min_spacing) = rpm_settings();
    if rpm == 0 && min_spacing.is_zero() {
        return false;
    }
    let guard = RPM_BUCKETS.lock();
    let Some(bucket) = guard.as_ref().and_then(|m| m.get(account)) else {
        return false;
    };
    !bucket
        .wait_duration(Instant::now(), rpm, burst, min_spacing)
        .is_zero()
}

/// Waits for an account's token-bucket RPM permit and minimum request spacing,
/// bounded by `queue_timeout_seconds`. Cancellation-safe: tokens are deducted
/// only when a slot is actually granted.
pub async fn acquire_rpm_slot(account: &str) -> Result<(), TransportError> {
    let (deadline, timeout) = queue_deadline();
    acquire_rpm_slot_until(account, deadline, timeout).await
}

async fn acquire_rpm_slot_until(
    account: &str,
    deadline: Instant,
    timeout: f64,
) -> Result<(), TransportError> {
    if account.is_empty() {
        return Ok(());
    }
    loop {
        // Register before reading tunables so a concurrent `sync_rpm_limits()`
        // after `set_tunable` can never be missed between reading stale limits
        // and sleeping.
        let notified = rpm_notify().notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let (rpm, burst, min_spacing) = rpm_settings();
        if rpm == 0 && min_spacing.is_zero() {
            return Ok(());
        }
        let wait = {
            let now = Instant::now();
            let mut guard = RPM_BUCKETS.lock();
            let buckets = guard.get_or_insert_with(HashMap::new);
            let bucket = buckets
                .entry(account.to_owned())
                .or_insert_with(|| TokenBucket::new(now, effective_rpm_burst(rpm, burst).max(1)));
            match bucket.try_acquire(now, rpm, burst, min_spacing) {
                Ok(()) => return Ok(()),
                Err(w) => w,
            }
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || wait > remaining {
            let limit_desc = if rpm > 0 {
                format!("{rpm} RPM limit")
            } else {
                format!("{}ms min spacing", min_spacing.as_millis())
            };
            let msg = if remaining.is_zero() {
                format!("waited {timeout:.0}s for a per-account RPM slot ({limit_desc})")
            } else {
                format!(
                    "need {:.1}s for a per-account RPM slot ({limit_desc}), exceeding {timeout:.0}s queue timeout",
                    wait.as_secs_f64()
                )
            };
            tracing::warn!("[RatePacer] Rejected a request: {msg}");
            return Err(TransportError::Http {
                status: 503,
                detail: format!("Gateway is at capacity: {msg}"),
            });
        }
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = notified => {}
        }
    }
}

/// Acquires concurrency permits and a per-account RPM pacing slot under a
/// single shared `queue_timeout_seconds` deadline.
pub async fn acquire_generation_slots(
    account: &str,
) -> Result<Vec<ConcurrencyPermit>, TransportError> {
    let (deadline, timeout) = queue_deadline();
    let permits = concurrency_slot_until(account, deadline, timeout).await?;
    acquire_rpm_slot_until(account, deadline, timeout).await?;
    Ok(permits)
}

pub fn concurrency_status() -> Value {
    let t = settings::tunables();
    let guard = GATES.lock();
    let stats = |g: &Option<Arc<DynamicGate>>| match g {
        Some(g) => {
            let (held, limit) = g.load();
            serde_json::json!({"limit": limit, "held": held, "waiting": 0})
        }
        None => serde_json::json!({"limit": 0, "held": 0, "waiting": 0}),
    };
    let (global, accounts) = match guard.as_ref() {
        Some(gs) => (
            stats(&gs.global),
            gs.accounts
                .iter()
                .filter(|(k, g)| {
                    let (held, _) = g.load();
                    held > 0 || gs.waiting.get(*k).copied().unwrap_or(0) > 0
                })
                .map(|(k, g)| {
                    let (held, limit) = g.load();
                    (
                        crate::pool::account_label(k),
                        serde_json::json!({"limit": limit, "held": held, "waiting": gs.waiting.get(k).copied().unwrap_or(0)}),
                    )
                })
                .collect::<serde_json::Map<_, _>>(),
        ),
        None => (stats(&None), Default::default()),
    };
    drop(guard);
    let (rpm, burst, min_spacing) = rpm_settings();
    let now = Instant::now();
    let rpm_accounts = if rpm > 0 || !min_spacing.is_zero() {
        RPM_BUCKETS
            .lock()
            .as_ref()
            .map(|buckets| {
                buckets
                    .iter()
                    .map(|(k, b)| {
                        let wait_ms = b.wait_duration(now, rpm, burst, min_spacing).as_millis() as u64;
                        (
                            crate::pool::account_label(k),
                            serde_json::json!({
                                "availableTokens": (b.available_tokens(now, rpm, burst) * 100.0).round() / 100.0,
                                "burst": effective_rpm_burst(rpm, burst),
                                "waitMs": wait_ms,
                            }),
                        )
                    })
                    .collect::<serde_json::Map<_, _>>()
            })
            .unwrap_or_default()
    } else {
        Default::default()
    };
    serde_json::json!({
        "global": global,
        "accounts": accounts,
        "queueTimeoutSeconds": t.queue_timeout_seconds,
        "rpm": {
            "maxAccountRpm": rpm,
            "burst": effective_rpm_burst(rpm, burst),
            "minSpacingMs": min_spacing.as_millis() as u64,
            "accounts": rpm_accounts,
        }
    })
}

// ----- request -------------------------------------------------------------------------

pub struct Transport {
    pub shared: reqwest::Client,
}

fn is_transport(e: &reqwest::Error) -> bool {
    e.is_connect() || e.is_timeout() || e.is_request() || e.is_body()
}

fn network_detail(e: &reqwest::Error) -> (u16, String) {
    let status = if e.is_timeout() { 504 } else { 502 };
    let kind = if e.is_timeout() {
        "Request to the Kiro API timed out."
    } else if e.is_connect() {
        "Could not connect to the Kiro API."
    } else {
        "Network error while contacting the Kiro API."
    };
    (status, kind.to_owned())
}

const MAX_RETRY_AFTER_SECONDS: f64 = 10.0;

/// Converts a UTC civil date to days since 1970-01-01 (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Parses an RFC 9110 IMF-fixdate (`Wed, 21 Oct 2015 07:28:00 GMT`) into Unix epoch seconds.
fn parse_imf_fixdate_epoch(raw: &str) -> Option<f64> {
    let (_, rest) = raw.trim().split_once(',')?;
    let parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.len() != 5 || !parts[4].eq_ignore_ascii_case("GMT") {
        return None;
    }
    let day: u32 = parts[0].parse().ok()?;
    let month: u32 = match parts[1].to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    let year: i64 = parts[2].parse().ok()?;
    if !(1970..=9999).contains(&year) {
        return None;
    }
    let hms: Vec<&str> = parts[3].split(':').collect();
    if hms.len() != 3 {
        return None;
    }
    let hour: u32 = hms[0].parse().ok()?;
    let min: u32 = hms[1].parse().ok()?;
    let sec: u32 = hms[2].parse().ok()?;
    let max_day = days_in_month(year, month);
    if day == 0 || day > max_day || hour > 23 || min > 59 || sec > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let secs = days
        .checked_mul(86_400)?
        .checked_add((hour as i64) * 3600 + (min as i64) * 60 + sec as i64)?;
    Some(secs as f64)
}

pub fn parse_retry_after_seconds_with_cap(
    headers: &reqwest::header::HeaderMap,
    max_seconds: f64,
    now_epoch: f64,
) -> Option<f64> {
    let cap = max_seconds.max(0.0);
    if let Some(raw) = headers
        .get("x-amz-retry-after")
        .and_then(|v| v.to_str().ok())
    {
        if let Ok(millis) = raw.trim().parse::<u64>() {
            if millis > 0 {
                return Some((millis as f64 / 1000.0).min(cap));
            }
        }
    }
    if let Some(raw) = headers.get("retry-after").and_then(|v| v.to_str().ok()) {
        if let Ok(seconds) = raw.trim().parse::<f64>() {
            if seconds.is_finite() && seconds > 0.0 {
                return Some(seconds.min(cap));
            }
        }
        if let Some(target_epoch) = parse_imf_fixdate_epoch(raw) {
            let delta = target_epoch - now_epoch;
            if delta.is_finite() && delta > 0.0 {
                return Some(delta.min(cap));
            }
        }
    }
    None
}

fn current_unix_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Parse upstream retry-after hints for inline retries (clamped to 10s).
/// AWS SDK's `x-amz-retry-after` is an integer delay in milliseconds, whereas
/// standard HTTP `retry-after` is in seconds or an HTTP-date.
pub(crate) fn parse_retry_after_seconds(headers: &reqwest::header::HeaderMap) -> Option<f64> {
    parse_retry_after_seconds_with_cap(headers, MAX_RETRY_AFTER_SECONDS, current_unix_seconds())
}

/// Parse upstream retry-after hints for account-level pool cooldowns, bounded
/// by `ACCOUNT_RATE_LIMIT_MAX_COOLDOWN`.
pub fn parse_account_retry_after_seconds(headers: &reqwest::header::HeaderMap) -> Option<f64> {
    let cfg = config::get();
    let cap = cfg
        .account_rate_limit_max_cooldown
        .max(cfg.account_rate_limit_cooldown)
        .max(1) as f64;
    parse_retry_after_seconds_with_cap(headers, cap, current_unix_seconds())
}

fn jittered_inline_retry_delay(attempt: u32) -> f64 {
    let base = config::BASE_RETRY_DELAY * 2f64.powi(attempt.min(16) as i32);
    let raw_jitter = config::get().account_rate_limit_jitter;
    let jitter = if raw_jitter.is_finite() {
        raw_jitter.clamp(0.0, 0.5)
    } else {
        0.0
    };
    let factor = 1.0 + (rand::thread_rng().gen::<f64>() * 2.0 - 1.0) * jitter;
    (base * factor).max(0.05)
}

impl Transport {
    #[allow(clippy::too_many_arguments)]
    async fn attempt_endpoint(
        &self,
        client: &reqwest::Client,
        auth: &KiroAuth,
        method: reqwest::Method,
        url: &str,
        body: Option<&Bytes>,
        params: &[(&str, String)],
        stream: bool,
        retry_rate_limits: bool,
        overrides: &[(&'static str, String)],
    ) -> Result<UpstreamResponse, Result<reqwest::Error, TransportError>> {
        let max_retries = if stream {
            config::get().first_token_max_retries
        } else {
            config::MAX_RETRIES
        }
        .max(1);
        let invocation_id = uuid::Uuid::new_v4().to_string();
        let mut last_response: Option<UpstreamResponse> = None;
        let mut last_error: Option<reqwest::Error> = None;
        for attempt in 0..max_retries {
            let token = auth
                .access_token()
                .await
                .map_err(|e| Err(TransportError::Auth(e)))?;
            let mut req = client.request(method.clone(), url);
            let mut headers = utils::kiro_headers_for_retry(
                &token,
                (attempt + 1) as usize,
                max_retries as usize,
                &invocation_id,
            );
            for (k, v) in overrides {
                if let Some(h) = headers
                    .iter_mut()
                    .find(|(hk, _)| hk.eq_ignore_ascii_case(k))
                {
                    h.1 = v.clone();
                } else {
                    headers.push((k, v.clone()));
                }
            }
            for (k, v) in headers {
                req = req.header(k, v);
            }
            if let Some(b) = body {
                req = req.body(b.clone());
            }
            if !params.is_empty() {
                req = req.query(params);
            }
            if !stream {
                req = req.timeout(Duration::from_secs(300));
            }
            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) => {
                    let retryable = is_transport(&e);
                    tracing::warn!(
                        "Kiro API request failed: {} (attempt {}/{max_retries})",
                        network_detail(&e).1,
                        attempt + 1
                    );
                    last_error = Some(e);
                    last_response = None;
                    if retryable && attempt + 1 < max_retries {
                        tokio::time::sleep(Duration::from_secs_f64(
                            config::BASE_RETRY_DELAY * 2f64.powi(attempt as i32),
                        ))
                        .await;
                        continue;
                    }
                    break;
                }
            };
            let status = resp.status().as_u16();
            let headers = resp.headers().clone();
            if status == 200 {
                let body = if stream {
                    UpstreamBody::Stream(resp)
                } else {
                    UpstreamBody::Bytes(resp.bytes().await.unwrap_or_default())
                };
                return Ok(UpstreamResponse {
                    status,
                    headers,
                    body,
                    permits: vec![],
                });
            }
            let text = tokio::time::timeout(
                Duration::from_secs_f64(config::ERROR_BODY_READ_TIMEOUT),
                resp.bytes(),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
            let buffered = UpstreamResponse {
                status,
                headers,
                body: UpstreamBody::Bytes(text.clone()),
                permits: vec![],
            };
            if status == 403 {
                let s = String::from_utf8_lossy(&text);
                let reason = reason_of(&s);
                if is_suspension_error(403, Some(&s), reason.as_deref()) {
                    tracing::error!("Received 403 account suspension; returning immediately for account failover");
                    return Ok(buffered);
                }
                if crate::errors::is_consent_reason(reason.as_deref()) {
                    tracing::warn!(
                        "Received 403 model consent error ({}); returning immediately for account failover",
                        reason.as_deref().unwrap_or("CONSENT_REQUIRED")
                    );
                    return Ok(buffered);
                }
                last_response = Some(buffered);
                tracing::warn!(
                    "Received 403, refreshing token (attempt {}/{max_retries})",
                    attempt + 1
                );
                auth.force_refresh()
                    .await
                    .map_err(|e| Err(TransportError::Auth(e)))?;
                continue;
            }
            if status == 429 {
                if !retry_rate_limits {
                    tracing::info!("Received 429; returning immediately for account failover");
                    return Ok(buffered);
                }
                let delay = parse_retry_after_seconds(&buffered.headers)
                    .unwrap_or_else(|| jittered_inline_retry_delay(attempt));
                last_response = Some(buffered);
                if attempt + 1 >= max_retries {
                    break;
                }
                tracing::warn!(
                    "Received 429, waiting {delay:.2}s (attempt {}/{max_retries})",
                    attempt + 1
                );
                tokio::time::sleep(Duration::from_secs_f64(delay)).await;
                continue;
            }
            if (500..600).contains(&status) {
                let delay = parse_retry_after_seconds(&buffered.headers)
                    .unwrap_or_else(|| config::BASE_RETRY_DELAY * 2f64.powi(attempt as i32));
                last_response = Some(buffered);
                if attempt + 1 >= max_retries {
                    break;
                }
                tracing::warn!(
                    "Received {status}, waiting {delay}s (attempt {}/{max_retries})",
                    attempt + 1
                );
                tokio::time::sleep(Duration::from_secs_f64(delay)).await;
                continue;
            }
            return Ok(buffered);
        }
        if let Some(r) = last_response {
            tracing::warn!(
                "Retries exhausted for HTTP {}, returning response to caller for classification",
                r.status
            );
            return Ok(r);
        }
        match last_error {
            Some(e) => Err(Ok(e)),
            None => Err(Err(TransportError::Http {
                status: if stream { 504 } else { 502 },
                detail: format!(
                    "{} failed after {max_retries} attempts. Unknown error.",
                    if stream { "Streaming" } else { "Request" }
                ),
            })),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn through_proxies(
        &self,
        auth: &KiroAuth,
        method: reqwest::Method,
        url: &str,
        body: Option<&Bytes>,
        params: &[(&str, String)],
        stream: bool,
        retry_rate_limits: bool,
        overrides: &[(&'static str, String)],
    ) -> Result<UpstreamResponse, Result<reqwest::Error, TransportError>> {
        let order = proxy_attempt_order();
        if order.is_empty() {
            return self
                .attempt_endpoint(
                    &self.shared,
                    auth,
                    method,
                    url,
                    body,
                    params,
                    stream,
                    retry_rate_limits,
                    overrides,
                )
                .await;
        }
        let mut last = None;
        for (i, proxy) in order.iter().enumerate() {
            if i > 0 {
                tracing::warn!("[Proxy] Falling back to {}", mask_proxy(proxy));
            }
            let client = client_for_proxy(proxy);
            match self
                .attempt_endpoint(
                    &client,
                    auth,
                    method.clone(),
                    url,
                    body,
                    params,
                    stream,
                    retry_rate_limits,
                    overrides,
                )
                .await
            {
                Err(Ok(e)) => {
                    with_proxies(|s| {
                        s.cooldowns.insert(
                            proxy.clone(),
                            Instant::now() + Duration::from_secs_f64(PROXY_COOLDOWN),
                        );
                    });
                    tracing::warn!(
                        "[Proxy] {} failed; cooling for {PROXY_COOLDOWN:.0}s",
                        mask_proxy(proxy)
                    );
                    last = Some(e);
                }
                other => {
                    with_proxies(|s| {
                        s.cooldowns.remove(proxy);
                    });
                    return other;
                }
            }
        }
        match last {
            Some(e) => Err(Ok(e)),
            None => Err(Err(TransportError::Http {
                status: 502,
                detail: "No proxy in the chain could be reached.".into(),
            })),
        }
    }

    /// Receipt-backed execution cannot replay a POST after an ambiguous result.
    /// Use one proxy and one endpoint, without refresh-and-resend or rotation.
    pub async fn generate_once(
        &self,
        account_id: &str,
        auth: &KiroAuth,
        body: Bytes,
    ) -> Result<UpstreamResponse, TransportError> {
        let permits = acquire_generation_slots(account_id).await?;
        let token = auth.access_token().await.map_err(TransportError::Auth)?;
        let proxies = proxy_attempt_order();
        let proxy = proxies.first().map(String::as_str);
        let client = client_for_once(proxy)?;
        let mut request = client.post(auth.generation_url()).body(body);
        for (name, value) in utils::kiro_headers(&token) {
            request = request.header(name, value);
        }
        let response = send_once(request, proxy).await?;
        Ok(UpstreamResponse {
            status: response.status().as_u16(),
            headers: response.headers().clone(),
            body: UpstreamBody::Stream(response),
            permits,
        })
    }

    pub async fn generate(
        &self,
        account_id: &str,
        auth: &KiroAuth,
        body: Bytes,
        model: &str,
        stream: bool,
        retry_rate_limits: bool,
    ) -> Result<UpstreamResponse, TransportError> {
        let permits = acquire_generation_slots(account_id).await?;
        endpoints::note_generation();
        let s = settings::endpoint_settings();
        let result = if !s.rotation {
            self.through_proxies(
                auth,
                reqwest::Method::POST,
                &auth.generation_url(),
                Some(&body),
                &[],
                stream,
                retry_rate_limits,
                &[],
            )
            .await
        } else {
            let region = auth.api_region.clone();
            let affinity = auth.profile_arn().unwrap_or_else(|| region.clone());
            let mut last_response = None;
            let mut last_error = None;
            let mut out = None;
            let fastest = s.strategy == endpoints::FASTEST;
            let order = if fastest {
                endpoints::fastest_order(&region, &s.order)
            } else {
                s.order.clone()
            };
            let fail = |key: &'static str| {
                if fastest {
                    endpoints::record_failure_backoff(key, s.cooldown_seconds);
                } else {
                    endpoints::record_failure(key, s.cooldown_seconds);
                }
            };
            let preferred = (!fastest).then_some((affinity.as_str(), model));
            for (i, ep) in endpoints::attempt_order(preferred, &order)
                .into_iter()
                .enumerate()
            {
                let url = ep
                    .url(&region)
                    .map_err(|e| TransportError::Auth(AuthError::Other(e.to_string())))?;
                if i > 0 {
                    tracing::warn!("[Endpoints] Rotating to {} ({url})", ep.name);
                }
                match self
                    .through_proxies(
                        auth,
                        reqwest::Method::POST,
                        &url,
                        Some(&body),
                        &[],
                        stream,
                        retry_rate_limits,
                        &ep.header_overrides(),
                    )
                    .await
                {
                    Err(Ok(e)) => {
                        fail(ep.key);
                        tracing::warn!("[Endpoints] {} transport failure", ep.name);
                        last_error = Some(e);
                    }
                    Ok(r) if r.status == 200 => {
                        endpoints::record_success(&affinity, model, ep.key);
                        out = Some(Ok(r));
                        break;
                    }
                    Ok(r) if (500..600).contains(&r.status) => {
                        fail(ep.key);
                        tracing::warn!("[Endpoints] {} returned {}", ep.name, r.status);
                        last_response = Some(r);
                    }
                    other => {
                        out = Some(other);
                        break;
                    }
                }
            }
            out.unwrap_or_else(|| match (last_response, last_error) {
                (Some(r), _) => Ok(r),
                (None, Some(e)) => Err(Ok(e)),
                _ => Err(Err(TransportError::Http {
                    status: 502,
                    detail: "No generation endpoint answered.".into(),
                })),
            })
        };
        match result {
            Ok(mut r) => {
                r.permits = permits;
                Ok(r)
            }
            Err(Ok(e)) => {
                let (status, detail) = network_detail(&e);
                Err(TransportError::Http { status, detail })
            }
            Err(Err(e)) => Err(e),
        }
    }

    /// Non-generation call (MCP, management) through the proxy chain, no concurrency gate.
    pub async fn call(
        &self,
        auth: &KiroAuth,
        url: &str,
        body: Option<Bytes>,
        overrides: &[(&'static str, String)],
    ) -> Result<UpstreamResponse, TransportError> {
        match self
            .through_proxies(
                auth,
                reqwest::Method::POST,
                url,
                body.as_ref(),
                &[],
                false,
                true,
                overrides,
            )
            .await
        {
            Ok(r) => Ok(r),
            Err(Ok(e)) => {
                let (status, detail) = network_detail(&e);
                Err(TransportError::Http { status, detail })
            }
            Err(Err(e)) => Err(e),
        }
    }
}

#[cfg(test)]
mod once_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn once_pools_and_cools_only_for_future_requests() {
        let failed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let healthy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bad = format!("http://{}", failed.local_addr().unwrap());
        let good = format!("http://{}", healthy.local_addr().unwrap());
        with_proxies(|s| {
            s.chain = vec![bad.clone(), good.clone()];
        });
        let bad_client = client_for_once(Some(&bad)).unwrap();
        assert!(Arc::ptr_eq(
            &bad_client,
            &client_for_once(Some(&bad)).unwrap()
        ));
        let direct = client_for_once(None).unwrap();
        assert!(Arc::ptr_eq(&direct, &client_for_once(None).unwrap()));
        assert!(!Arc::ptr_eq(&direct, &bad_client));

        let bad_server = tokio::spawn(async move {
            let (mut socket, _) = failed.accept().await.unwrap();
            let mut buffer = [0; 4096];
            let n = socket.read(&mut buffer).await.unwrap();
            assert!(buffer[..n].starts_with(b"POST "));
            drop(socket); // ambiguous result after receiving the POST
            assert!(
                tokio::time::timeout(Duration::from_millis(200), failed.accept())
                    .await
                    .is_err()
            );
        });
        assert!(send_once(
            bad_client.post("http://kiro.invalid/").body("{}"),
            Some(&bad)
        )
        .await
        .is_err());
        // No fallback during this request; the alternate has not been contacted.
        assert!(
            tokio::time::timeout(Duration::from_millis(50), healthy.accept())
                .await
                .is_err()
        );
        assert_eq!(proxy_attempt_order(), vec![good.clone(), bad.clone()]);
        let next_proxy = proxy_attempt_order().into_iter().next().unwrap();
        let client = client_for_once(Some(&next_proxy)).unwrap();
        with_proxies(|s| {
            assert!(proxy_cooling(s, &bad));
            assert!(!proxy_cooling(s, &good));
            // Even an HTTP error/redirect proves route reachability.
            s.cooldowns
                .insert(good.clone(), Instant::now() + Duration::from_secs(60));
        });
        let good_server = tokio::spawn(async move {
            let (mut socket, _) = healthy.accept().await.unwrap();
            let mut buffer = [0; 4096];
            let n = socket.read(&mut buffer).await.unwrap();
            assert!(buffer[..n].starts_with(b"POST "));
            socket.write_all(b"HTTP/1.1 307 Temporary Redirect\r\nLocation: http://kiro.invalid/again\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
            drop(socket);
            assert!(
                tokio::time::timeout(Duration::from_millis(200), healthy.accept())
                    .await
                    .is_err()
            );
        });
        let response = send_once(
            client.post("http://kiro.invalid/").body("{}"),
            Some(&next_proxy),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), 307);
        with_proxies(|s| {
            assert!(!proxy_cooling(s, &good));
            assert!(proxy_cooling(s, &bad));
            s.chain.clear();
            s.cooldowns.clear();
        });
        bad_server.await.unwrap();
        good_server.await.unwrap();
    }

    #[test]
    fn parse_retry_after_prefers_amz_header_and_clamps() {
        let mut headers = reqwest::header::HeaderMap::new();
        assert_eq!(parse_retry_after_seconds(&headers), None);

        headers.insert("retry-after", "2.5".parse().unwrap());
        assert_eq!(parse_retry_after_seconds(&headers), Some(2.5));

        // AWS x-amz-retry-after is integer milliseconds.
        headers.insert("x-amz-retry-after", "1250".parse().unwrap());
        assert_eq!(parse_retry_after_seconds(&headers), Some(1.25));

        headers.insert("x-amz-retry-after", "999999".parse().unwrap());
        assert_eq!(
            parse_retry_after_seconds(&headers),
            Some(MAX_RETRY_AFTER_SECONDS)
        );

        // Non-integer or zero x-amz-retry-after is ignored and falls back to retry-after.
        headers.insert("x-amz-retry-after", "0.01".parse().unwrap());
        assert_eq!(parse_retry_after_seconds(&headers), Some(2.5));

        headers.insert("x-amz-retry-after", "0".parse().unwrap());
        assert_eq!(parse_retry_after_seconds(&headers), Some(2.5));

        headers.clear();
        headers.insert("x-amz-retry-after", "not-a-number".parse().unwrap());
        assert_eq!(parse_retry_after_seconds(&headers), None);
    }

    #[test]
    fn evict_account_pacing_state_removes_idle_gate_and_bucket_only() {
        let acct = "unit-evict-idle";
        {
            let mut guard = GATES.lock();
            let gates = guard.get_or_insert_with(Gates::default);
            gates.accounts.insert(acct.to_owned(), DynamicGate::new(2));
            gates.waiting.insert(acct.to_owned(), 0);
        }
        {
            let mut guard = RPM_BUCKETS.lock();
            let buckets = guard.get_or_insert_with(HashMap::new);
            buckets.insert(acct.to_owned(), TokenBucket::new(Instant::now(), 2));
        }
        evict_account_pacing_state(acct);
        assert!(GATES
            .lock()
            .as_ref()
            .is_none_or(|g| !g.accounts.contains_key(acct) && !g.waiting.contains_key(acct)));
        assert!(RPM_BUCKETS
            .lock()
            .as_ref()
            .is_none_or(|b| !b.contains_key(acct)));

        // Active held permit keeps the concurrency gate intact even when evicted.
        let active = "unit-evict-active";
        let held_gate = DynamicGate::new(2);
        held_gate.state.lock().held = 1;
        let _permit = ConcurrencyPermit {
            gate: held_gate.clone(),
        };
        {
            let mut guard = GATES.lock();
            let gates = guard.get_or_insert_with(Gates::default);
            gates.accounts.insert(active.to_owned(), held_gate);
        }
        evict_account_pacing_state(active);
        assert!(GATES
            .lock()
            .as_ref()
            .is_some_and(|g| g.accounts.contains_key(active)));
        drop(_permit);
        evict_account_pacing_state(active);
        assert!(GATES
            .lock()
            .as_ref()
            .is_none_or(|g| !g.accounts.contains_key(active)));
    }
}
