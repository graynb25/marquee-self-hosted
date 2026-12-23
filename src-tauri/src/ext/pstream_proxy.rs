use std::collections::HashMap;
use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::header::{
    ACCEPT, ACCEPT_ENCODING, ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS,
    ACCESS_CONTROL_ALLOW_ORIGIN, ACCESS_CONTROL_EXPOSE_HEADERS, ACCESS_CONTROL_MAX_AGE,
    CONTENT_LENGTH, CONTENT_TYPE, HOST, IF_RANGE, RANGE,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::Router;
use futures_util::StreamExt;
use reqwest::Url;
use tokio::sync::{oneshot, Mutex, RwLock};

use crate::error::{AppError, AppResult};
use crate::ext::format::{playlist_prefix, sniff_format, MAX_HINT_PREFIX_BYTES};
use crate::ext::manifest::StreamKind;
use crate::ext::net::{public_https_url, HostRule};
use crate::player::PlaybackFormatHint;

const MAX_CONCURRENT: usize = 8;
/// A runaway guard for a streamed body, not a media limit. A film over the
/// proxy can be many gigabytes, and a video element often asks for the whole
/// remaining file in its first Range request. The body is streamed with
/// backpressure, so the cap only stops an upstream that never ends.
const MAX_STREAM_BYTES: u64 = 128 * 1024 * 1024 * 1024;
const MAX_PLAYLIST_BYTES: u64 = 4 * 1024 * 1024;
const MAX_SUBTITLE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_REDIRECTS: usize = 3;
/// Enough of the body to recognise a `#EXTM3U` playlist even when the host
/// serves it as text/html or text/plain.
const PLAYLIST_PEEK_BYTES: usize = 64;
/// A direct probe asks for media the same way a browser video element does.
/// Some hosts reject the proxy's own Marquee user agent with a 403.
pub(crate) const BROWSER_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";

/// A challenge cookie is a bearer credential for one tenant and host, so the
/// store that keeps it in memory is small and short lived. It exists only
/// while Marquee runs: never SQLite, a file, a log line or the page. The host
/// bound applies per tenant, so one tenant cannot evict another's cookies.
const MAX_CHALLENGE_HOSTS: usize = 8;
const MAX_CHALLENGE_COOKIE_BYTES: usize = 4096;
const CHALLENGE_COOKIE_TTL: Duration = Duration::from_secs(15 * 60);

/// The tenant key for proxy entries that have no owner. Ownerless entries
/// are probe entries inside Rust only: the web route never serves them, and
/// no request subject resolves to tenant 0, so their cookies can never be
/// read by a tenant request.
pub(crate) const OWNERLESS_TENANT_ID: i64 = 0;

/// One host's cookie header in memory, with the moment it was stored.
struct MemoryCookie {
    header: String,
    stored_at: Instant,
}

/// Bounded in-memory store for cookies a solved browser check produced.
///
/// Entries are keyed by (tenant, exact lowercase host). A lookup only answers
/// for the same tenant and an https URL on that host, so one tenant can never
/// read or use another tenant's clearance and a cookie for one origin is
/// never sent to another. The Debug output names the entry count and never a
/// value.
pub struct ChallengeCookieStore {
    cookies: std::sync::Mutex<HashMap<(i64, String), MemoryCookie>>,
}

impl ChallengeCookieStore {
    pub fn new() -> Self {
        Self {
            cookies: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// Store one `Cookie` header value for one tenant and host. Rejects a
    /// negative tenant, an empty host, a host with anything but DNS
    /// characters, a header with control bytes and anything past the size
    /// bound. Returns false when nothing was stored.
    pub fn insert_for_tenant(&self, tenant_id: i64, host: &str, header: String) -> bool {
        if tenant_id < 0 {
            return false;
        }
        let Some(host) = normalize_cookie_host(host) else {
            return false;
        };
        if header.is_empty()
            || header.len() > MAX_CHALLENGE_COOKIE_BYTES
            || header.chars().any(char::is_control)
        {
            return false;
        }
        let Ok(mut guard) = self.cookies.lock() else {
            return false;
        };
        guard.retain(|_, cookie| cookie.stored_at.elapsed() < CHALLENGE_COOKIE_TTL);
        let key = (tenant_id, host);
        let tenant_hosts = guard
            .keys()
            .filter(|(tenant, _)| *tenant == tenant_id)
            .count();
        if !guard.contains_key(&key) && tenant_hosts >= MAX_CHALLENGE_HOSTS {
            // Evict this tenant's oldest host so a long session cannot grow
            // the store and one tenant cannot evict another tenant's cookie.
            if let Some(oldest) = guard
                .iter()
                .filter(|((tenant, _), _)| *tenant == tenant_id)
                .min_by_key(|(_, cookie)| cookie.stored_at)
                .map(|(key, _)| key.clone())
            {
                guard.remove(&oldest);
            }
        }
        guard.insert(
            key,
            MemoryCookie {
                header,
                stored_at: Instant::now(),
            },
        );
        true
    }

    /// The cookie header for this tenant and exact host, if one is stored
    /// and fresh.
    pub fn cookie_for_tenant_url(&self, tenant_id: i64, url: &Url) -> Option<String> {
        if tenant_id < 0 || !cookie_scheme_allowed(url) {
            return None;
        }
        let host = normalize_cookie_host(url.host_str()?)?;
        let key = (tenant_id, host);
        let Ok(mut guard) = self.cookies.lock() else {
            return None;
        };
        let expired = guard
            .get(&key)
            .is_some_and(|cookie| cookie.stored_at.elapsed() >= CHALLENGE_COOKIE_TTL);
        if expired {
            guard.remove(&key);
            return None;
        }
        guard.get(&key).map(|cookie| cookie.header.clone())
    }

    pub fn clear_host_for_tenant(&self, tenant_id: i64, host: &str) {
        if tenant_id < 0 {
            return;
        }
        let Some(host) = normalize_cookie_host(host) else {
            return;
        };
        if let Ok(mut guard) = self.cookies.lock() {
            guard.remove(&(tenant_id, host));
        }
    }

    pub fn clear_all(&self) {
        if let Ok(mut guard) = self.cookies.lock() {
            guard.clear();
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.cookies.lock().map(|guard| guard.len()).unwrap_or(0)
    }
}

impl Default for ChallengeCookieStore {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for ChallengeCookieStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let entries = self
            .cookies
            .lock()
            .map(|guard| guard.len())
            .unwrap_or_default();
        f.debug_struct("ChallengeCookieStore")
            .field("entries", &entries)
            .finish_non_exhaustive()
    }
}

/// A challenge cookie is only ever sent over https. Offline tests drive the
/// proxy with plain http loopback mocks, so the test build alone may attach to
/// a loopback http URL. No browser check can store a cookie for a loopback
/// host, so release behavior is unchanged.
fn cookie_scheme_allowed(url: &Url) -> bool {
    #[cfg(test)]
    if url.scheme() == "http" && matches!(url.host_str(), Some("127.0.0.1") | Some("localhost")) {
        return true;
    }
    url.scheme() == "https"
}

/// A cookie host is a plain lowercase DNS name. No scheme, port, path, user
/// info or whitespace can reach the map key.
fn normalize_cookie_host(raw: &str) -> Option<String> {
    let host = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() || host.len() > 253 {
        return None;
    }
    if !host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
    {
        return None;
    }
    if host.starts_with('.') || host.contains("..") {
        return None;
    }
    Some(host)
}

/// What the last request through one proxy entry saw at a challenge host.
///
/// The path is the page path that was challenged, never a URL. Signed streams
/// carry their token in the query, so the query is dropped before the path is
/// kept. The host and path belong to the same response and are only consumed
/// together, so one host's challenged page never becomes another host's popup.
#[derive(Clone, PartialEq, Eq)]
pub struct ChallengeRecord {
    host: String,
    status: u16,
    path: Option<String>,
}

impl ChallengeRecord {
    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn status(&self) -> u16 {
        self.status
    }

    /// The safe page path that returned the challenge, when there was one.
    pub fn path(&self) -> Option<&str> {
        self.path.as_deref()
    }
}

impl fmt::Debug for ChallengeRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChallengeRecord")
            .field("host", &self.host)
            .field("status", &self.status)
            .field("has_path", &self.path.is_some())
            .finish_non_exhaustive()
    }
}

/// The result of asking one owned entry upstream through the same-origin
/// route. `record` is the challenge the forwarding core saw; `confirmed`
/// says the bounded body also carried the challenge options, which a plain
/// 403 in front of a Cloudflare fronted app does not.
pub struct ChallengeProbe {
    pub record: ChallengeRecord,
    pub confirmed: bool,
}

/// A real Cloudflare browser challenge embeds its options in the challenge
/// page. The challenge platform script and `__CF$cv$params` also appear on
/// ordinary pages, so they are not enough on their own.
fn challenge_body_marker(body: &[u8]) -> bool {
    let text = String::from_utf8_lossy(body);
    text.contains("cf_chl_opt")
        || text.contains("cf_chl_enter")
        || text.contains("cf-browser-verification")
}

/// A Cloudflare style browser challenge, not a codec error and not an
/// authorization failure. 403, 429 and 503 are the statuses such a page uses;
/// `cf-mitigated: challenge` is Cloudflare's own marker, and a Cloudflare HTML
/// error page is the older shape.
fn is_challenge_response(status: u16, server: &str, mitigated: &str, content_type: &str) -> bool {
    if status != 403 && status != 429 && status != 503 {
        return false;
    }
    if mitigated.eq_ignore_ascii_case("challenge") {
        return true;
    }
    server.to_ascii_lowercase().contains("cloudflare")
        && content_type.to_ascii_lowercase().contains("text/html")
}

/// A bounded popup path from an ordinary https page on the challenge host.
/// The query is the token carrier on signed streams (`X-Plex-Token`, `exp`,
/// `sig`), so a URL with a query or fragment is refused and only the path of a
/// plain page survives. Credentials, a non-default port and a private host are
/// refused with it, as are encoded dot segments and separators.
const MAX_CHALLENGE_PATH_BYTES: usize = 2048;

fn safe_challenge_path(url: &Url) -> Option<String> {
    if !challenge_url_allowed(url)
        || url.as_str().contains('\\')
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let path = url.path();
    if path.is_empty()
        || path.len() > MAX_CHALLENGE_PATH_BYTES
        || path.contains('\\')
        || path.chars().any(char::is_control)
    {
        return None;
    }
    // Check twice-encoded escapes too: one decode must not turn an innocent
    // looking path into a dot segment or a separator after normalization.
    let lower = path.to_ascii_lowercase();
    if lower.contains("%2e")
        || lower.contains("%2f")
        || lower.contains("%5c")
        || lower.contains("%252e")
        || lower.contains("%252f")
        || lower.contains("%255c")
    {
        return None;
    }
    if path
        .split('/')
        .any(|segment| segment == "." || segment == "..")
    {
        return None;
    }
    Some(path.to_string())
}

fn challenge_url_allowed(url: &Url) -> bool {
    if public_https_url(url.as_str()).is_some() {
        return true;
    }
    // Offline tests drive the proxy with plain http loopback mocks, so the test
    // build alone may keep a path from such a URL. No browser check can store
    // a path for a loopback host, so release behavior is unchanged.
    #[cfg(test)]
    if url.scheme() == "http"
        && matches!(url.host_str(), Some("127.0.0.1") | Some("localhost"))
        && url.port().is_some()
    {
        return true;
    }
    false
}

const FORWARDED_HEADERS: &[&str] = &[
    "content-type",
    "content-length",
    "content-range",
    "content-encoding",
    "accept-ranges",
    "cache-control",
    "etag",
    "last-modified",
    "content-disposition",
];

/// The authenticated same-origin route prefix for extension streams.
pub const SAME_ORIGIN_STREAM_PREFIX: &str = "/extension-stream";

fn same_origin_stream_path(id: &str) -> String {
    format!("{SAME_ORIGIN_STREAM_PREFIX}/{id}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyOwner {
    pub tenant_id: i64,
    pub extension_id: String,
}

#[derive(Debug, Clone)]
struct ProxyEntry {
    url: Url,
    headers: Vec<(String, String)>,
    /// The origins the owning pack declared in its manifest. A playlist child
    /// or redirect may leave the entry origin only for one of these rules.
    media_origins: Vec<HostRule>,
    /// The tenant and extension the browser-facing entry was registered for.
    /// A probe entry has no owner and is never reachable from the web route.
    owner: Option<ProxyOwner>,
}

/// What a source check asks for. A headered row takes the loopback route so
/// the stored headers and the playlist rewrite apply. A headerless HLS row is
/// fetched directly. An MP4 row asks for one byte, not a whole film.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeKind {
    Hls,
    Mp4,
}

/// A probe has three answers, not two. A row that was not answered in time or
/// was never started is unknown, never dead. Only a definitive status, a
/// connection error or a body that is not media proves a row dead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeState {
    Alive,
    Unknown,
    Dead,
}

#[derive(Debug, Clone)]
pub struct ProbeOutcome {
    pub state: ProbeState,
    /// One safe word or a status number. Never a URL, header or upstream body.
    pub detail: Option<String>,
    /// The bounded format hint from the same prefix, default when unread.
    pub format: PlaybackFormatHint,
}

impl ProbeOutcome {
    fn alive() -> Self {
        Self {
            state: ProbeState::Alive,
            detail: None,
            format: PlaybackFormatHint::default(),
        }
    }

    pub(crate) fn unknown(detail: impl Into<String>) -> Self {
        Self {
            state: ProbeState::Unknown,
            detail: Some(detail.into()),
            format: PlaybackFormatHint::default(),
        }
    }

    pub(crate) fn dead(detail: impl Into<String>) -> Self {
        Self {
            state: ProbeState::Dead,
            detail: Some(detail.into()),
            format: PlaybackFormatHint::default(),
        }
    }

    fn with_format(mut self, format: PlaybackFormatHint) -> Self {
        self.format = format;
        self
    }

    pub fn is_alive(&self) -> bool {
        self.state == ProbeState::Alive
    }
}

struct ProxyBase {
    base_url: String,
}

/// Where a format peek reads from. A direct URL is checked like any other
/// public source; a proxy entry id reuses the stored headers and origins.
pub enum PeekTarget<'a> {
    Direct(&'a Url),
    Proxy(&'a str),
}

pub struct PstreamProxy {
    client: reqwest::Client,
    entries: Arc<Mutex<HashMap<String, ProxyEntry>>>,
    base: RwLock<Option<ProxyBase>>,
    permits: Arc<tokio::sync::Semaphore>,
    shutdown: Mutex<Option<oneshot::Sender<()>>>,
    loopback_enabled: bool,
    /// Challenge cookies live here while Marquee runs, shared by every stream.
    cookies: Arc<ChallengeCookieStore>,
    /// The challenge host the last request to an entry reached, if any.
    challenges: Arc<Mutex<HashMap<String, ChallengeRecord>>>,
}

impl PstreamProxy {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .user_agent(format!("Marquee/{}", env!("CARGO_PKG_VERSION")))
            .connect_timeout(std::time::Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .pool_max_idle_per_host(0)
            .build()
            .expect("pstream proxy client");
        Self {
            client,
            entries: Arc::new(Mutex::new(HashMap::new())),
            base: RwLock::new(None),
            permits: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT)),
            shutdown: Mutex::new(None),
            loopback_enabled: true,
            cookies: Arc::new(ChallengeCookieStore::new()),
            challenges: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Gated construction for the self-hosted server: no loopback listener
    /// is ever bound, so `ensure_base` and `proxy_url_for` fail closed
    /// instead of opening an unauthenticated entry point beside the main
    /// server. Probes that need the proxy answer unknown. Browser-facing
    /// streams use `scoped_url_for` plus the authenticated same-origin
    /// `/extension-stream` route, never this listener.
    pub fn without_loopback_listener() -> Self {
        let mut proxy = Self::new();
        proxy.loopback_enabled = false;
        proxy
    }

    /// The tenant and host scoped in-memory cookie store, shared with the
    /// browser check. A lookup always names its tenant.
    pub fn cookies(&self) -> Arc<ChallengeCookieStore> {
        Arc::clone(&self.cookies)
    }

    /// Ask one registered stream once, through the loopback, and read back the
    /// challenge host the response reached. One ranged request, body dropped.
    /// The signed URL never leaves Rust; the caller only needs the host.
    pub async fn probe_challenge(&self, id: &str, timeout: Duration) -> Option<ChallengeRecord> {
        self.challenges.lock().await.remove(id);
        let loopback = self.proxy_url_for(id).await.ok()?;
        let request = self
            .client
            .get(&loopback)
            .header(ACCEPT, "*/*")
            .header(ACCEPT_ENCODING, "identity")
            .header(RANGE, "bytes=0-0");
        if let Ok(Ok(response)) = tokio::time::timeout(timeout, request.send()).await {
            // Dropping the response aborts whatever body the upstream left.
            drop(response);
        }
        self.challenges.lock().await.remove(id)
    }

    /// The 16 hex entry id inside a same-origin plan URL
    /// (`/extension-stream/{id}`). A direct upstream URL, a native session
    /// URL and anything carrying a query, fragment or credentials has no
    /// entry id here, so those rows stay honestly outside the browser check.
    pub fn entry_id_from_same_origin_plan_url(raw: &str) -> Option<String> {
        let path: String = if raw.trim().starts_with('/') {
            raw.trim().to_string()
        } else {
            let url = Url::parse(raw.trim()).ok()?;
            if url.query().is_some()
                || url.fragment().is_some()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.port().is_some()
            {
                return None;
            }
            url.path().to_string()
        };
        if path.contains(['?', '#', '\\']) {
            return None;
        }
        let rest = path.strip_prefix(&format!("{SAME_ORIGIN_STREAM_PREFIX}/"))?;
        if valid_entry_id(rest) {
            Some(rest.to_ascii_lowercase())
        } else {
            None
        }
    }

    /// Ask one owned entry upstream through the same-origin route, inside
    /// Rust, and report the challenge the forwarding core recorded. No
    /// loopback listener is started: the request is built in memory and the
    /// tenant owner check inside `serve_same_origin` still applies. The
    /// body is read only for a challenge status, bounded, and only the
    /// marker verdict leaves this function.
    pub async fn probe_challenge_same_origin(
        &self,
        tenant_id: i64,
        id: &str,
        timeout: Duration,
    ) -> Option<ChallengeProbe> {
        const BODY_LIMIT: usize = 512 * 1024;
        self.challenges.lock().await.remove(id);
        let request = internal_stream_request(id);
        let outcome = tokio::time::timeout(timeout, async {
            let response = self.serve_same_origin(tenant_id, id, request).await;
            let status = response.status().as_u16();
            let record = self.challenges.lock().await.remove(id);
            let record = record?;
            let confirmed = if matches!(status, 403 | 429 | 503) {
                match axum::body::to_bytes(response.into_body(), BODY_LIMIT).await {
                    Ok(bytes) => challenge_body_marker(bytes.as_ref()),
                    Err(_) => false,
                }
            } else {
                false
            };
            Some(ChallengeProbe { record, confirmed })
        })
        .await;
        outcome.ok().flatten()
    }

    /// Re-ask one owned entry upstream through the same-origin route with
    /// whatever cookie the tenant store holds for its host. True only when
    /// the upstream answers successfully and the forwarding core recorded
    /// no challenge: a proxy failure, a same-origin refusal or a still
    /// challenged answer never counts as verified.
    pub async fn verify_same_origin_not_challenged(
        &self,
        tenant_id: i64,
        id: &str,
        timeout: Duration,
    ) -> bool {
        self.challenges.lock().await.remove(id);
        let request = internal_stream_request(id);
        let outcome =
            tokio::time::timeout(timeout, self.serve_same_origin(tenant_id, id, request)).await;
        let Ok(response) = outcome else {
            return false;
        };
        let success = response.status().is_success();
        drop(response);
        success && self.challenges.lock().await.remove(id).is_none()
    }

    /// The 16 hex entry id inside one of this proxy's own loopback URLs.
    pub fn entry_id_from_loopback(url: &Url) -> Option<String> {
        if url.scheme() != "http" || url.host_str() != Some("127.0.0.1") {
            return None;
        }
        let rest = url.path().strip_prefix('/')?;
        let (_, tail) = rest.split_once('/')?;
        let id = tail.strip_prefix("pstream/")?;
        if id.len() == 16 && id.chars().all(|c| c.is_ascii_hexdigit()) {
            Some(id.to_ascii_lowercase())
        } else {
            None
        }
    }

    pub fn register(&self, url: Url, headers: Vec<(String, String)>) -> AppResult<String> {
        self.register_with_origins(url, headers, Vec::new())
    }

    /// Register a stream with the media origins its pack declared. Playlist
    /// children and redirect hops may then reach those origins, and nothing
    /// else, while every other boundary check stays the same.
    pub fn register_with_origins(
        &self,
        url: Url,
        headers: Vec<(String, String)>,
        media_origins: Vec<HostRule>,
    ) -> AppResult<String> {
        self.insert_entry(None, url, headers, media_origins)
    }

    /// Register a browser-facing entry for one tenant and extension. The
    /// owner is the only thing the authenticated same-origin route trusts, and
    /// it is recorded here in Rust, never supplied by the page.
    pub fn register_owned(
        &self,
        owner: ProxyOwner,
        url: Url,
        headers: Vec<(String, String)>,
        media_origins: Vec<HostRule>,
    ) -> AppResult<String> {
        self.insert_entry(Some(owner), url, headers, media_origins)
    }

    fn insert_entry(
        &self,
        owner: Option<ProxyOwner>,
        url: Url,
        headers: Vec<(String, String)>,
        media_origins: Vec<HostRule>,
    ) -> AppResult<String> {
        let id = crate::proxy::random_hex(8)?;
        if let Ok(mut entries) = self.entries.try_lock() {
            entries.insert(
                id.clone(),
                ProxyEntry {
                    url,
                    headers: sanitize_headers(headers),
                    media_origins,
                    owner,
                },
            );
        }
        Ok(id)
    }

    /// The browser-facing URL for one owned entry. The loopback listener is
    /// never started when it is disabled: the authenticated same-origin route
    /// is the only door. The entry owner is checked so a plan cannot hand out
    /// another tenant's entry id.
    pub async fn scoped_url_for(&self, owner: &ProxyOwner, id: &str) -> AppResult<String> {
        {
            let entries = self.entries.lock().await;
            let entry = entries.get(id).ok_or_else(|| {
                AppError::media_playback_proxy("The extension stream is unavailable.")
            })?;
            if entry.owner.as_ref() != Some(owner) {
                return Err(AppError::media_playback_proxy(
                    "The extension stream is unavailable.",
                ));
            }
        }
        if self.loopback_enabled {
            self.proxy_url_for(id).await
        } else {
            Ok(same_origin_stream_path(id))
        }
    }

    /// Serve one browser-facing entry over the authenticated same-origin route.
    ///
    /// Ownership is checked against the resolved tenant before anything is
    /// fetched: an entry registered for another tenant, or a probe entry with
    /// no owner, answers not found exactly like an unknown id. The forwarding
    /// core then runs with the same redirect, header, cookie and body rules as
    /// the loopback listener, minus the loopback path token.
    pub async fn serve_same_origin(&self, tenant_id: i64, id: &str, request: Request) -> Response {
        if !valid_entry_id(id) {
            return plain(StatusCode::NOT_FOUND, "That extension stream is unknown.");
        }
        let entry = {
            let entries = self.entries.lock().await;
            entries.get(id).cloned()
        };
        let Some(entry) = entry else {
            return plain(StatusCode::NOT_FOUND, "That extension stream is unknown.");
        };
        if entry
            .owner
            .as_ref()
            .is_none_or(|owner| owner.tenant_id != tenant_id)
        {
            return plain(StatusCode::NOT_FOUND, "That extension stream is unknown.");
        }
        let state = ProxyState {
            base: EntryBase::SameOrigin,
            entries: Arc::clone(&self.entries),
            client: self.client.clone(),
            permits: Arc::clone(&self.permits),
            cookies: Arc::clone(&self.cookies),
            challenges: Arc::clone(&self.challenges),
        };
        forward_entry(Arc::new(state), id.to_string(), entry, request).await
    }

    pub async fn proxy_url_for(&self, id: &str) -> AppResult<String> {
        let base = self.ensure_base().await?;
        Ok(format!("{base}/pstream/{id}"))
    }

    pub async fn ensure_base(&self) -> AppResult<String> {
        {
            let guard = self.base.read().await;
            if let Some(base) = guard.as_ref() {
                return Ok(base.base_url.clone());
            }
        }
        self.start().await
    }

    async fn start(&self) -> AppResult<String> {
        if !self.loopback_enabled {
            return Err(AppError::media_playback_proxy(
                "The extension stream proxy is unavailable.",
            ));
        }
        let token = crate::proxy::random_hex(32)?;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|_| {
                AppError::media_playback_proxy("The extension stream proxy could not start.")
            })?;
        let addr: SocketAddr = listener.local_addr().map_err(|_| {
            AppError::media_playback_proxy("The extension stream proxy has no address.")
        })?;
        let port = addr.port();
        let base_url = format!("http://127.0.0.1:{port}/{token}");
        let state = ProxyState {
            base: EntryBase::Loopback {
                token: token.clone(),
                port,
            },
            entries: Arc::clone(&self.entries),
            client: self.client.clone(),
            permits: Arc::clone(&self.permits),
            cookies: Arc::clone(&self.cookies),
            challenges: Arc::clone(&self.challenges),
        };
        let app = Router::new()
            .fallback(any(handle_pstream))
            .with_state(Arc::new(state));
        let (shutdown, signal) = oneshot::channel::<()>();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = signal.await;
                })
                .await;
        });
        // Keep the sender alive for the lifetime of the proxy. Dropping it
        // here would resolve the graceful-shutdown signal at once and the
        // loopback server would close before the first playlist request.
        *self.shutdown.lock().await = Some(shutdown);
        {
            let mut guard = self.base.write().await;
            *guard = Some(ProxyBase {
                base_url: base_url.clone(),
            });
        }
        Ok(base_url)
    }

    /// Probe one validated source row. The URL and headers come from Rust's
    /// resolve result, never from the page. A probe that runs past its budget
    /// leaves the row unknown: it was slow, not proven dead.
    pub async fn probe(
        &self,
        url: &Url,
        headers: &[(String, String)],
        needs_proxy: bool,
        kind: ProbeKind,
        timeout: Duration,
    ) -> ProbeOutcome {
        match tokio::time::timeout(timeout, self.probe_fetch(url, headers, needs_proxy, kind)).await
        {
            Ok(outcome) => outcome,
            Err(_) => ProbeOutcome::unknown("timeout"),
        }
    }

    /// One bounded prefix read. No new entry for a proxy target, no full
    /// download, and a timeout answers with the declared container only.
    pub async fn peek_format(
        &self,
        target: PeekTarget<'_>,
        kind: ProbeKind,
        timeout: Duration,
    ) -> PlaybackFormatHint {
        match tokio::time::timeout(timeout, self.peek_fetch(target, kind)).await {
            Ok(hint) => hint,
            Err(_) => sniff_format(stream_kind(kind), &[]),
        }
    }

    async fn peek_fetch(&self, target: PeekTarget<'_>, kind: ProbeKind) -> PlaybackFormatHint {
        let declared = stream_kind(kind);
        let (fetch_url, direct, stored, cookie) = match target {
            PeekTarget::Direct(url) => {
                if public_https_url(url.as_str()).is_none() {
                    return PlaybackFormatHint::default();
                }
                // A direct row never consults the cookie store: the browser
                // fetches it itself, so a server-side cookie could not help.
                (url.to_string(), true, Vec::new(), None)
            }
            PeekTarget::Proxy(id) => {
                if !valid_entry_id(id) {
                    return PlaybackFormatHint::default();
                }
                let entry = {
                    let entries = self.entries.lock().await;
                    entries.get(id).cloned()
                };
                let Some(entry) = entry else {
                    return PlaybackFormatHint::default();
                };
                // Read the entry's own origin with its stored headers and
                // the owning tenant's cookie for this host, if one is held.
                // This needs no loopback listener, so the same peek works on
                // the server where only the authenticated same-origin route
                // exists.
                let tenant_id = entry
                    .owner
                    .as_ref()
                    .map(|owner| owner.tenant_id)
                    .unwrap_or(OWNERLESS_TENANT_ID);
                let cookie = self.cookies.cookie_for_tenant_url(tenant_id, &entry.url);
                (entry.url.to_string(), false, entry.headers, cookie)
            }
        };
        let request = |range: bool| {
            let mut request = self
                .client
                .get(&fetch_url)
                .header(ACCEPT_ENCODING, "identity");
            if direct {
                request = request.header(reqwest::header::USER_AGENT, BROWSER_USER_AGENT);
            }
            if let Some(cookie) = &cookie {
                request = request.header(reqwest::header::COOKIE, cookie);
            }
            for (name, value) in &stored {
                request = request.header(name.as_str(), value.as_str());
            }
            if range {
                request = request.header(RANGE, format!("bytes=0-{}", MAX_HINT_PREFIX_BYTES - 1));
            }
            request
        };
        let ranged = kind == ProbeKind::Mp4;
        let mut response = match request(ranged).send().await {
            Ok(response) => response,
            Err(_) => return sniff_format(declared, &[]),
        };
        let retry_plain = ranged
            && (response.status() == reqwest::StatusCode::FORBIDDEN
                || response.status() == reqwest::StatusCode::RANGE_NOT_SATISFIABLE
                || response.status().is_server_error());
        if retry_plain {
            response = match request(false).send().await {
                Ok(response) => response,
                Err(_) => return sniff_format(declared, &[]),
            };
        }
        if !response.status().is_success() {
            return sniff_format(declared, &[]);
        }
        let prefix = take_prefix(&mut response, MAX_HINT_PREFIX_BYTES).await;
        sniff_format(declared, &prefix)
    }

    async fn probe_fetch(
        &self,
        url: &Url,
        headers: &[(String, String)],
        needs_proxy: bool,
        kind: ProbeKind,
    ) -> ProbeOutcome {
        let (fetch_url, direct) = if needs_proxy || !headers.is_empty() {
            let Ok(id) = self.register(url.clone(), headers.to_vec()) else {
                return ProbeOutcome::unknown("unprobed");
            };
            match self.proxy_url_for(&id).await {
                Ok(fetch_url) => (fetch_url, false),
                Err(_) => return ProbeOutcome::unknown("unprobed"),
            }
        } else {
            (url.to_string(), true)
        };
        // A fresh builder per attempt keeps the second GET independent of the
        // ranged one. Direct probes look like a browser; proxies already carry
        // the row's stored headers on the upstream fetch.
        let request = |range: bool| {
            let mut request = self
                .client
                .get(&fetch_url)
                .header(ACCEPT_ENCODING, "identity");
            if direct {
                request = request.header(reqwest::header::USER_AGENT, BROWSER_USER_AGENT);
            }
            if range {
                request = request.header(RANGE, format!("bytes=0-{}", MAX_HINT_PREFIX_BYTES - 1));
            }
            request
        };
        match kind {
            ProbeKind::Hls => {
                let mut response = match request(false).send().await {
                    Ok(response) => response,
                    Err(_) => return ProbeOutcome::dead("request failed"),
                };
                let status = response.status();
                if status != reqwest::StatusCode::OK {
                    return ProbeOutcome::dead(format!("status {}", status.as_u16()));
                }
                // The proxy has already rewritten this playlist. Its body is
                // the same one the player will get, so sniff it here.
                let prefix = take_prefix(&mut response, MAX_HINT_PREFIX_BYTES).await;
                let format = sniff_format(StreamKind::Hls, &prefix);
                if playlist_prefix(&prefix) {
                    ProbeOutcome::alive().with_format(format)
                } else {
                    ProbeOutcome::dead("not a playlist").with_format(format)
                }
            }
            ProbeKind::Mp4 => {
                let mut response = match request(true).send().await {
                    Ok(response) => response,
                    Err(_) => return ProbeOutcome::dead("request failed"),
                };
                let ranged_status = response.status();
                // Some file hosts reject a one byte Range with 403, 416 or a
                // gateway error while serving the same file to a plain GET.
                // A range rejection says nothing about whether the file plays.
                let retry_plain = ranged_status == reqwest::StatusCode::FORBIDDEN
                    || ranged_status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE
                    || ranged_status.is_server_error();
                if retry_plain {
                    response = match request(false).send().await {
                        Ok(response) => response,
                        Err(_) => return ProbeOutcome::dead("request failed"),
                    };
                }
                let status = response.status();
                if !status.is_success() {
                    return ProbeOutcome::dead(format!("status {}", status.as_u16()));
                }
                let content_type = response
                    .headers()
                    .get(CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let video_ish = content_type.contains("video/")
                    || content_type.contains("application/octet-stream")
                    || content_type.contains("mp4")
                    || content_type.contains("webm");
                // One byte proves the row alive. The bounded prefix is the
                // format hint, and dropping the response aborts the rest of
                // the download, exactly as a player seek would.
                let prefix = take_prefix(&mut response, MAX_HINT_PREFIX_BYTES).await;
                let format = sniff_format(StreamKind::Mp4, &prefix);
                if video_ish || !prefix.is_empty() {
                    ProbeOutcome::alive().with_format(format)
                } else {
                    ProbeOutcome::dead("empty response").with_format(format)
                }
            }
        }
    }
}

impl Default for PstreamProxy {
    fn default() -> Self {
        Self::new()
    }
}

/// Where a proxied entry's own URL lives. The loopback listener serves
/// `http://127.0.0.1:{port}/{token}/pstream/{id}`; the self-hosted server serves
/// the authenticated same-origin `/extension-stream/{id}` instead.
#[derive(Clone)]
enum EntryBase {
    Loopback { token: String, port: u16 },
    SameOrigin,
}

impl EntryBase {
    fn entry_url(&self, id: &str) -> String {
        match self {
            Self::Loopback { token, port } => {
                format!("http://127.0.0.1:{port}/{token}/pstream/{id}")
            }
            Self::SameOrigin => same_origin_stream_path(id),
        }
    }
}

#[derive(Clone)]
struct ProxyState {
    base: EntryBase,
    entries: Arc<Mutex<HashMap<String, ProxyEntry>>>,
    client: reqwest::Client,
    permits: Arc<tokio::sync::Semaphore>,
    cookies: Arc<ChallengeCookieStore>,
    challenges: Arc<Mutex<HashMap<String, ChallengeRecord>>>,
}

async fn handle_pstream(State(state): State<Arc<ProxyState>>, request: Request) -> Response {
    let EntryBase::Loopback { token, port } = &state.base else {
        return plain(
            StatusCode::NOT_FOUND,
            "No extension stream matches this path.",
        );
    };
    if !host_allowed(request.headers(), *port) {
        return plain(StatusCode::FORBIDDEN, "Invalid proxy host.");
    }
    if request.method() == Method::OPTIONS {
        return cors_preflight();
    }
    let path = request.uri().path().to_string();
    let Some(id) = request_id(&path, token) else {
        return plain(
            StatusCode::NOT_FOUND,
            "No extension stream matches this path.",
        );
    };
    let entry = {
        let entries = state.entries.lock().await;
        entries.get(&id).cloned()
    };
    let Some(entry) = entry else {
        return plain(StatusCode::NOT_FOUND, "That extension stream is unknown.");
    };
    forward_entry(state, id, entry, request).await
}

/// One in-memory GET for an internal same-origin forward. It carries no
/// token query and no caller headers: `forward_entry` reads only the Range
/// below, and the entry's stored headers and tenant cookie are attached on
/// the upstream hop inside Rust.
fn internal_stream_request(id: &str) -> Request {
    Request::builder()
        .method(Method::GET)
        .uri(same_origin_stream_path(id))
        .header(ACCEPT, "*/*")
        .header(ACCEPT_ENCODING, "identity")
        .header(RANGE, "bytes=0-0")
        .body(Body::empty())
        .expect("internal stream request")
}

fn valid_entry_id(id: &str) -> bool {
    id.len() == 16 && id.chars().all(|c| c.is_ascii_hexdigit())
}

/// The forwarding core shared by the loopback listener and the authenticated
/// same-origin route. The path token check belongs to the caller; everything
/// after the entry lookup lives here.
async fn forward_entry(
    state: Arc<ProxyState>,
    id: String,
    entry: ProxyEntry,
    request: Request,
) -> Response {
    if *request.method() != Method::GET && *request.method() != Method::HEAD {
        return plain(
            StatusCode::METHOD_NOT_ALLOWED,
            "Only GET and HEAD are proxied.",
        );
    }
    if query_has_token(request.uri().query()) {
        return plain(
            StatusCode::BAD_REQUEST,
            "The proxy does not accept a token query.",
        );
    }
    let permit = match state.permits.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => return plain(StatusCode::SERVICE_UNAVAILABLE, "The proxy is busy."),
    };
    let head = *request.method() == Method::HEAD;
    // The cookie lookup names the tenant that owns this entry. An ownerless
    // probe entry reads only the internal ownerless key, never a tenant's.
    let tenant_id = entry
        .owner
        .as_ref()
        .map(|owner| owner.tenant_id)
        .unwrap_or(OWNERLESS_TENANT_ID);
    let is_playlist_hint = entry.url.path().to_ascii_lowercase().ends_with(".m3u8");
    let mut upstream = entry.url.clone();
    for _ in 0..=MAX_REDIRECTS {
        let started = crate::profiling::timer();
        let sent = send_upstream(
            &state.client,
            &upstream,
            UpstreamRequest {
                origin: &entry.url,
                headers: &entry.headers,
                incoming: request.headers(),
                head,
                is_playlist: is_playlist_hint,
                cookies: &state.cookies,
                tenant_id,
            },
        )
        .await;
        if let Some(started) = started {
            let outcome = match &sent {
                Ok(response) => crate::profiling::status_outcome(response.status().as_u16()),
                Err(_) => "network_error",
            };
            crate::profiling::observe_upstream("extension_stream", outcome, started);
        }
        let mut response = match sent {
            Ok(response) => response,
            Err(_) => return plain(StatusCode::BAD_GATEWAY, "The stream request failed."),
        };
        // A challenge page is remembered against this entry so the player can
        // offer a browser check instead of calling it a codec error. Only a
        // host the entry may already reach is recorded; the signed URL and its
        // query stay in Rust.
        if is_challenge_response(
            response.status().as_u16(),
            header_text(response.headers(), "server").as_str(),
            header_text(response.headers(), "cf-mitigated").as_str(),
            header_text(response.headers(), "content-type").as_str(),
        ) && redirect_allowed(&entry.url, &upstream, &entry.media_origins)
        {
            if let Some(host) = upstream.host_str() {
                let host = host.to_ascii_lowercase();
                if normalize_cookie_host(&host).is_some() {
                    // Keep only a safe page path from the challenged URL. The
                    // signed stream URL and its token bearing query stay here.
                    let path = safe_challenge_path(&upstream);
                    let mut challenges = state.challenges.lock().await;
                    // A mark is short lived and read once. Cap the map so a
                    // long session with many streams cannot grow it forever.
                    if challenges.len() < 64 || challenges.contains_key(&id) {
                        challenges.insert(
                            id.clone(),
                            ChallengeRecord {
                                host,
                                status: response.status().as_u16(),
                                path,
                            },
                        );
                    }
                }
            }
        }
        if response.status().is_redirection() {
            let Some(location) = response.headers().get(reqwest::header::LOCATION) else {
                return plain(StatusCode::BAD_GATEWAY, "The media redirect had no target.");
            };
            let Ok(location) = location.to_str() else {
                return plain(StatusCode::BAD_GATEWAY, "The media redirect was invalid.");
            };
            let Ok(next) = upstream.join(location) else {
                return plain(StatusCode::BAD_GATEWAY, "The media redirect was invalid.");
            };
            if query_has_token(next.query()) {
                return plain(
                    StatusCode::BAD_GATEWAY,
                    "The media redirect carried a token query.",
                );
            }
            if !redirect_allowed(&upstream, &next, &entry.media_origins) {
                return plain(
                    StatusCode::BAD_GATEWAY,
                    "The media redirect left the server origin.",
                );
            }
            upstream = next;
            continue;
        }
        if head {
            return forward_response(response, head, permit, Vec::new()).await;
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        // A youplex style proxy hides the .m3u8 suffix behind /proxy?url= and
        // some file hosts label their playlists as text/html. Read a small
        // prefix so the body can decide what it is before anything is streamed.
        let prefix = take_prefix(&mut response, PLAYLIST_PEEK_BYTES).await;
        let looks_playlist = is_playlist_hint
            || content_type.contains("mpegurl")
            || upstream.path().to_ascii_lowercase().ends_with(".m3u8")
            || playlist_prefix(&prefix);
        if looks_playlist && response.status().is_success() {
            return forward_playlist(response, permit, &state, &entry, &upstream, prefix).await;
        }
        let looks_subtitle = entry.url.path().to_ascii_lowercase().ends_with(".vtt")
            || entry.url.path().to_ascii_lowercase().ends_with(".srt")
            || content_type.contains("vtt")
            || content_type.contains("srt")
            || content_type.contains("text/plain");
        if looks_subtitle && response.status().is_success() {
            return forward_subtitle(response, permit, prefix).await;
        }
        return forward_response(response, head, permit, prefix).await;
    }
    plain(
        StatusCode::BAD_GATEWAY,
        "The media server redirected too many times.",
    )
}

fn request_id(path: &str, token: &str) -> Option<String> {
    let path = path.strip_prefix('/')?;
    let (first, rest) = path.split_once('/')?;
    if !constant_time_eq(first.as_bytes(), token.as_bytes()) {
        return None;
    }
    let rest = rest.strip_prefix("pstream/")?;
    if rest.is_empty() || rest.contains('/') || rest.contains('?') || rest.contains('#') {
        return None;
    }
    if rest.len() != 16 || !rest.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    Some(rest.to_string())
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

fn host_allowed(headers: &HeaderMap, port: u16) -> bool {
    headers
        .get(HOST)
        .and_then(|value| value.to_str().ok())
        .map(|value| value == format!("127.0.0.1:{port}") || value == format!("localhost:{port}"))
        .unwrap_or(false)
}

fn header_text(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string()
}

fn query_has_token(query: Option<&str>) -> bool {
    let Some(query) = query else {
        return false;
    };
    url::form_urlencoded::parse(query.as_bytes())
        .any(|(name, _)| name.eq_ignore_ascii_case("X-Plex-Token"))
}

fn sanitize_headers(headers: Vec<(String, String)>) -> Vec<(String, String)> {
    headers
        .into_iter()
        .filter_map(|(name, value)| {
            let name = name.trim().to_ascii_lowercase();
            if !matches!(
                name.as_str(),
                "accept" | "accept-language" | "referer" | "origin" | "user-agent"
            ) {
                return None;
            }
            let cleaned = value.replace(['\r', '\n', '\0'], "").trim().to_string();
            if cleaned.is_empty() || cleaned.len() > 1024 {
                return None;
            }
            Some((name, cleaned))
        })
        .take(16)
        .collect()
}

fn same_origin(left: &Url, right: &Url) -> bool {
    left.scheme() == right.scheme()
        && left.host_str() == right.host_str()
        && left.port_or_known_default() == right.port_or_known_default()
}

/// The only stored headers that may follow a redirect hop to another origin.
/// They identify the request to a CDN without proving who the user is; any
/// credential header (authorization, cookie, api key, token) stays on the
/// origin the entry named.
fn header_may_cross_origin(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "accept" | "accept-language" | "origin" | "referer" | "user-agent"
    )
}

/// A redirect hop may leave the entry origin only for a host the pack
/// declared. The declared rule is the same one net.fetch and row validation
/// use, and the target must still be public https with no credentials, no
/// private or loopback host and the default port.
fn declared_origin_allowed(url: &Url, media_origins: &[HostRule]) -> bool {
    if public_https_url(url.as_str()).is_none() {
        return false;
    }
    media_origins.iter().any(|rule| rule.allows(url))
}

fn redirect_allowed(from: &Url, to: &Url, media_origins: &[HostRule]) -> bool {
    same_origin(from, to) || declared_origin_allowed(to, media_origins)
}

/// The per-request pieces `send_upstream` needs beyond the client and URL.
struct UpstreamRequest<'a> {
    /// The origin the proxy entry was registered for.
    origin: &'a Url,
    /// Stored headers from the entry.
    headers: &'a [(String, String)],
    /// Headers of the browser request.
    incoming: &'a HeaderMap,
    head: bool,
    is_playlist: bool,
    cookies: &'a ChallengeCookieStore,
    /// The tenant whose cookie, if any, may ride on this hop.
    tenant_id: i64,
}

async fn send_upstream(
    client: &reqwest::Client,
    url: &Url,
    parts: UpstreamRequest<'_>,
) -> Result<reqwest::Response, reqwest::Error> {
    let UpstreamRequest {
        origin,
        headers,
        incoming,
        head,
        is_playlist,
        cookies,
        tenant_id,
    } = parts;
    let method = if head {
        reqwest::Method::HEAD
    } else {
        reqwest::Method::GET
    };
    let mut request = client
        .request(method, url.clone())
        .header(ACCEPT_ENCODING, "identity");
    // Tenant and host scoped: a cookie stored for one tenant is never
    // attached to another tenant's request, and a cookie for one origin is
    // never attached to a redirect hop on another one.
    if let Some(cookie) = cookies.cookie_for_tenant_url(tenant_id, url) {
        request = request.header(reqwest::header::COOKIE, cookie);
    }
    for (name, value) in headers {
        // Stored headers can carry credentials. On a redirect hop to another
        // origin only presentation headers cross; an auth header stays on the
        // origin the entry named.
        if same_origin(origin, url) || header_may_cross_origin(name) {
            request = request.header(name.as_str(), value.as_str());
        }
    }
    if !is_playlist {
        if let Some(value) = incoming.get(RANGE) {
            request = request.header(RANGE, value);
        }
        if let Some(value) = incoming.get(IF_RANGE) {
            request = request.header(IF_RANGE, value);
        }
    }
    if headers.is_empty() {
        request = request.header(ACCEPT, "*/*");
    }
    request.send().await
}

/// Pull a small prefix off the front of a response. The caller carries it into
/// the buffered or streaming forwarder so no byte is lost.
async fn take_prefix(response: &mut reqwest::Response, want: usize) -> Vec<u8> {
    let mut prefix = Vec::with_capacity(want);
    while prefix.len() < want {
        match response.chunk().await {
            Ok(Some(chunk)) => prefix.extend_from_slice(&chunk),
            _ => break,
        }
    }
    prefix
}

/// The declared kind a probe or peek starts from, before any bytes are read.
fn stream_kind(kind: ProbeKind) -> StreamKind {
    match kind {
        ProbeKind::Mp4 => StreamKind::Mp4,
        ProbeKind::Hls => StreamKind::Hls,
    }
}

fn forwarded_headers(response: &reqwest::Response) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for name in FORWARDED_HEADERS.iter().copied() {
        if let Some(value) = response.headers().get(name) {
            if let Ok(name) = name.parse::<axum::http::HeaderName>() {
                if let Ok(value) = HeaderValue::from_bytes(value.as_bytes()) {
                    headers.insert(name, value);
                }
            }
        }
    }
    headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    headers.insert(
        ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static("Content-Length, Content-Range, Accept-Ranges"),
    );
    headers
}

async fn forward_response(
    response: reqwest::Response,
    head: bool,
    permit: tokio::sync::OwnedSemaphorePermit,
    prefix: Vec<u8>,
) -> Response {
    let status =
        StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let headers = forwarded_headers(&response);
    let cap = MAX_STREAM_BYTES;
    if response.content_length().is_some_and(|length| length > cap) {
        return plain(
            StatusCode::BAD_GATEWAY,
            "The extension response is too large.",
        );
    }
    if head {
        return build_response(status, headers, Body::empty());
    }
    let stream = response
        .bytes_stream()
        .map(|item| item.map(|bytes| bytes.to_vec()));
    let limited = futures_util::stream::try_unfold(
        (stream, cap, permit, Some(prefix)),
        |(mut stream, remaining, permit, first)| async move {
            let bytes = match first {
                Some(bytes) => bytes,
                None => match stream.next().await {
                    None => return Ok(None),
                    Some(Err(_)) => return Err(std::io::Error::other("upstream stream failed")),
                    Some(Ok(bytes)) => bytes,
                },
            };
            if bytes.len() as u64 > remaining {
                return Err(std::io::Error::other("upstream body exceeded the cap"));
            }
            let left = remaining - bytes.len() as u64;
            Ok(Some((bytes, (stream, left, permit, None))))
        },
    );
    build_response(status, headers, Body::from_stream(limited))
}

async fn forward_subtitle(
    response: reqwest::Response,
    permit: tokio::sync::OwnedSemaphorePermit,
    prefix: Vec<u8>,
) -> Response {
    let _permit = permit;
    let status =
        StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut headers = forwarded_headers(&response);
    headers.remove(CONTENT_LENGTH);
    headers.remove("content-encoding");
    headers.remove("content-range");
    headers.remove("accept-ranges");
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/vtt; charset=utf-8"),
    );
    if response
        .content_length()
        .is_some_and(|length| length > MAX_SUBTITLE_BYTES)
    {
        return plain(
            StatusCode::BAD_GATEWAY,
            "The extension subtitle is too large.",
        );
    }
    let rest = match response.bytes().await {
        Ok(bytes) => bytes,
        Err(_) => return plain(StatusCode::BAD_GATEWAY, "The subtitle request failed."),
    };
    let mut bytes = Vec::with_capacity(prefix.len() + rest.len());
    bytes.extend_from_slice(&prefix);
    bytes.extend_from_slice(&rest);
    if bytes.len() as u64 > MAX_SUBTITLE_BYTES {
        return plain(
            StatusCode::BAD_GATEWAY,
            "The extension subtitle is too large.",
        );
    }
    let text = match String::from_utf8(bytes.to_vec()) {
        Ok(text) => text,
        Err(_) => {
            return plain(
                StatusCode::BAD_GATEWAY,
                "The extension subtitle is not text.",
            )
        }
    };
    let Some(vtt) = srt_to_vtt(&text) else {
        return plain(
            StatusCode::BAD_GATEWAY,
            "The extension subtitle is not WebVTT or SRT.",
        );
    };
    if let Ok(length) = HeaderValue::from_str(&vtt.len().to_string()) {
        headers.insert(CONTENT_LENGTH, length);
    }
    build_response(status, headers, Body::from(vtt))
}

async fn forward_playlist(
    response: reqwest::Response,
    permit: tokio::sync::OwnedSemaphorePermit,
    state: &ProxyState,
    entry: &ProxyEntry,
    upstream: &Url,
    prefix: Vec<u8>,
) -> Response {
    let _permit = permit;
    let status =
        StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut headers = forwarded_headers(&response);
    if response
        .content_length()
        .is_some_and(|length| length > MAX_PLAYLIST_BYTES)
    {
        return plain(
            StatusCode::BAD_GATEWAY,
            "The extension playlist is too large.",
        );
    }
    let rest = match response.bytes().await {
        Ok(bytes) => bytes,
        Err(_) => return plain(StatusCode::BAD_GATEWAY, "The stream request failed."),
    };
    let mut bytes = Vec::with_capacity(prefix.len() + rest.len());
    bytes.extend_from_slice(&prefix);
    bytes.extend_from_slice(&rest);
    if bytes.len() as u64 > MAX_PLAYLIST_BYTES {
        return plain(
            StatusCode::BAD_GATEWAY,
            "The extension playlist is too large.",
        );
    }
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(_) => {
            return plain(
                StatusCode::BAD_GATEWAY,
                "The extension playlist is not text.",
            )
        }
    };
    let rewritten = match rewrite_playlist(
        &text,
        upstream,
        &state.base,
        &state.entries,
        &entry.headers,
        &entry.media_origins,
        entry.owner.clone(),
    )
    .await
    {
        Ok(rewritten) => rewritten,
        Err(()) => {
            return plain(
                StatusCode::BAD_GATEWAY,
                "The extension playlist pointed outside its origin.",
            )
        }
    };
    if let Ok(length) = HeaderValue::from_str(&rewritten.len().to_string()) {
        headers.insert(CONTENT_LENGTH, length);
    }
    // A host that serves a playlist as text/html would otherwise hand the
    // player a rewritten manifest with a lying content type.
    let is_mpegurl = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains("mpegurl"));
    if !is_mpegurl {
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/vnd.apple.mpegurl"),
        );
    }
    build_response(status, headers, Body::from(rewritten))
}

#[allow(clippy::too_many_arguments)]
async fn rewrite_playlist(
    body: &str,
    playlist_url: &Url,
    base: &EntryBase,
    entries: &Arc<Mutex<HashMap<String, ProxyEntry>>>,
    headers: &[(String, String)],
    media_origins: &[HostRule],
    owner: Option<ProxyOwner>,
) -> Result<String, ()> {
    let mut output = String::with_capacity(body.len() + 128);
    let mut wrote = false;
    for line in body.lines() {
        if wrote {
            output.push('\n');
        }
        let rewritten = rewrite_playlist_line(
            line,
            playlist_url,
            base,
            entries,
            headers,
            media_origins,
            owner.clone(),
        )
        .await?;
        output.push_str(&rewritten);
        wrote = true;
    }
    if body.ends_with('\n') && wrote {
        output.push('\n');
    }
    Ok(output)
}

#[allow(clippy::too_many_arguments)]
async fn rewrite_playlist_line(
    line: &str,
    playlist_url: &Url,
    base: &EntryBase,
    entries: &Arc<Mutex<HashMap<String, ProxyEntry>>>,
    headers: &[(String, String)],
    media_origins: &[HostRule],
    owner: Option<ProxyOwner>,
) -> Result<String, ()> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(line.to_string());
    }
    if trimmed.starts_with('#') {
        if !line.contains("URI=\"") {
            return Ok(line.to_string());
        }
        let mut out = String::with_capacity(line.len() + 64);
        let mut cursor = 0;
        while let Some(relative) = line[cursor..].find("URI=\"") {
            let start = cursor + relative + 5;
            let Some(end_relative) = line[start..].find('"') else {
                return Err(());
            };
            let end = start + end_relative;
            out.push_str(&line[cursor..start]);
            let rewritten = register_rewritten_url(
                &line[start..end],
                playlist_url,
                base,
                entries,
                headers,
                media_origins,
                owner.clone(),
            )
            .await?;
            out.push_str(&rewritten);
            cursor = end;
        }
        out.push_str(&line[cursor..]);
        return Ok(out);
    }
    register_rewritten_url(
        trimmed,
        playlist_url,
        base,
        entries,
        headers,
        media_origins,
        owner,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn register_rewritten_url(
    raw: &str,
    playlist_url: &Url,
    base: &EntryBase,
    entries: &Arc<Mutex<HashMap<String, ProxyEntry>>>,
    headers: &[(String, String)],
    media_origins: &[HostRule],
    owner: Option<ProxyOwner>,
) -> Result<String, ()> {
    let mut trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(raw.to_string());
    }
    // `./720.m3u8` is a sibling reference, not an escape. Strip the leading
    // dot segments before the checks below; `../` is still rejected.
    while let Some(rest) = trimmed.strip_prefix("./") {
        trimmed = rest;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("data:") || lower.starts_with("skd:") {
        return Err(());
    }
    if trimmed.contains('#') {
        return Err(());
    }
    if let Some((scheme, _)) = trimmed.split_once(':') {
        if !scheme.is_empty()
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
            && (lower.starts_with("http://") || lower.starts_with("https://"))
        {
            let url = Url::parse(trimmed).map_err(|_| ())?;
            if url.scheme() != "https" {
                return Err(());
            }
            if query_has_token(url.query()) {
                return Err(());
            }
            if !same_origin_for_hls(playlist_url, &url)
                && !declared_origin_allowed(&url, media_origins)
            {
                return Err(());
            }
            let id = crate::proxy::random_hex(8).map_err(|_| ())?;
            {
                let mut guard = entries.lock().await;
                guard.insert(
                    id.clone(),
                    ProxyEntry {
                        url,
                        headers: headers.to_vec(),
                        media_origins: media_origins.to_vec(),
                        // A playlist child of an owned entry keeps the owner,
                        // so the same tenant can fetch it from the web route.
                        owner: owner.clone(),
                    },
                );
            }
            return Ok(base.entry_url(&id));
        }
        if !scheme.is_empty()
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        {
            return Err(());
        }
    }
    if trimmed
        .split('/')
        .any(|segment| segment == ".." || segment == ".")
    {
        return Err(());
    }
    let (path, query) = match trimmed.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (trimmed, None),
    };
    if path.is_empty() {
        return Err(());
    }
    let mut resolved = playlist_url.clone();
    if let Some(base) = playlist_url.path().rsplit_once('/') {
        let prefix = base.0;
        let mut url = playlist_url.clone();
        let joined = if path.starts_with('/') {
            path.to_string()
        } else if prefix.is_empty() || prefix == "/" {
            format!("/{path}")
        } else {
            format!("{prefix}/{path}")
        };
        url.set_path(&joined);
        url.set_query(query);
        url.set_fragment(None);
        resolved = url;
    }
    if resolved.scheme() != "https" && !resolved.scheme().starts_with("http") {
        return Err(());
    }
    if query_has_token(resolved.query()) {
        return Err(());
    }
    let id = crate::proxy::random_hex(8).map_err(|_| ())?;
    {
        let mut guard = entries.lock().await;
        guard.insert(
            id.clone(),
            ProxyEntry {
                url: resolved,
                headers: headers.to_vec(),
                media_origins: media_origins.to_vec(),
                owner,
            },
        );
    }
    Ok(base.entry_url(&id))
}

fn same_origin_for_hls(playlist: &Url, candidate: &Url) -> bool {
    playlist.scheme() == candidate.scheme()
        && playlist.host_str() == candidate.host_str()
        && playlist.port_or_known_default() == candidate.port_or_known_default()
}

fn srt_to_vtt(body: &str) -> Option<String> {
    let text = body
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let trimmed = text.trim_start();
    if trimmed.to_ascii_uppercase().starts_with("WEBVTT") {
        let mut output = trimmed.to_string();
        if !output.ends_with('\n') {
            output.push('\n');
        }
        return Some(output);
    }
    let mut cues = Vec::new();
    for block in text.split("\n\n") {
        let lines: Vec<&str> = block
            .lines()
            .map(str::trim_end)
            .filter(|line| !line.trim().is_empty())
            .collect();
        if lines.is_empty() {
            continue;
        }
        let start = if lines[0]
            .trim()
            .chars()
            .all(|character| character.is_ascii_digit())
            && lines.len() > 1
        {
            1
        } else {
            0
        };
        let Some(time) = lines.get(start) else {
            continue;
        };
        let time_parts: Vec<&str> = time.split_whitespace().collect();
        if time_parts.len() < 3 || time_parts[1] != "-->" {
            continue;
        }
        let mut cue = format!(
            "{} --> {} line:85%",
            time_parts[0].replace(',', "."),
            time_parts[2].replace(',', ".")
        );
        for line in &lines[start + 1..] {
            cue.push('\n');
            cue.push_str(line);
        }
        cues.push(cue);
    }
    if cues.is_empty() {
        return None;
    }
    Some(format!("WEBVTT\n\n{}\n", cues.join("\n\n")))
}

fn plain(status: StatusCode, message: &'static str) -> Response {
    let mut response = (status, message).into_response();
    response
        .headers_mut()
        .insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    response
}

fn cors_preflight() -> Response {
    let mut response = StatusCode::NO_CONTENT.into_response();
    let headers = response.headers_mut();
    headers.insert(
        ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, HEAD"),
    );
    headers.insert(
        ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Range, If-Range"),
    );
    headers.insert(ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("600"));
    response
}

fn build_response(status: StatusCode, headers: HeaderMap, body: Body) -> Response {
    let mut response = Response::new(body);
    *response.status_mut() = status;
    for (name, value) in headers.iter() {
        response.headers_mut().insert(name.clone(), value.clone());
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_ids_use_the_token_path_shape() {
        assert!(request_id("/abc123/pstream/0123456789abcdef", "abc123").is_some());
        assert!(request_id("/wrong/pstream/0123456789abcdef", "abc123").is_none());
        assert!(request_id("/abc123/pstream/short", "abc123").is_none());
        assert!(request_id("/abc123/pstream/0123456789abcdef/extra", "abc123").is_none());
    }

    /// Decision 3: without the loopback listener, an owned entry gets the
    /// authenticated same-origin path, an owner mismatch is refused, and a
    /// probe entry with no owner is never browser reachable.
    #[tokio::test]
    async fn scoped_url_for_is_same_origin_without_a_listener_and_checks_the_owner() {
        let proxy = PstreamProxy::without_loopback_listener();
        let owner = ProxyOwner {
            tenant_id: 7,
            extension_id: "app.marquee.test".to_string(),
        };
        let id = proxy
            .register_owned(
                owner.clone(),
                Url::parse("https://media.example.com/film.mp4").expect("url"),
                vec![("referer".to_string(), "https://pack.example/".to_string())],
                Vec::new(),
            )
            .expect("entry");
        assert!(
            proxy.ensure_base().await.is_err(),
            "the loopback listener must stay gated off"
        );
        let url = proxy
            .scoped_url_for(&owner, &id)
            .await
            .expect("same-origin url");
        assert_eq!(url, format!("/extension-stream/{id}"));
        let other = ProxyOwner {
            tenant_id: 8,
            extension_id: owner.extension_id.clone(),
        };
        assert!(proxy.scoped_url_for(&other, &id).await.is_err());
        let probe = proxy
            .register(
                Url::parse("https://media.example.com/probe.mp4").expect("url"),
                Vec::new(),
            )
            .expect("probe");
        assert!(
            proxy.scoped_url_for(&owner, &probe).await.is_err(),
            "an ownerless probe entry is not browser reachable"
        );
    }

    /// A rewritten playlist child inherits the parent owner so the same
    /// tenant can fetch it from the same-origin route.
    #[tokio::test]
    async fn playlist_children_keep_the_entry_owner() {
        let entries = Arc::new(Mutex::new(HashMap::new()));
        let playlist = Url::parse("https://hls.example.com/master.m3u8").expect("playlist");
        let owner = ProxyOwner {
            tenant_id: 3,
            extension_id: "app.marquee.test".to_string(),
        };
        let rewritten = register_rewritten_url(
            "https://hls.example.com/720.ts",
            &playlist,
            &EntryBase::SameOrigin,
            &entries,
            &[],
            &[],
            Some(owner.clone()),
        )
        .await
        .expect("rewrite");
        assert!(rewritten.starts_with("/extension-stream/"), "{rewritten}");
        let entries = entries.lock().await;
        let child = entries.values().next().expect("child entry");
        assert_eq!(child.owner, Some(owner));
    }

    #[test]
    fn header_allowlist_keeps_proxy_safe() {
        let cleaned = sanitize_headers(vec![
            ("Referer".to_string(), "https://example.com/".to_string()),
            ("X-Evil".to_string(), "drop".to_string()),
            ("Origin".to_string(), "https://example.com\r\n".to_string()),
            ("User-Agent".to_string(), "".to_string()),
        ]);
        assert_eq!(cleaned.len(), 2);
        assert!(cleaned.iter().all(|(name, _)| name != "x-evil"));
        assert!(cleaned.iter().all(|(_, value)| !value.contains('\n')));
    }

    /// A 600 MiB video is an ordinary film, not an oversized response. The
    /// old 512 MiB stream cap answered it with a 502 before a single frame.
    #[tokio::test]
    async fn pstream_proxy_streams_a_video_above_the_old_cap() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind upstream");
        let address = listener.local_addr().expect("upstream address");
        let upstream = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut request = [0u8; 1024];
                let _ = stream.read(&mut request);
                let head = "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\n\
                            Content-Length: 629145600\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(head.as_bytes());
                let mut body = vec![0u8; 128];
                body[..8].copy_from_slice(&[0x00, 0x00, 0x00, 0x18, b'f', b't', b'y', b'p']);
                let _ = stream.write_all(&body);
                let _ = stream.flush();
                // Hold the connection open until the client drops it, so the
                // declared length is never contradicted mid-test. The timeout
                // keeps the thread from outliving a failed assertion.
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                let mut sink = [0u8; 1];
                let _ = stream.read(&mut sink);
            }
        });
        let proxy = PstreamProxy::new();
        let id = proxy
            .register(
                Url::parse(&format!("http://{address}/film.mp4")).expect("upstream url"),
                Vec::new(),
            )
            .expect("entry");
        let loopback = proxy.proxy_url_for(&id).await.expect("loopback");
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .expect("client");
        let mut response = client
            .get(&loopback)
            .header(reqwest::header::RANGE, "bytes=0-")
            .send()
            .await
            .expect("proxy fetch");
        assert_eq!(
            response.status(),
            reqwest::StatusCode::OK,
            "a 600 MiB video must not be rejected"
        );
        let first = response
            .chunk()
            .await
            .expect("first chunk")
            .expect("video bytes");
        assert!(first.len() >= 64);
        assert_eq!(
            &first[..8],
            &[0x00, 0x00, 0x00, 0x18, b'f', b't', b'y', b'p']
        );
        drop(response);
        upstream.join().expect("upstream thread");
    }

    fn youplex_param(path: &str, name: &str) -> Option<String> {
        let query = path.split_once('?')?.1;
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    }

    fn encode_once(value: &str) -> String {
        url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
    }

    const REFERER: &str = "https://api.youplex.site/";

    fn youplex_query(target: &str) -> String {
        format!(
            "url={}&ref=https%3A%2F%2Fyouplex.site%2F&direct=true&exp=1732384800&sig=a1b2c3d4",
            encode_once(target)
        )
    }

    /// A mock that answers the signed youplex proxy shape. The playlist it
    /// returns names its variants and segments with relative `proxy?url=...`
    /// URLs whose `url` value is a target carrying its own query string. The
    /// target is already percent encoded once; embedding it in the outer `url`
    /// parameter encodes it a second time, just like the live proxy.
    #[tokio::test]
    async fn pstream_proxy_rewrites_nested_queries_and_plays_hls_segments() {
        use crate::jellyfin::mock::{MockJellyfin, Reply};

        // This target is itself a youplex proxy URL with a full query string.
        // Its own values are encoded once, so the outer `url` carries %253A.
        let inner = "https://api.youplex.site/proxy?url=https%3A%2F%2Fcs.cno.global%2Fhls%2Fseg0.ts&ref=https%3A%2F%2Fyouplex.site%2F&direct=true&exp=1732384800&sig=a1b2c3d4";
        assert!(youplex_query(inner).contains("%253A"));

        let mock = MockJellyfin::start(move |request| {
            let target = youplex_param(&request.path, "url").unwrap_or_default();
            if target.contains("master.m3u8") {
                let body = format!(
                    "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-STREAM-INF:BANDWIDTH=1000000\nproxy?{}\n",
                    youplex_query("https://cs.cno.global/hls/720.m3u8")
                );
                Reply::bytes_with_headers(
                    200,
                    "application/vnd.apple.mpegurl",
                    body.into_bytes(),
                    vec![],
                )
            } else if target.contains("720.m3u8") {
                let body = format!(
                    "#EXTM3U\n#EXT-X-VERSION:3\n#EXTINF:4.000,\nproxy?{}\n",
                    youplex_query(inner)
                );
                Reply::bytes_with_headers(
                    200,
                    "application/vnd.apple.mpegurl",
                    body.into_bytes(),
                    vec![],
                )
            } else {
                Reply::bytes(200, "video/mp2t", vec![0, 1, 2, 3])
            }
        });
        let playlist_url = Url::parse(&format!(
            "{}/proxy?{}",
            mock.base_url().as_str().trim_end_matches('/'),
            youplex_query("https://cs.cno.global/hls/master.m3u8")
        ))
        .expect("playlist url");
        let proxy = PstreamProxy::new();
        let id = proxy
            .register(
                playlist_url,
                vec![("referer".to_string(), REFERER.to_string())],
            )
            .expect("entry");
        let loopback = proxy.proxy_url_for(&id).await.expect("loopback");

        let client = reqwest::Client::new();
        let response = client.get(&loopback).send().await.expect("playlist fetch");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let body = response.text().await.expect("playlist body");
        assert!(body.starts_with("#EXTM3U"), "playlist body: {body}");
        assert!(
            body.contains("/pstream/"),
            "variant was not rewritten: {body}"
        );
        assert!(!body.contains("youplex.site"), "upstream leaked: {body}");
        let rewritten_variant = body
            .lines()
            .map(str::trim)
            .find(|line| line.starts_with("http://127.0.0.1"))
            .expect("rewritten variant url");
        let variant_response = client
            .get(rewritten_variant)
            .send()
            .await
            .expect("variant fetch");
        let variant_body = variant_response.text().await.expect("variant body");
        assert!(variant_body.starts_with("#EXTM3U"));
        assert!(
            !variant_body.contains("youplex.site"),
            "segment leaked: {variant_body}"
        );
        let rewritten_segment = variant_body
            .lines()
            .map(str::trim)
            .find(|line| line.starts_with("http://127.0.0.1"))
            .expect("rewritten segment url");

        let segment = client
            .get(rewritten_segment)
            .send()
            .await
            .expect("segment fetch")
            .bytes()
            .await
            .expect("segment bytes");
        assert_eq!(segment.as_ref(), &[0, 1, 2, 3]);

        let requests = mock.requests();
        let variant_request = requests
            .iter()
            .find(|request| {
                youplex_param(&request.path, "url").as_deref()
                    == Some("https://cs.cno.global/hls/720.m3u8")
            })
            .expect("upstream variant request carried the full target");
        assert_eq!(
            variant_request.headers.get("referer").map(String::as_str),
            Some(REFERER),
            "the stored referer must reach the upstream variant fetch"
        );
        let upstream = requests
            .iter()
            .find(|request| youplex_param(&request.path, "url").as_deref() == Some(inner))
            .expect("upstream segment request carried the full target");
        assert_eq!(
            upstream.headers.get("referer").map(String::as_str),
            Some(REFERER),
            "the stored referer must reach the upstream segment fetch"
        );
        let playlist = requests
            .iter()
            .find(|request| {
                youplex_param(&request.path, "url").as_deref()
                    == Some("https://cs.cno.global/hls/master.m3u8")
            })
            .expect("upstream playlist request");
        assert_eq!(
            playlist.headers.get("referer").map(String::as_str),
            Some(REFERER),
            "the stored referer must reach the upstream playlist fetch"
        );
    }

    /// The caption route shares the proxy. A proxied SRT with nested query
    /// parameters must come back as WebVTT, and the upstream must see the full
    /// target and the stored referer.
    #[tokio::test]
    async fn pstream_proxy_converts_caption_with_nested_query() {
        use crate::jellyfin::mock::{MockJellyfin, Reply};

        let srt_target = "https://api.youplex.site/proxy?url=https%3A%2F%2Fcdn.example.com%2Ffilm.srt&ref=https%3A%2F%2Fyouplex.site%2F&direct=true&exp=1732384800&sig=a1b2c3d4";
        let srt = "1\n00:00:01,000 --> 00:00:02,000\nHello\n";
        let expected = srt_target.to_string();
        let mock = MockJellyfin::start(move |request| {
            assert_eq!(
                youplex_param(&request.path, "url").as_deref(),
                Some(expected.as_str())
            );
            Reply::bytes(200, "text/plain", srt.as_bytes().to_vec())
        });
        let caption_url = Url::parse(&format!(
            "{}/proxy?{}",
            mock.base_url().as_str().trim_end_matches('/'),
            youplex_query(srt_target)
        ))
        .expect("caption url");
        let proxy = PstreamProxy::new();
        let id = proxy
            .register(
                caption_url,
                vec![("referer".to_string(), REFERER.to_string())],
            )
            .expect("entry");
        let loopback = proxy.proxy_url_for(&id).await.expect("loopback");

        let response = reqwest::Client::new()
            .get(&loopback)
            .send()
            .await
            .expect("caption fetch");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let body = response.text().await.expect("caption body");
        assert!(body.starts_with("WEBVTT"), "caption body: {body}");
        assert!(body.contains("00:00:01.000 --> 00:00:02.000 line:85%"));

        let requests = mock.requests();
        let upstream = requests
            .iter()
            .find(|request| youplex_param(&request.path, "url").as_deref() == Some(srt_target))
            .expect("upstream caption request carried the full target");
        assert_eq!(
            upstream.headers.get("referer").map(String::as_str),
            Some(REFERER),
            "the stored referer must reach the upstream caption fetch"
        );
    }

    #[test]
    fn srt_conversion_keeps_webvtt_and_rejects_plain_text() {
        let srt = "1\n00:00:01,000 --> 00:00:02,000\nHi\n";
        let vtt = srt_to_vtt(srt).expect("srt");
        assert!(vtt.starts_with("WEBVTT\n\n"));
        assert!(vtt.contains("00:00:01.000 --> 00:00:02.000 line:85%"));
        let passthrough =
            srt_to_vtt("WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nHi\n").expect("webvtt");
        assert_eq!(passthrough, "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nHi\n");
        assert!(srt_to_vtt("plain text").is_none());
    }

    /// The live oneshows master is served as `text/html` and names its variants
    /// with `./720.m3u8` style relative paths. A playlist must be recognised by
    /// its `#EXTM3U` body even when the content type lies, and a leading `./`
    /// is a normal sibling reference, not a path escape.
    #[tokio::test]
    async fn pstream_proxy_rewrites_html_typed_master_with_relative_variants() {
        use crate::jellyfin::mock::{MockJellyfin, Reply};

        let master_target = "https://media.example.com/hls/master.m3u8";
        let mock = MockJellyfin::start(move |request| {
            let target = youplex_param(&request.path, "url").unwrap_or_default();
            if target == master_target {
                Reply::bytes_with_headers(
                    200,
                    "text/html; charset=UTF-8",
                    b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-STREAM-INF:BANDWIDTH=800000\n./720.m3u8\n"
                        .to_vec(),
                    vec![],
                )
            } else if request.path.starts_with("/720.m3u8") {
                Reply::bytes_with_headers(
                    200,
                    "text/html; charset=UTF-8",
                    b"#EXTM3U\n#EXT-X-VERSION:3\n#EXTINF:4.000,\nseg0.ts\n".to_vec(),
                    vec![],
                )
            } else if request.path.contains("seg0.ts") {
                Reply::bytes(200, "video/mp2t", vec![9, 8, 7, 6])
            } else {
                Reply::status(404)
            }
        });
        let playlist_url = Url::parse(&format!(
            "{}/proxy?{}",
            mock.base_url().as_str().trim_end_matches('/'),
            youplex_query(master_target)
        ))
        .expect("playlist url");
        let proxy = PstreamProxy::new();
        let id = proxy
            .register(
                playlist_url,
                vec![("referer".to_string(), REFERER.to_string())],
            )
            .expect("entry");
        let loopback = proxy.proxy_url_for(&id).await.expect("loopback");

        let client = reqwest::Client::new();
        let response = client.get(&loopback).send().await.expect("master fetch");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let body = response.text().await.expect("master body");
        assert!(
            body.starts_with("#EXTM3U") && body.contains("/pstream/"),
            "html typed master was not rewritten: {body}"
        );
        let variant = body
            .lines()
            .map(str::trim)
            .find(|line| line.starts_with("http://127.0.0.1"))
            .expect("rewritten relative variant");
        let variant_response = client.get(variant).send().await.expect("variant fetch");
        assert_eq!(variant_response.status(), reqwest::StatusCode::OK);
        let variant_body = variant_response.text().await.expect("variant body");
        let segment = variant_body
            .lines()
            .map(str::trim)
            .find(|line| line.starts_with("http://127.0.0.1"))
            .expect("rewritten segment");
        let bytes = client
            .get(segment)
            .send()
            .await
            .expect("segment fetch")
            .bytes()
            .await
            .expect("segment bytes");
        assert_eq!(bytes.as_ref(), &[9, 8, 7, 6]);
    }

    /// A media playlist can carry an init map, an AES key URI, byte ranges and
    /// discontinuity markers. The URI attributes must be rewritten with the
    /// same nested query rule as plain segment lines, and the loopback must
    /// keep Range and 206 forwarding for the segment fetch.
    #[tokio::test]
    async fn pstream_proxy_rewrites_map_key_and_ranges_with_nested_queries() {
        use crate::jellyfin::mock::{MockJellyfin, Reply};

        let map = "https://media.example.com/hls/init.mp4";
        let key = "https://media.example.com/hls/key.bin";
        let target = "https://media.example.com/hls/master.m3u8";
        let mock = MockJellyfin::start(move |request| {
            let wanted = youplex_param(&request.path, "url").unwrap_or_default();
            if wanted == target {
                let body = format!(
                    "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-MAP:URI=\"proxy?{}\"\n\
                     #EXT-X-KEY:METHOD=AES-128,URI=\"proxy?{}\"\n\
                     #EXT-X-DISCONTINUITY\n#EXTINF:4.000,\n#EXT-X-BYTERANGE:512@0\nproxy?{}\n",
                    youplex_query(map),
                    youplex_query(key),
                    youplex_query("https://media.example.com/hls/seg0.ts")
                );
                Reply::bytes(200, "application/vnd.apple.mpegurl", body.into_bytes())
            } else if wanted == map {
                Reply::bytes(200, "video/mp4", vec![1, 2, 3, 4])
            } else if wanted == key {
                Reply::bytes(200, "application/octet-stream", vec![5, 6, 7, 8])
            } else if request.headers.get("range").map(String::as_str) == Some("bytes=0-1") {
                Reply::bytes_with_headers(
                    206,
                    "video/mp2t",
                    vec![9, 9],
                    vec![
                        ("Accept-Ranges".to_string(), "bytes".to_string()),
                        ("Content-Range".to_string(), "bytes 0-1/4".to_string()),
                    ],
                )
            } else {
                Reply::bytes_with_headers(
                    200,
                    "video/mp2t",
                    vec![9, 9, 9, 9],
                    vec![("Accept-Ranges".to_string(), "bytes".to_string())],
                )
            }
        });
        let playlist_url = Url::parse(&format!(
            "{}/proxy?{}",
            mock.base_url().as_str().trim_end_matches('/'),
            youplex_query(target)
        ))
        .expect("playlist url");
        let proxy = PstreamProxy::new();
        let id = proxy
            .register(
                playlist_url,
                vec![("referer".to_string(), REFERER.to_string())],
            )
            .expect("entry");
        let loopback = proxy.proxy_url_for(&id).await.expect("loopback");
        let client = reqwest::Client::new();
        let body = client
            .get(&loopback)
            .send()
            .await
            .expect("playlist fetch")
            .text()
            .await
            .expect("playlist body");
        assert!(
            body.contains("#EXT-X-MAP:URI=\"http://127.0.0.1"),
            "map: {body}"
        );
        assert!(
            body.contains("#EXT-X-KEY:METHOD=AES-128,URI=\"http://127.0.0.1"),
            "key: {body}"
        );
        assert!(
            body.contains("#EXT-X-BYTERANGE:512@0"),
            "byterange lost: {body}"
        );
        assert!(
            body.contains("#EXT-X-DISCONTINUITY"),
            "discontinuity lost: {body}"
        );
        assert_eq!(
            body.matches("/pstream/").count(),
            3,
            "map, key and segment must all rewrite: {body}"
        );
        let rewritten: Vec<String> = body
            .match_indices("http://127.0.0.1")
            .map(|(start, _)| {
                let rest = &body[start..];
                let end = rest
                    .find(|c: char| c == '"' || c.is_whitespace())
                    .unwrap_or(rest.len());
                rest[..end].to_string()
            })
            .collect();
        assert_eq!(rewritten.len(), 3, "map, key and segment urls: {body}");
        for url in &rewritten {
            let status = client.get(url).send().await.expect("uri fetch").status();
            assert_eq!(status, reqwest::StatusCode::OK);
        }
        let segment = rewritten[2].clone();
        let ranged = client
            .get(&segment)
            .header(reqwest::header::RANGE, "bytes=0-1")
            .send()
            .await
            .expect("ranged fetch");
        assert_eq!(ranged.status(), reqwest::StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            ranged.headers().get("content-range").unwrap(),
            "bytes 0-1/4"
        );
    }

    /// The rewrite must keep rejecting escapes and foreign hosts.
    #[tokio::test]
    async fn playlist_rewrite_rejects_escape_and_foreign_host() {
        let entries = Arc::new(Mutex::new(HashMap::new()));
        let playlist = Url::parse("https://api.example.com/hls/master.m3u8").expect("playlist");
        let base = EntryBase::Loopback {
            token: "token".to_string(),
            port: 9,
        };
        for raw in ["../secret.m3u8", "a/../../secret.m3u8", "./../secret.m3u8"] {
            assert!(
                register_rewritten_url(raw, &playlist, &base, &entries, &[], &[], None)
                    .await
                    .is_err(),
                "escape was accepted: {raw}"
            );
        }
        assert!(
            register_rewritten_url(
                "https://evil.example.com/seg.ts",
                &playlist,
                &base,
                &entries,
                &[],
                &[],
                None
            )
            .await
            .is_err(),
            "foreign host was accepted"
        );
        assert!(
            entries.lock().await.is_empty(),
            "a rejected url was registered"
        );
    }

    fn host_rules(raw: &[&str]) -> Vec<HostRule> {
        raw.iter()
            .map(|rule| HostRule::parse(rule).expect("host rule"))
            .collect()
    }

    async fn rewrite_child(
        raw: &str,
        playlist: &Url,
        origins: &[HostRule],
    ) -> (Result<String, ()>, Arc<Mutex<HashMap<String, ProxyEntry>>>) {
        let entries = Arc::new(Mutex::new(HashMap::new()));
        let base = EntryBase::Loopback {
            token: "token".to_string(),
            port: 9,
        };
        let result =
            register_rewritten_url(raw, playlist, &base, &entries, &[], origins, None).await;
        (result, entries)
    }

    /// A playlist child on a host the pack declared is rewritten, and the
    /// registered child keeps the declared origins for its own nested
    /// playlist and redirect checks.
    #[tokio::test]
    async fn playlist_rewrite_accepts_declared_cross_origin_child() {
        let playlist = Url::parse("https://hls.example.com/master.m3u8").expect("playlist");
        let origins = host_rules(&["https://cdn.example.com"]);
        let (result, entries) =
            rewrite_child("https://cdn.example.com/720.ts", &playlist, &origins).await;
        let rewritten = result.expect("a declared child must be rewritten");
        assert!(
            rewritten.starts_with("http://127.0.0.1:9/token/pstream/"),
            "rewritten: {rewritten}"
        );
        let entries = entries.lock().await;
        assert_eq!(entries.len(), 1);
        let entry = entries.values().next().expect("entry");
        assert_eq!(entry.url.as_str(), "https://cdn.example.com/720.ts");
        assert_eq!(entry.media_origins, origins);
    }

    /// A wildcard rule covers subdomains only, never the apex host.
    #[tokio::test]
    async fn playlist_rewrite_accepts_wildcard_subdomain_only() {
        let playlist = Url::parse("https://hls.example.com/master.m3u8").expect("playlist");
        let origins = host_rules(&["https://*.cdn.example.com"]);
        let (accepted, _) =
            rewrite_child("https://edge.cdn.example.com/720.ts", &playlist, &origins).await;
        assert!(accepted.is_ok(), "a wildcard subdomain child must rewrite");
        let (apex, entries) =
            rewrite_child("https://cdn.example.com/720.ts", &playlist, &origins).await;
        assert!(apex.is_err(), "the wildcard must not cover the apex host");
        assert!(entries.lock().await.is_empty());
    }

    #[tokio::test]
    async fn playlist_rewrite_rejects_undeclared_cross_origin_child() {
        let playlist = Url::parse("https://hls.example.com/master.m3u8").expect("playlist");
        let origins = host_rules(&["https://cdn.example.com"]);
        let (result, entries) =
            rewrite_child("https://evil.example.com/720.ts", &playlist, &origins).await;
        assert!(result.is_err(), "an undeclared child was accepted");
        assert!(entries.lock().await.is_empty());
    }

    #[tokio::test]
    async fn playlist_rewrite_rejects_private_and_loopback_children() {
        let playlist = Url::parse("https://hls.example.com/master.m3u8").expect("playlist");
        let origins = host_rules(&["https://cdn.example.com", "https://*.example.net"]);
        for raw in [
            "https://127.0.0.1/720.ts",
            "https://localhost/720.ts",
            "https://192.168.50.5/720.ts",
            "https://10.50.0.7/720.ts",
            "https://user:pass@cdn.example.com/720.ts",
        ] {
            let (result, entries) = rewrite_child(raw, &playlist, &origins).await;
            assert!(
                result.is_err(),
                "a private or credentialed child was accepted: {raw}"
            );
            assert!(
                entries.lock().await.is_empty(),
                "a rejected child was registered: {raw}"
            );
        }
    }

    #[tokio::test]
    async fn playlist_rewrite_rejects_token_query_but_keeps_signed_queries() {
        let playlist = Url::parse("https://hls.example.com/master.m3u8").expect("playlist");
        let origins = host_rules(&["https://cdn.example.com"]);
        let (token, entries) = rewrite_child(
            "https://cdn.example.com/720.ts?X-Plex-Token=secret-value",
            &playlist,
            &origins,
        )
        .await;
        assert!(token.is_err(), "a token query must be rejected");
        assert!(entries.lock().await.is_empty());
        let (relative, entries) =
            rewrite_child("720.ts?X-Plex-Token=secret-value", &playlist, &origins).await;
        assert!(relative.is_err(), "a relative token query must be rejected");
        assert!(entries.lock().await.is_empty());
        let (signed, entries) = rewrite_child(
            "https://cdn.example.com/720.ts?exp=1732384800&sig=a1b2c3d4",
            &playlist,
            &origins,
        )
        .await;
        assert!(signed.is_ok(), "a signed media query must still rewrite");
        assert_eq!(entries.lock().await.len(), 1);
    }

    #[test]
    fn challenge_cookie_store_is_host_and_tenant_scoped_and_redacted() {
        let store = ChallengeCookieStore::new();
        let secret = "cf_clearance=fake-clearance-value";
        assert!(store.insert_for_tenant(2, "second.example", secret.to_string()));
        let second = Url::parse("https://second.example/bulk").expect("second");
        let first = Url::parse("https://first.example/file.mp4").expect("first");
        assert_eq!(
            store.cookie_for_tenant_url(2, &second).as_deref(),
            Some(secret)
        );
        assert!(
            store.cookie_for_tenant_url(3, &second).is_none(),
            "a cookie for one tenant reached another tenant"
        );
        assert!(
            store.cookie_for_tenant_url(2, &first).is_none(),
            "a cookie for one host reached another"
        );
        assert!(store
            .cookie_for_tenant_url(2, &Url::parse("http://second.example/").expect("plain"))
            .is_none());
        let debug = format!("{store:?}");
        assert!(
            !debug.contains("fake-clearance-value"),
            "Debug leaked the cookie: {debug}"
        );
        assert!(debug.contains("ChallengeCookieStore"));
        assert!(!store.insert_for_tenant(2, "second.example", "bad\r\nheader".to_string()));
        assert!(!store.insert_for_tenant(2, "", "a=b".to_string()));
        assert!(!store.insert_for_tenant(-1, "second.example", "a=b".to_string()));
        assert!(!store.insert_for_tenant(
            2,
            "second.example",
            "x".repeat(MAX_CHALLENGE_COOKIE_BYTES + 1)
        ));
        store.clear_host_for_tenant(3, "second.example");
        assert_eq!(
            store.cookie_for_tenant_url(2, &second).as_deref(),
            Some(secret),
            "clearing another tenant's host must not clear this tenant's cookie"
        );
        store.clear_host_for_tenant(2, "second.example");
        assert!(store.cookie_for_tenant_url(2, &second).is_none());
    }

    #[test]
    fn challenge_cookie_store_is_bounded_per_tenant() {
        let store = ChallengeCookieStore::new();
        for index in 0..(MAX_CHALLENGE_HOSTS + 4) {
            assert!(store.insert_for_tenant(2, &format!("h{index}.example"), format!("c={index}")));
        }
        assert_eq!(store.len(), MAX_CHALLENGE_HOSTS);
        // Another tenant gets its own bound and does not evict the first.
        for index in 0..MAX_CHALLENGE_HOSTS {
            assert!(store.insert_for_tenant(3, &format!("h{index}.example"), format!("d={index}")));
        }
        assert_eq!(store.len(), MAX_CHALLENGE_HOSTS * 2);
        let kept = Url::parse("https://h11.example/").expect("kept");
        assert!(store.cookie_for_tenant_url(2, &kept).is_some());
        store.clear_all();
        assert_eq!(store.len(), 0);
    }

    /// The stored cookie is attached by exact host. The first hop to the same
    /// server under another host name must not carry it.
    #[tokio::test]
    async fn challenge_cookie_is_sent_only_to_its_own_host() {
        use crate::jellyfin::mock::{MockJellyfin, Reply};

        let mock = MockJellyfin::start(|_| Reply::bytes(200, "video/mp4", vec![1, 2, 3, 4]));
        let port = mock.base_url().port().expect("mock port");
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("client");
        let store = ChallengeCookieStore::new();
        let secret = "cf_clearance=fake-clearance-value";
        assert!(store.insert_for_tenant(7, "localhost", secret.to_string()));
        let first = Url::parse(&format!("http://127.0.0.1:{port}/film.mp4")).expect("first");
        let second = Url::parse(&format!("http://localhost:{port}/film.mp4")).expect("second");
        let headers = HeaderMap::new();
        for (url, tenant_id) in [(&first, 7), (&second, 7), (&second, 8)] {
            let response = send_upstream(
                &client,
                url,
                UpstreamRequest {
                    origin: url,
                    headers: &[],
                    incoming: &headers,
                    head: true,
                    is_playlist: false,
                    cookies: &store,
                    tenant_id,
                },
            )
            .await
            .expect("send");
            drop(response);
        }
        let requests = mock.requests();
        assert_eq!(requests.len(), 3);
        assert!(
            !requests[0].headers.contains_key("cookie"),
            "the first host received the second host's cookie"
        );
        assert_eq!(
            requests[1].headers.get("cookie").map(String::as_str),
            Some(secret)
        );
        assert!(
            !requests[2].headers.contains_key("cookie"),
            "another tenant received the first tenant's cookie"
        );
    }

    #[tokio::test]
    async fn stored_credentials_do_not_follow_a_redirect_to_another_origin() {
        use crate::jellyfin::mock::{MockJellyfin, Reply};

        let mock = MockJellyfin::start(|_| Reply::bytes(200, "video/mp4", vec![1, 2, 3, 4]));
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("client");
        let origin = Url::parse("http://127.0.0.1:1/entry").expect("origin");
        let headers = vec![
            ("Authorization".to_string(), "Bearer stored".to_string()),
            ("X-Api-Key".to_string(), "stored-key".to_string()),
            ("Referer".to_string(), "https://pack.example/".to_string()),
            ("User-Agent".to_string(), "marquee-test".to_string()),
        ];
        let incoming = HeaderMap::new();
        let store = ChallengeCookieStore::new();
        let response = send_upstream(
            &client,
            mock.base_url(),
            UpstreamRequest {
                origin: &origin,
                headers: &headers,
                incoming: &incoming,
                head: true,
                is_playlist: false,
                cookies: &store,
                tenant_id: OWNERLESS_TENANT_ID,
            },
        )
        .await
        .expect("send");
        drop(response);
        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert!(
            !request.headers.contains_key("authorization"),
            "an auth header crossed to another origin"
        );
        assert!(
            !request.headers.contains_key("x-api-key"),
            "an api key crossed to another origin"
        );
        assert_eq!(
            request.headers.get("referer").map(String::as_str),
            Some("https://pack.example/")
        );
        assert_eq!(
            request.headers.get("user-agent").map(String::as_str),
            Some("marquee-test")
        );

        // The entry origin keeps every stored header.
        let same = MockJellyfin::start(|_| Reply::bytes(200, "video/mp4", vec![1]));
        let response = send_upstream(
            &client,
            same.base_url(),
            UpstreamRequest {
                origin: same.base_url(),
                headers: &headers,
                incoming: &incoming,
                head: true,
                is_playlist: false,
                cookies: &store,
                tenant_id: OWNERLESS_TENANT_ID,
            },
        )
        .await
        .expect("send");
        drop(response);
        let requests = same.requests();
        assert_eq!(
            requests[0].headers.get("authorization").map(String::as_str),
            Some("Bearer stored")
        );
    }

    #[tokio::test]
    async fn proxy_stops_after_bounded_redirects() {
        use crate::jellyfin::mock::{MockJellyfin, Reply};

        let mock = MockJellyfin::start(|request| {
            Reply::bytes_with_headers(
                302,
                "text/html",
                Vec::new(),
                vec![("Location".to_string(), format!("{}again", request.path))],
            )
        });
        let proxy = PstreamProxy::new();
        let id = proxy
            .register(mock.base_url().clone(), Vec::new())
            .expect("entry");
        let loopback = proxy.proxy_url_for(&id).await.expect("loopback");
        let response = reqwest::Client::new()
            .get(&loopback)
            .send()
            .await
            .expect("proxy fetch");
        assert_eq!(response.status(), reqwest::StatusCode::BAD_GATEWAY);
        assert_eq!(mock.requests().len(), MAX_REDIRECTS + 1);
    }

    #[tokio::test]
    async fn probe_challenge_records_the_host_of_a_challenge_response() {
        use crate::jellyfin::mock::{MockJellyfin, Reply};

        let mock = MockJellyfin::start(|_| {
            Reply::bytes_with_headers(
                403,
                "text/html",
                b"challenge".to_vec(),
                vec![
                    ("cf-mitigated".to_string(), "challenge".to_string()),
                    ("Server".to_string(), "cloudflare".to_string()),
                ],
            )
        });
        let proxy = PstreamProxy::new();
        let id = proxy
            .register(
                mock.base_url()
                    .join("bulk/challenge")
                    .expect("challenged url"),
                Vec::new(),
            )
            .expect("entry");
        let record = proxy
            .probe_challenge(&id, Duration::from_secs(5))
            .await
            .expect("challenge");
        assert_eq!(record.host(), "127.0.0.1");
        assert_eq!(record.status(), 403);
        assert_eq!(record.path(), Some("/bulk/challenge"));
        assert!(!format!("{record:?}")
            .to_ascii_lowercase()
            .contains("cf_clearance"));
    }

    #[test]
    fn safe_challenge_path_keeps_an_ordinary_page_path() {
        let url = Url::parse("https://p.111477.xyz/bulk/challenge").expect("url");
        assert_eq!(
            safe_challenge_path(&url).as_deref(),
            Some("/bulk/challenge")
        );
        let root = Url::parse("https://p.111477.xyz/").expect("root");
        assert_eq!(safe_challenge_path(&root).as_deref(), Some("/"));
    }

    #[test]
    fn safe_challenge_path_refuses_hostile_and_signed_urls() {
        for raw in [
            // A query is where this app carries X-Plex-Token, exp and sig.
            "https://p.111477.xyz/bulk?X-Plex-Token=secret-value",
            "https://p.111477.xyz/bulk?exp=1732384800&sig=a1b2c3d4",
            "https://p.111477.xyz/bulk#fragment",
            "https://user:secret@p.111477.xyz/bulk",
            "https://p.111477.xyz:8443/bulk",
            "http://p.111477.xyz/bulk",
            "https://127.0.0.1/bulk",
            "https://localhost/bulk",
            // Encoded separators and double encoded escapes stay in the path.
            "https://p.111477.xyz/a%2fb",
            "https://p.111477.xyz/a%5cb",
            "https://p.111477.xyz/%252e%252e/admin",
        ] {
            let url = Url::parse(raw).expect("url");
            assert!(safe_challenge_path(&url).is_none(), "{raw}");
        }
        let long = format!(
            "https://p.111477.xyz/{}",
            "a".repeat(MAX_CHALLENGE_PATH_BYTES)
        );
        let url = Url::parse(&long).expect("long url");
        assert!(safe_challenge_path(&url).is_none());
    }

    #[test]
    fn safe_challenge_path_keeps_only_the_normalized_dot_free_path() {
        // The URL parser resolves dot segments, including percent encoded
        // ones, before the proxy sees the URL. What reaches the store is the
        // resolved path, never the escape.
        for (raw, expected) in [
            ("https://p.111477.xyz/%2e%2e/admin", "/admin"),
            ("https://p.111477.xyz/a/../b", "/b"),
            ("https://p.111477.xyz/./bulk", "/bulk"),
            ("https://p.111477.xyz/a\\b", "/a/b"),
        ] {
            let url = Url::parse(raw).expect("url");
            assert_eq!(
                safe_challenge_path(&url).as_deref(),
                Some(expected),
                "{raw}"
            );
        }
    }

    #[tokio::test]
    async fn probe_challenge_ignores_a_plain_403() {
        use crate::jellyfin::mock::{MockJellyfin, Reply};

        let mock = MockJellyfin::start(|_| Reply::bytes(403, "text/plain", b"no".to_vec()));
        let proxy = PstreamProxy::new();
        let id = proxy
            .register(mock.base_url().clone(), Vec::new())
            .expect("entry");
        assert!(proxy
            .probe_challenge(&id, Duration::from_secs(5))
            .await
            .is_none());
    }

    #[test]
    fn same_origin_plan_urls_yield_only_their_entry_id() {
        assert_eq!(
            PstreamProxy::entry_id_from_same_origin_plan_url("/extension-stream/0123456789abcdef")
                .as_deref(),
            Some("0123456789abcdef")
        );
        assert_eq!(
            PstreamProxy::entry_id_from_same_origin_plan_url("/extension-stream/0123456789ABCDEF")
                .as_deref(),
            Some("0123456789abcdef")
        );
        for raw in [
            "https://media.example.com/master.m3u8",
            "/native/0123456789abcdef/master.m3u8",
            "/extension-stream/0123456789abcdef?token=secret",
            "/extension-stream/0123456789abcdef#fragment",
            "/extension-stream/short",
            "/extension-stream/0123456789abcdef/extra",
            "",
        ] {
            assert!(
                PstreamProxy::entry_id_from_same_origin_plan_url(raw).is_none(),
                "{raw}"
            );
        }
    }

    fn challenge_mock() -> crate::jellyfin::mock::MockJellyfin {
        use crate::jellyfin::mock::{MockJellyfin, Reply};
        MockJellyfin::start(|request| {
            let cookie = request.headers.get("cookie").cloned().unwrap_or_default();
            if cookie.contains("cf_clearance=good-clearance") {
                Reply::bytes(200, "video/mp4", vec![1, 2, 3])
            } else {
                Reply::bytes_with_headers(
                    403,
                    "text/html",
                    b"<html><script>window._cf_chl_opt={cvId:'x'};</script></html>".to_vec(),
                    vec![
                        ("cf-mitigated".to_string(), "challenge".to_string()),
                        ("Server".to_string(), "cloudflare".to_string()),
                    ],
                )
            }
        })
    }

    #[tokio::test]
    async fn same_origin_probe_confirms_a_real_challenge_without_a_listener() {
        let mock = challenge_mock();
        let proxy = PstreamProxy::without_loopback_listener();
        let id = proxy
            .register_owned(
                ProxyOwner {
                    tenant_id: 2,
                    extension_id: "test.pack".to_string(),
                },
                mock.base_url()
                    .join("bulk/challenge")
                    .expect("challenged url"),
                Vec::new(),
                Vec::new(),
            )
            .expect("entry");
        assert!(
            proxy.proxy_url_for(&id).await.is_err(),
            "the probe must not start a loopback listener"
        );
        let probe = proxy
            .probe_challenge_same_origin(2, &id, Duration::from_secs(5))
            .await
            .expect("challenge probe");
        assert!(probe.confirmed);
        assert_eq!(probe.record.host(), "127.0.0.1");
        assert_eq!(probe.record.status(), 403);
        assert_eq!(probe.record.path(), Some("/bulk/challenge"));
        // Another tenant cannot probe this entry at all.
        assert!(proxy
            .probe_challenge_same_origin(3, &id, Duration::from_secs(5))
            .await
            .is_none());
    }

    #[tokio::test]
    async fn same_origin_probe_leaves_a_plain_403_unconfirmed() {
        use crate::jellyfin::mock::{MockJellyfin, Reply};
        let plain = MockJellyfin::start(|_| Reply::bytes(403, "text/plain", b"no".to_vec()));
        let proxy = PstreamProxy::without_loopback_listener();
        let plain_id = proxy
            .register_owned(
                ProxyOwner {
                    tenant_id: 2,
                    extension_id: "test.pack".to_string(),
                },
                plain.base_url().clone(),
                Vec::new(),
                Vec::new(),
            )
            .expect("entry");
        assert!(proxy
            .probe_challenge_same_origin(2, &plain_id, Duration::from_secs(5))
            .await
            .is_none());

        // A challenge-shaped status whose body has no challenge options is
        // recorded but not confirmed, so no check is offered for it.
        let unmarked = MockJellyfin::start(|_| {
            Reply::bytes_with_headers(
                403,
                "text/html",
                b"<html><body>blocked</body></html>".to_vec(),
                vec![("cf-mitigated".to_string(), "challenge".to_string())],
            )
        });
        let unmarked_id = proxy
            .register_owned(
                ProxyOwner {
                    tenant_id: 2,
                    extension_id: "test.pack".to_string(),
                },
                unmarked.base_url().clone(),
                Vec::new(),
                Vec::new(),
            )
            .expect("entry");
        let probe = proxy
            .probe_challenge_same_origin(2, &unmarked_id, Duration::from_secs(5))
            .await
            .expect("recorded challenge");
        assert!(!probe.confirmed);
    }

    #[tokio::test]
    async fn same_origin_verify_succeeds_only_for_the_cookie_holding_tenant() {
        let mock = challenge_mock();
        let proxy = PstreamProxy::without_loopback_listener();
        let id = proxy
            .register_owned(
                ProxyOwner {
                    tenant_id: 2,
                    extension_id: "test.pack".to_string(),
                },
                mock.base_url()
                    .join("bulk/challenge")
                    .expect("challenged url"),
                Vec::new(),
                Vec::new(),
            )
            .expect("entry");
        assert!(
            !proxy
                .verify_same_origin_not_challenged(2, &id, Duration::from_secs(5))
                .await,
            "a challenged answer must not verify"
        );
        assert!(proxy.cookies().insert_for_tenant(
            2,
            "127.0.0.1",
            "cf_clearance=good-clearance".to_string()
        ));
        assert!(
            proxy
                .verify_same_origin_not_challenged(2, &id, Duration::from_secs(5))
                .await,
            "the holding tenant verifies once the upstream answers"
        );
        assert!(
            !proxy
                .verify_same_origin_not_challenged(3, &id, Duration::from_secs(5))
                .await,
            "another tenant has no cookie and no entry access"
        );
    }

    #[test]
    fn loopback_entry_ids_are_parsed_and_bounded() {
        let good = Url::parse("http://127.0.0.1:9/token/pstream/0123456789abcdef").expect("url");
        assert_eq!(
            PstreamProxy::entry_id_from_loopback(&good).as_deref(),
            Some("0123456789abcdef")
        );
        let https = Url::parse("https://127.0.0.1:9/token/pstream/0123456789abcdef").expect("url");
        assert!(PstreamProxy::entry_id_from_loopback(&https).is_none());
        let short = Url::parse("http://127.0.0.1:9/token/pstream/short").expect("url");
        assert!(PstreamProxy::entry_id_from_loopback(&short).is_none());
    }

    /// Every redirect hop is rechecked. A hop to a declared origin is
    /// followed, a hop to any other origin is refused, and a hop that is
    /// still the entry origin needs no declaration.
    #[test]
    fn redirect_rechecks_declared_origins_on_every_hop() {
        let from = Url::parse("https://hls.drama.example/master.m3u8").expect("origin");
        let origins = host_rules(&["https://*.drama.example"]);
        assert!(redirect_allowed(
            &from,
            &Url::parse("https://hls1.drama.example/720.ts").expect("declared"),
            &origins
        ));
        let undeclared = Url::parse("https://evil.example/720.ts").expect("undeclared");
        assert!(!redirect_allowed(&from, &undeclared, &origins));
        assert!(!redirect_allowed(&from, &undeclared, &[]));
        assert!(redirect_allowed(
            &from,
            &Url::parse("https://hls.drama.example/other.ts").expect("same origin"),
            &[]
        ));
        assert!(!redirect_allowed(
            &from,
            &Url::parse("http://hls1.drama.example/720.ts").expect("http"),
            &origins
        ));
        assert!(!redirect_allowed(
            &from,
            &Url::parse("https://127.0.0.1/720.ts").expect("loopback"),
            &origins
        ));
    }

    fn mock_url(mock: &crate::jellyfin::mock::MockJellyfin, suffix: &str) -> Url {
        Url::parse(&format!(
            "{}/{suffix}",
            mock.base_url().as_str().trim_end_matches('/')
        ))
        .expect("mock url")
    }

    #[tokio::test]
    async fn peek_format_direct_rejects_a_non_public_url() {
        use crate::jellyfin::mock::{MockJellyfin, Reply};

        let mock = MockJellyfin::start(|_| Reply::status(200));
        let url = mock_url(&mock, "film.mp4");
        let proxy = PstreamProxy::new();
        let hint = proxy
            .peek_format(
                PeekTarget::Direct(&url),
                ProbeKind::Mp4,
                Duration::from_secs(1),
            )
            .await;
        assert_eq!(hint, PlaybackFormatHint::default());
        assert!(mock.requests().is_empty(), "a private URL is never fetched");
    }

    #[tokio::test]
    async fn peek_format_proxy_uses_the_entry_headers() {
        use crate::jellyfin::mock::{MockJellyfin, Reply};

        let mock = MockJellyfin::start(|_| {
            Reply::bytes_with_headers(
                200,
                "application/vnd.apple.mpegurl",
                b"#EXTM3U\n#EXT-X-STREAM-INF:CODECS=\"hvc1.1.6.L93.B0,ec-3\"\n720.m3u8\n".to_vec(),
                vec![],
            )
        });
        let url = mock_url(&mock, "master.m3u8");
        let proxy = PstreamProxy::new();
        let id = proxy
            .register(
                url,
                vec![("referer".to_string(), "https://example.com/".to_string())],
            )
            .expect("entry");
        let hint = proxy
            .peek_format(
                PeekTarget::Proxy(&id),
                ProbeKind::Hls,
                Duration::from_secs(2),
            )
            .await;
        assert_eq!(hint.container.as_deref(), Some("hls"));
        assert_eq!(hint.video_codec.as_deref(), Some("hevc"));
        assert_eq!(hint.audio_codec.as_deref(), Some("eac3"));
        assert_eq!(hint.confidence, crate::player::FormatConfidence::Known);
        let requests = mock.requests();
        assert_eq!(
            requests[0].headers.get("referer").map(String::as_str),
            Some("https://example.com/"),
            "the stored headers must reach the peek fetch"
        );
    }

    #[tokio::test]
    async fn peek_format_times_out_to_the_declared_container() {
        use crate::jellyfin::mock::{MockJellyfin, Reply};

        let mock = MockJellyfin::start(|_| {
            std::thread::sleep(Duration::from_millis(300));
            Reply::status(200)
        });
        let url = mock_url(&mock, "master.m3u8");
        let proxy = PstreamProxy::new();
        let id = proxy.register(url, Vec::new()).expect("entry");
        let hint = proxy
            .peek_format(
                PeekTarget::Proxy(&id),
                ProbeKind::Hls,
                Duration::from_millis(50),
            )
            .await;
        assert_eq!(hint.container.as_deref(), Some("hls"));
        assert_eq!(hint.confidence, crate::player::FormatConfidence::Declared);
        assert!(hint.video_codec.is_none());
    }

    #[tokio::test]
    async fn probe_outcome_carries_the_hls_codecs() {
        use crate::jellyfin::mock::{MockJellyfin, Reply};

        let mock = MockJellyfin::start(|_| {
            Reply::bytes_with_headers(
                200,
                "application/vnd.apple.mpegurl",
                b"#EXTM3U\n#EXT-X-STREAM-INF:CODECS=\"avc1.64001f,mp4a.40.2\"\n720.m3u8\n".to_vec(),
                vec![],
            )
        });
        let url = mock_url(&mock, "master.m3u8");
        let proxy = PstreamProxy::new();
        let outcome = proxy
            .probe(&url, &[], false, ProbeKind::Hls, Duration::from_secs(2))
            .await;
        assert!(outcome.is_alive());
        assert_eq!(outcome.format.container.as_deref(), Some("hls"));
        assert_eq!(outcome.format.video_codec.as_deref(), Some("h264"));
        assert_eq!(outcome.format.audio_codec.as_deref(), Some("aac"));
    }
}
