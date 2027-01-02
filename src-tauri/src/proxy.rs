use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::header::{
    ACCEPT, ACCEPT_ENCODING, ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS,
    ACCESS_CONTROL_ALLOW_ORIGIN, ACCESS_CONTROL_EXPOSE_HEADERS, ACCESS_CONTROL_MAX_AGE,
    AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, HOST, IF_RANGE, RANGE,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::Router;
use futures_util::StreamExt;
use reqwest::Url;
use tokio::sync::{oneshot, OwnedSemaphorePermit, Semaphore};

use crate::error::{AppError, AppResult};
use crate::jellyfin::client::ClientIdentity;
use crate::plex::client::CLIENT_ID as PLEX_CLIENT_ID;
use crate::plex::client::{
    plex_image_path_allowed, plex_media_path_allowed, plex_subtitle_path_allowed,
    safe_burn_in_stream_id, safe_rating_key, safe_transcode_session,
    TOKEN_HEADER as PLEX_TOKEN_HEADER,
};

const MAX_CONCURRENT_REQUESTS: usize = 8;
const MAX_CONCURRENT_IMAGES: usize = 8;
const MAX_IMAGE_WAIT: Duration = Duration::from_secs(15);
const MAX_IMAGE_BYTES: u64 = 32 * 1024 * 1024;
/// A runaway guard for a streamed body, not a media limit. A film over the
/// proxy can be many gigabytes, and a video element often asks for the whole
/// remaining file in its first Range request. The body is streamed with
/// backpressure, so the cap only stops an upstream that never ends.
const MAX_STREAM_BYTES: u64 = 128 * 1024 * 1024 * 1024;
const MAX_PLAYLIST_BYTES: u64 = 4 * 1024 * 1024;
const MAX_SUBTITLE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_REDIRECTS: usize = 3;
const TOKEN_BYTES: usize = 32;

const PLEX_TRANSCODE_START: &str = "video/:/transcode/universal/start.m3u8";
const PLEX_TRANSCODE_START_SHORT: &str = "video/:/transcode/universal/start";
const PLEX_TRANSCODE_STOP: &str = "video/:/transcode/universal/stop";
const PLEX_TRANSCODE_SESSION: &str = "video/:/transcode/universal/session/";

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

const JELLYFIN_PREFIXES: &[&str] = &["Items/", "Videos/", "Audio/"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlexTranscodeKind {
    Start,
    Child,
    Stop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JellyfinTranscodeKind {
    Master,
    Child,
}

/// One shared shape for the two server transcode paths. Plex calls its start
/// `Start`; Jellyfin calls it `Master`, and only Plex has a proxy stop path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TranscodeKind {
    Start,
    Child,
    Stop,
}

impl From<PlexTranscodeKind> for TranscodeKind {
    fn from(kind: PlexTranscodeKind) -> Self {
        match kind {
            PlexTranscodeKind::Start => Self::Start,
            PlexTranscodeKind::Child => Self::Child,
            PlexTranscodeKind::Stop => Self::Stop,
        }
    }
}

impl From<JellyfinTranscodeKind> for TranscodeKind {
    fn from(kind: JellyfinTranscodeKind) -> Self {
        match kind {
            JellyfinTranscodeKind::Master => Self::Start,
            JellyfinTranscodeKind::Child => Self::Child,
        }
    }
}

#[derive(Debug, Clone)]
struct JellyfinTranscode {
    /// The default session for child URLs that omit one. Quality switches add
    /// their own session ids here so a new playlist can load before the old
    /// transcode is stopped.
    session: String,
    sessions: HashSet<String>,
    item_id: String,
}

impl JellyfinTranscode {
    fn has_session(&self, session: &str) -> bool {
        self.sessions.contains(session)
    }
}

#[derive(Clone, Copy)]
enum PlaylistScope<'a> {
    Plex(&'a str),
    Jellyfin {
        session: &'a str,
        item_id: &'a str,
        device_id: &'a str,
    },
}

impl PlaylistScope<'_> {
    fn target_allowed(self, path: &str, query: Option<&str>) -> bool {
        match self {
            Self::Plex(session) => {
                plex_transcode_kind(path, query, Some(session)) == Some(PlexTranscodeKind::Child)
            }
            Self::Jellyfin {
                session,
                item_id,
                device_id,
            } => jellyfin_transcode_kind(path, query, session, item_id, device_id).is_some(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyAuth {
    Jellyfin,
    Plex,
}

impl ProxyAuth {
    pub fn from_kind(kind: &str) -> AppResult<Self> {
        match kind {
            "jellyfin" => Ok(Self::Jellyfin),
            "plex" => Ok(Self::Plex),
            _ => Err(AppError::media_playback_proxy(
                "That media server kind has no proxy.",
            )),
        }
    }

    fn path_allowed(self, path: &str) -> bool {
        match self {
            Self::Jellyfin => jellyfin_path_allowed(path),
            Self::Plex => {
                plex_image_path_allowed(path)
                    || plex_media_path_allowed(path)
                    || plex_subtitle_path_allowed(path)
            }
        }
    }

    fn is_image(self, path: &str) -> bool {
        match self {
            Self::Jellyfin => {
                let lower = path.to_ascii_lowercase();
                lower.starts_with("items/") && lower.contains("/images/")
            }
            Self::Plex => plex_image_path_allowed(path),
        }
    }
}

pub(crate) struct ProxyState {
    token: String,
    path_token: String,
    auth: ProxyAuth,
    identity: ClientIdentity,
    /// The Jellyfin `Authorization` value, built and checked once when the
    /// session starts. `None` for Plex, which sends its own header.
    authorization: Option<String>,
    base: Url,
    port: u16,
    client: reqwest::Client,
    permits: Arc<Semaphore>,
    image_permits: Arc<Semaphore>,
    transcode: Mutex<Option<String>>,
    jellyfin_transcode: Mutex<Option<JellyfinTranscode>>,
}

impl ProxyState {
    fn public_base(&self) -> String {
        format!("http://127.0.0.1:{}/{}", self.port, self.path_token)
    }

    fn transcode_session(&self) -> Option<String> {
        self.transcode.lock().ok().and_then(|value| value.clone())
    }

    fn set_transcode_session(&self, session: Option<String>) {
        if let Ok(mut value) = self.transcode.lock() {
            *value = session;
        }
    }

    fn jellyfin_transcode(&self) -> Option<JellyfinTranscode> {
        self.jellyfin_transcode
            .lock()
            .ok()
            .and_then(|value| value.clone())
    }

    fn set_jellyfin_transcode(&self, scope: Option<JellyfinTranscode>) {
        if let Ok(mut value) = self.jellyfin_transcode.lock() {
            *value = scope;
        }
    }
}

impl std::fmt::Debug for ProxyState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProxyState")
            .field("host", &self.base.host_str())
            .field("token", &"[redacted]")
            .finish()
    }
}

struct ProxySession {
    server_id: String,
    token: String,
    auth: ProxyAuth,
    base_url: Url,
    public_base: String,
    state: Arc<ProxyState>,
    shutdown: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl std::fmt::Debug for ProxySession {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProxySession")
            .field("server_id", &self.server_id)
            .field("public_host", &self.base_url.host_str())
            .field("token", &"[redacted]")
            .finish()
    }
}

impl ProxySession {
    async fn start(
        base_url: Url,
        token: String,
        auth: ProxyAuth,
        identity: ClientIdentity,
        client: reqwest::Client,
    ) -> AppResult<Self> {
        let authorization = upstream_authorization(auth, &identity, &token)?;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|_| {
                AppError::media_playback_proxy("The local stream proxy could not start.")
            })?;
        let address: SocketAddr = listener.local_addr().map_err(|_| {
            AppError::media_playback_proxy("The local stream proxy has no address.")
        })?;
        let path_token = random_hex(TOKEN_BYTES)?;
        let state = Arc::new(ProxyState {
            token,
            path_token: path_token.clone(),
            auth,
            identity,
            authorization,
            base: base_url.clone(),
            port: address.port(),
            client,
            permits: Arc::new(Semaphore::new(MAX_CONCURRENT_REQUESTS)),
            image_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_IMAGES)),
            transcode: Mutex::new(None),
            jellyfin_transcode: Mutex::new(None),
        });
        let app = Router::new()
            .fallback(any(handle_proxy))
            .with_state(Arc::clone(&state));
        let (shutdown, signal) = oneshot::channel();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = signal.await;
                })
                .await;
        });

        Ok(Self {
            server_id: String::new(),
            token: String::new(),
            auth,
            public_base: state.public_base(),
            base_url,
            state,
            shutdown: Some(shutdown),
            task: Some(task),
        })
    }

    /// Register the same forwarding state without binding a listener. The
    /// self-hosted server uses this mode: the session is reachable only
    /// through the authenticated main-server route, never through a
    /// loopback port that bypasses the front proxy proof. The public base
    /// is the same-origin route prefix for this server.
    fn start_same_origin(
        base_url: Url,
        token: String,
        auth: ProxyAuth,
        identity: ClientIdentity,
        client: reqwest::Client,
        server_id: &str,
    ) -> AppResult<Self> {
        let authorization = upstream_authorization(auth, &identity, &token)?;
        let state = Arc::new(ProxyState {
            token,
            path_token: random_hex(TOKEN_BYTES)?,
            auth,
            identity,
            authorization,
            base: base_url.clone(),
            port: 0,
            client,
            permits: Arc::new(Semaphore::new(MAX_CONCURRENT_REQUESTS)),
            image_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_IMAGES)),
            transcode: Mutex::new(None),
            jellyfin_transcode: Mutex::new(None),
        });
        Ok(Self {
            server_id: server_id.to_string(),
            token: String::new(),
            auth,
            public_base: same_origin_base(server_id),
            base_url,
            state,
            shutdown: None,
            task: None,
        })
    }

    fn public_base(&self) -> &str {
        &self.public_base
    }

    fn set_transcode(&self, session: Option<String>) {
        self.state.set_transcode_session(session);
    }

    fn set_jellyfin_transcode(&self, scope: Option<JellyfinTranscode>) {
        self.state.set_jellyfin_transcode(scope);
    }

    fn shutdown(&mut self) {
        if let Some(signal) = self.shutdown.take() {
            let _ = signal.send(());
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl Drop for ProxySession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// The same-origin route prefix for one media server on the main server.
fn same_origin_base(server_id: &str) -> String {
    format!("/media/{server_id}")
}

fn media_client(base: &Url) -> AppResult<reqwest::Client> {
    crate::outbound::media_server(base)?
        .user_agent(format!("Marquee/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .pool_max_idle_per_host(0)
        .build()
        .map_err(|_| AppError::media_playback_proxy("The stream proxy could not start."))
}

/// One proxy session registry per media server. In loopback mode (the
/// desktop default) each session binds 127.0.0.1 on an ephemeral port with
/// a random path token and forwards only GET and HEAD media paths to that
/// server's exact origin. In same-origin mode (the self-hosted server) no
/// listener is bound: sessions hold only forwarding state, and the public
/// base is the authenticated `/media/{server_id}` route prefix.
pub struct ProxyManager {
    sessions: Mutex<HashMap<String, ProxySession>>,
    loopback_enabled: bool,
}

impl Default for ProxyManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ProxyManager {
    pub fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            loopback_enabled: true,
        }
    }

    /// Same-origin registry for the self-hosted server. No session binds a
    /// listener, so there is no loopback entry point beside the
    /// authenticated main-server routes.
    pub fn same_origin() -> Self {
        let mut manager = Self::new();
        manager.loopback_enabled = false;
        manager
    }

    pub fn loopback_enabled(&self) -> bool {
        self.loopback_enabled
    }

    /// Return this server's proxy base, starting a session if needed. In
    /// loopback mode the base carries only the one-time proxy path token; in
    /// same-origin mode it is the `/media/{server_id}` route prefix. Neither
    /// form carries the media server access token.
    pub async fn ensure(
        &self,
        server_id: &str,
        base_url: &str,
        token: &str,
        kind: &str,
        identity: &ClientIdentity,
    ) -> AppResult<String> {
        let auth = ProxyAuth::from_kind(kind)?;
        {
            let sessions = self
                .sessions
                .lock()
                .map_err(|_| AppError::media_playback_proxy("The stream proxy is unavailable."))?;
            if let Some(session) = sessions.get(server_id) {
                if session.token == token && session.auth == auth {
                    return Ok(session.public_base().to_string());
                }
            }
        }

        let base = Url::parse(base_url).map_err(|_| {
            AppError::media_playback_proxy("The media server address is not valid.")
        })?;
        let mut session = if self.loopback_enabled {
            let mut session = ProxySession::start(
                base.clone(),
                token.to_string(),
                auth,
                identity.clone(),
                media_client(&base)?,
            )
            .await?;
            session.server_id = server_id.to_string();
            session
        } else {
            ProxySession::start_same_origin(
                base.clone(),
                token.to_string(),
                auth,
                identity.clone(),
                media_client(&base)?,
                server_id,
            )?
        };
        session.token = token.to_string();
        let public_base = session.public_base().to_string();

        let mut sessions = self
            .sessions
            .lock()
            .map_err(|_| AppError::media_playback_proxy("The stream proxy is unavailable."))?;
        if let Some(existing) = sessions.get(server_id) {
            if existing.token == token && existing.auth == auth {
                return Ok(existing.public_base().to_string());
            }
        }
        sessions.insert(server_id.to_string(), session);
        Ok(public_base)
    }

    /// Scope the Plex transcode paths on this server's proxy to one session.
    /// Registering a new session replaces the old one.
    pub fn register_plex_transcode(&self, server_id: &str, session_id: &str) -> AppResult<()> {
        if !safe_transcode_session(session_id) {
            return Err(AppError::media_playback_proxy(
                "The Plex transcode session id is not valid.",
            ));
        }
        let sessions = self
            .sessions
            .lock()
            .map_err(|_| AppError::media_playback_proxy("The stream proxy is unavailable."))?;
        let session = sessions.get(server_id).ok_or_else(|| {
            AppError::media_playback_proxy("The Plex transcode proxy is not ready.")
        })?;
        if session.auth != ProxyAuth::Plex {
            return Err(AppError::media_playback_proxy(
                "Only a Plex server has a transcode proxy.",
            ));
        }
        session.set_transcode(Some(session_id.to_string()));
        Ok(())
    }

    pub fn clear_plex_transcode(&self, server_id: &str) {
        if let Ok(sessions) = self.sessions.lock() {
            if let Some(session) = sessions.get(server_id) {
                session.set_transcode(None);
            }
        }
    }

    /// Scope Jellyfin HLS paths to one server, item and set of quality sessions.
    /// Registering a new transcode replaces the old scope, so a stale session
    /// cannot serve a later playlist or segment. A switch can probe
    /// the next playlist before the current transcode is stopped.
    pub fn register_jellyfin_transcodes(
        &self,
        server_id: &str,
        session_ids: &[String],
        item_id: &str,
    ) -> AppResult<()> {
        let (first, _) = session_ids.split_first().ok_or_else(|| {
            AppError::media_playback_proxy("The Jellyfin transcode session id is not valid.")
        })?;
        if !safe_jellyfin_segment(first) || !safe_jellyfin_segment(item_id) {
            return Err(AppError::media_playback_proxy(
                "The Jellyfin transcode session id is not valid.",
            ));
        }
        if session_ids
            .iter()
            .any(|session| !safe_jellyfin_segment(session))
        {
            return Err(AppError::media_playback_proxy(
                "The Jellyfin transcode session id is not valid.",
            ));
        }
        let sessions = self
            .sessions
            .lock()
            .map_err(|_| AppError::media_playback_proxy("The stream proxy is unavailable."))?;
        let session = sessions.get(server_id).ok_or_else(|| {
            AppError::media_playback_proxy("The Jellyfin transcode proxy is not ready.")
        })?;
        if session.auth != ProxyAuth::Jellyfin {
            return Err(AppError::media_playback_proxy(
                "Only a Jellyfin server has a transcode proxy.",
            ));
        }
        session.set_jellyfin_transcode(Some(JellyfinTranscode {
            session: first.clone(),
            sessions: session_ids.iter().cloned().collect(),
            item_id: item_id.to_string(),
        }));
        Ok(())
    }

    /// Used by progress reporting so a Jellyfin session reports `Transcode`
    /// only while one of its HLS quality sessions is active. The WebView cannot
    /// set this flag. The proxy keeps every quality session the current plan
    /// registered: stopping the server job does not revoke the local URL,
    /// because selecting that quality again legitimately starts a new job under
    /// the same id. A new plan replaces the whole scope, so a stale id cannot
    /// outlive its plan.
    pub fn jellyfin_transcode_has_session(&self, server_id: &str, session: &str) -> bool {
        let Ok(sessions) = self.sessions.lock() else {
            return false;
        };
        let Some(proxy_session) = sessions.get(server_id) else {
            return false;
        };
        proxy_session
            .state
            .jellyfin_transcode()
            .is_some_and(|scope| scope.has_session(session))
    }

    pub fn shutdown(&self, server_id: &str) {
        if let Ok(mut sessions) = self.sessions.lock() {
            if let Some(mut session) = sessions.remove(server_id) {
                session.shutdown();
            }
        }
    }

    pub fn shutdown_all(&self) {
        if let Ok(mut sessions) = self.sessions.lock() {
            sessions.clear();
        }
    }

    /// The forwarding state for one registered server. The same-origin
    /// route handler calls this only after the scoped server lookup has
    /// shown that the request subject's tenant owns the server; this
    /// lookup never decides ownership by itself.
    pub(crate) fn state_for(&self, server_id: &str) -> Option<Arc<ProxyState>> {
        let sessions = self.sessions.lock().ok()?;
        sessions
            .get(server_id)
            .map(|session| Arc::clone(&session.state))
    }

    /// Ensure a session and return its public base with its forwarding
    /// state, for the authenticated same-origin route.
    pub(crate) async fn ensure_state(
        &self,
        server_id: &str,
        base_url: &str,
        token: &str,
        kind: &str,
        identity: &ClientIdentity,
    ) -> AppResult<(String, Arc<ProxyState>)> {
        let base = self
            .ensure(server_id, base_url, token, kind, identity)
            .await?;
        let state = self
            .state_for(server_id)
            .ok_or_else(|| AppError::media_playback_proxy("The stream proxy is unavailable."))?;
        Ok((base, state))
    }
}

async fn handle_proxy(State(state): State<Arc<ProxyState>>, request: Request) -> Response {
    if !host_allowed(request.headers(), state.port) {
        return plain(StatusCode::FORBIDDEN, "Invalid proxy host.");
    }
    if request.method() == Method::OPTIONS {
        return cors_preflight();
    }
    if request.method() != Method::GET && request.method() != Method::HEAD {
        return plain(
            StatusCode::METHOD_NOT_ALLOWED,
            "Only GET and HEAD are proxied.",
        );
    }
    let Some(rest) = request_path(request.uri().path(), &state).map(str::to_string) else {
        return plain(StatusCode::NOT_FOUND, "No proxy session matches this path.");
    };
    let public_base = state.public_base();
    forward_media_request(state, request, &rest, &public_base).await
}

/// Forward one GET or HEAD media request through a registered session. This
/// is the shared core behind the loopback listener above and the
/// authenticated same-origin route in the server: token query refusal, path
/// allowlists, active transcode scope checks, upstream token injection,
/// same-origin redirect confinement, concurrency permits and body caps all
/// live here and run identically for both entry points. The caller picks
/// `proxy_base`: the loopback base for the desktop listener, or the
/// same-origin `/media/{server_id}` base for the server route. Playlist
/// rewrites use that base, so rewritten child URLs never carry a credential
/// and never leave the chosen origin.
pub(crate) async fn forward_media_request(
    state: Arc<ProxyState>,
    request: Request,
    rest: &str,
    proxy_base: &str,
) -> Response {
    if request.method() != Method::GET && request.method() != Method::HEAD {
        return plain(
            StatusCode::METHOD_NOT_ALLOWED,
            "Only GET and HEAD are proxied.",
        );
    }
    let query = request.uri().query();
    if query_has_token(query) {
        return plain(
            StatusCode::BAD_REQUEST,
            "The proxy does not accept a token query.",
        );
    }
    let active = if state.auth == ProxyAuth::Plex {
        state.transcode_session()
    } else {
        None
    };
    let jellyfin = if state.auth == ProxyAuth::Jellyfin {
        state.jellyfin_transcode()
    } else {
        None
    };
    if state.auth == ProxyAuth::Jellyfin {
        if let Some(scope) = jellyfin.as_ref() {
            let prefix = format!("Videos/{}/", scope.item_id);
            if rest.starts_with("Videos/") && !rest.starts_with(&prefix) {
                return plain(StatusCode::BAD_REQUEST, "That Jellyfin item is not active.");
            }
        }
        if let Some(session) = query_param(query, "PlaySessionId") {
            if jellyfin
                .as_ref()
                .is_none_or(|scope| !scope.has_session(&session))
            {
                return plain(
                    StatusCode::BAD_REQUEST,
                    "That Jellyfin transcode session is not active.",
                );
            }
        }
        if let Some(device) = query_param(query, "DeviceId") {
            if device != state.identity.device_id() {
                return plain(
                    StatusCode::BAD_REQUEST,
                    "That Jellyfin device is not active.",
                );
            }
        }
    }
    let jellyfin_request_session = query_param(query, "PlaySessionId")
        .or_else(|| jellyfin.as_ref().map(|scope| scope.session.clone()));
    let scope = match state.auth {
        ProxyAuth::Plex => active.as_deref().map(PlaylistScope::Plex),
        ProxyAuth::Jellyfin => jellyfin.as_ref().and_then(|scope| {
            jellyfin_request_session
                .as_deref()
                .map(|session| PlaylistScope::Jellyfin {
                    session,
                    item_id: &scope.item_id,
                    device_id: state.identity.device_id(),
                })
        }),
    };
    let transcode_kind = match scope {
        Some(PlaylistScope::Plex(session)) => {
            plex_transcode_kind(rest, query, Some(session)).map(TranscodeKind::from)
        }
        Some(PlaylistScope::Jellyfin {
            session,
            item_id,
            device_id,
        }) => jellyfin_transcode_kind(rest, query, session, item_id, device_id)
            .map(TranscodeKind::from),
        None => None,
    };
    if !state.auth.path_allowed(rest) && transcode_kind.is_none() {
        return plain(StatusCode::BAD_REQUEST, "That path is not a media path.");
    }
    let Some(mut upstream) = build_upstream(&state.base, rest, query) else {
        return plain(
            StatusCode::BAD_REQUEST,
            "That path leaves the media server origin.",
        );
    };

    let permit = if state.auth.is_image(rest) {
        let queued = state.image_permits.clone().acquire_owned();
        tokio::time::timeout(MAX_IMAGE_WAIT, queued)
            .await
            .ok()
            .and_then(Result::ok)
    } else {
        state.permits.clone().try_acquire_owned().ok()
    };
    let Some(permit) = permit else {
        return plain(StatusCode::SERVICE_UNAVAILABLE, "The proxy is busy.");
    };

    let head = request.method() == Method::HEAD;
    for _ in 0..=MAX_REDIRECTS {
        let response =
            match send_upstream(&state, &upstream, request.headers(), head, transcode_kind).await {
                Ok(response) => response,
                Err(_) => return plain(StatusCode::BAD_GATEWAY, "The stream request failed."),
            };

        if response.status().is_redirection() {
            // Redirects are followed by hand, one hop at a time, and only to
            // the exact origin of the registered media server. The credential
            // header is re-attached by send_upstream for that same origin, so
            // no stored header can ever cross to another host: the only
            // headers forwarded from the browser request are Range and
            // If-Range, and they stay on this origin too.
            let Some(location) = response.headers().get(reqwest::header::LOCATION) else {
                return plain(
                    StatusCode::BAD_GATEWAY,
                    "The media server redirect had no target.",
                );
            };
            let Ok(location) = location.to_str() else {
                return plain(
                    StatusCode::BAD_GATEWAY,
                    "The media server redirect was invalid.",
                );
            };
            let Ok(next) = upstream.join(location) else {
                return plain(
                    StatusCode::BAD_GATEWAY,
                    "The media server redirect was invalid.",
                );
            };
            if !same_origin(&state.base, &next)
                || !relative_path_allowed(&state.base, &next, &state)
            {
                return plain(
                    StatusCode::BAD_GATEWAY,
                    "The media server redirect left the server origin.",
                );
            }
            upstream = next;
            continue;
        }

        if transcode_kind == Some(TranscodeKind::Stop) && response.status().is_success() {
            state.set_transcode_session(None);
        }

        if state.auth == ProxyAuth::Plex
            && plex_subtitle_path_allowed(rest)
            && response.status().is_success()
        {
            return forward_subtitle(response, head, permit).await;
        }

        let playlist = transcode_kind.is_some() && response_is_playlist(&response, rest);
        if playlist && response.status().is_success() {
            let Some(scope) = scope else {
                return plain(StatusCode::BAD_GATEWAY, "The transcode session is gone.");
            };
            return forward_playlist(response, head, permit, proxy_base, &state, scope).await;
        }
        return forward_response(response, head, permit).await;
    }

    plain(
        StatusCode::BAD_GATEWAY,
        "The media server redirected too many times.",
    )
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
    headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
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

fn host_allowed(headers: &HeaderMap, port: u16) -> bool {
    headers
        .get(HOST)
        .and_then(|value| value.to_str().ok())
        .map(|value| value == format!("127.0.0.1:{port}") || value == format!("localhost:{port}"))
        .unwrap_or(false)
}

fn request_path<'a>(path: &'a str, state: &ProxyState) -> Option<&'a str> {
    let path = path.strip_prefix('/')?;
    let (token, rest) = path.split_once('/')?;
    if !constant_time_eq(token.as_bytes(), state.path_token.as_bytes()) {
        return None;
    }
    if rest.is_empty() || rest.starts_with('/') {
        return None;
    }
    Some(rest)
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

fn jellyfin_path_allowed(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    if path.contains('\\')
        || lower.contains("%2e")
        || lower.contains("%2f")
        || lower.contains("%5c")
        || path
            .split('/')
            .any(|segment| segment == ".." || segment == ".")
    {
        return false;
    }
    JELLYFIN_PREFIXES
        .iter()
        .any(|prefix| path.starts_with(prefix))
}

fn query_param(query: Option<&str>, name: &str) -> Option<String> {
    let query = query?;
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

/// Token query names refused on every proxy request. The only way to send a
/// media-server token upstream is the registered header in `send_upstream`.
const TOKEN_QUERY_NAMES: &[&str] = &[
    "x-plex-token",
    "x-emby-token",
    "api_key",
    "token",
    "access_token",
];

pub(crate) fn query_has_token(query: Option<&str>) -> bool {
    let Some(query) = query else {
        return false;
    };
    url::form_urlencoded::parse(query.as_bytes())
        .any(|(name, _)| TOKEN_QUERY_NAMES.contains(&name.to_ascii_lowercase().as_str()))
}

fn safe_jellyfin_segment(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// Jellyfin HLS paths live under `Videos/{itemId}/`. The master playlist needs
/// the full start query; child playlists and segments only need a safe tail and
/// a matching session when one is named.
fn jellyfin_transcode_kind(
    path: &str,
    query: Option<&str>,
    session: &str,
    item_id: &str,
    device_id: &str,
) -> Option<JellyfinTranscodeKind> {
    let rest = path.trim_start_matches('/');
    let prefix = format!("Videos/{item_id}/");
    let tail = rest.strip_prefix(&prefix)?;
    // handle_proxy refuses a token query before this point. A playlist can
    // still carry one upstream; clean_transcode_query strips it after this
    // scope check, so it never reaches the server or the player.
    if let Some(found) = query_param(query, "PlaySessionId") {
        if found != session {
            return None;
        }
    }
    if let Some(found) = query_param(query, "DeviceId") {
        if found != device_id {
            return None;
        }
    }
    if tail == "master.m3u8" {
        for (name, expected) in [
            ("MediaSourceId", ""),
            ("DeviceId", device_id),
            ("PlaySessionId", session),
            ("Container", "ts"),
            ("VideoCodec", "h264"),
            ("AudioCodec", "aac"),
        ] {
            let value = query_param(query, name)?;
            if name == "MediaSourceId" {
                if !safe_jellyfin_segment(&value) {
                    return None;
                }
            } else if value != expected {
                return None;
            }
        }
        return Some(JellyfinTranscodeKind::Master);
    }
    if !safe_transcode_tail(tail) {
        return None;
    }
    Some(JellyfinTranscodeKind::Child)
}

fn transcode_start_query_allowed(query: Option<&str>) -> bool {
    let Some(path) = query_param(query, "path") else {
        return false;
    };
    let Some(key) = path.strip_prefix("/library/metadata/") else {
        return false;
    };
    if !safe_rating_key(key) {
        return false;
    }
    for (name, expected) in [
        ("protocol", "hls"),
        ("directPlay", "0"),
        ("directStream", "1"),
    ] {
        if query_param(query, name).is_some_and(|value| value != expected) {
            return false;
        }
    }
    for name in ["mediaIndex", "partIndex"] {
        if let Some(value) = query_param(query, name) {
            if value.is_empty()
                || value.len() > 3
                || !value.bytes().all(|byte| byte.is_ascii_digit())
            {
                return false;
            }
        }
    }
    if query_param(query, "subtitles").is_some_and(|value| value != "burn" && value != "none") {
        return false;
    }
    let burn = query_param(query, "subtitles").as_deref() == Some("burn");
    if let Some(value) = query_param(query, "subtitleStreamID") {
        if !burn || !safe_burn_in_stream_id(&value) {
            return false;
        }
    }
    true
}

fn safe_transcode_tail(tail: &str) -> bool {
    if tail.is_empty()
        || tail.len() > 512
        || tail.contains('\\')
        || tail.contains('?')
        || tail.contains('#')
    {
        return false;
    }
    let lower = tail.to_ascii_lowercase();
    if lower.contains("%2e")
        || lower.contains("%2f")
        || lower.contains("%5c")
        || lower.contains("%00")
    {
        return false;
    }
    let segments: Vec<&str> = tail.split('/').collect();
    if segments.len() > 8 {
        return false;
    }
    for segment in &segments {
        if segment.is_empty()
            || *segment == "."
            || *segment == ".."
            || segment.len() > 128
            || !segment.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.' | '~')
            })
        {
            return false;
        }
    }
    let Some(last) = segments.last() else {
        return false;
    };
    let Some((_, extension)) = last.rsplit_once('.') else {
        return false;
    };
    matches!(
        extension.to_ascii_lowercase().as_str(),
        "m3u8" | "ts" | "m4s" | "mp4" | "vtt"
    )
}

fn plex_transcode_kind(
    path: &str,
    query: Option<&str>,
    active: Option<&str>,
) -> Option<PlexTranscodeKind> {
    let active = active?;
    let path = path.trim_start_matches('/');
    if path == PLEX_TRANSCODE_START || path == PLEX_TRANSCODE_START_SHORT {
        if query_param(query, "session").as_deref() != Some(active) {
            return None;
        }
        if !transcode_start_query_allowed(query) {
            return None;
        }
        return Some(PlexTranscodeKind::Start);
    }
    if path == PLEX_TRANSCODE_STOP {
        if query_param(query, "session").as_deref() != Some(active) {
            return None;
        }
        return Some(PlexTranscodeKind::Stop);
    }
    let tail = path.strip_prefix(PLEX_TRANSCODE_SESSION)?;
    let (session, rest) = tail.split_once('/')?;
    if session != active || !safe_transcode_tail(rest) {
        return None;
    }
    if query_param(query, "session").is_some_and(|requested| requested != session) {
        return None;
    }
    Some(PlexTranscodeKind::Child)
}

fn build_upstream(base: &Url, rest: &str, query: Option<&str>) -> Option<Url> {
    if rest.is_empty()
        || rest.contains('?')
        || rest.contains('#')
        || rest.contains('\\')
        || rest.chars().any(|character| character.is_control())
    {
        return None;
    }
    let lower = rest.to_ascii_lowercase();
    if lower.contains("%2e")
        || lower.contains("%2f")
        || lower.contains("%5c")
        || lower.contains("%00")
    {
        return None;
    }
    if rest
        .split('/')
        .any(|segment| segment == ".." || segment == ".")
    {
        return None;
    }
    let prefix = base.path().trim_end_matches('/');
    let mut url = base.clone();
    url.set_path(&format!("{prefix}/{}", rest.trim_start_matches('/')));
    url.set_query(query);
    url.set_fragment(None);
    if !same_origin(base, &url) {
        return None;
    }
    if !url.path().starts_with(&format!("{prefix}/")) {
        return None;
    }
    Some(url)
}

fn same_origin(base: &Url, candidate: &Url) -> bool {
    base.scheme() == candidate.scheme()
        && base.host_str() == candidate.host_str()
        && base.port_or_known_default() == candidate.port_or_known_default()
}

fn relative_path<'a>(base: &Url, url: &'a Url) -> Option<&'a str> {
    let prefix = base.path().trim_end_matches('/');
    let path = url.path();
    if prefix.is_empty() {
        Some(path.trim_start_matches('/'))
    } else {
        let rest = path.strip_prefix(prefix)?;
        if !rest.starts_with('/') {
            return None;
        }
        Some(rest.trim_start_matches('/'))
    }
}

fn relative_path_allowed(base: &Url, url: &Url, state: &ProxyState) -> bool {
    let Some(relative) = relative_path(base, url) else {
        return false;
    };
    if state.auth.path_allowed(relative) {
        return true;
    }
    match state.auth {
        ProxyAuth::Plex => state.transcode_session().is_some_and(|session| {
            plex_transcode_kind(relative, url.query(), Some(&session)).is_some()
        }),
        ProxyAuth::Jellyfin => state.jellyfin_transcode().is_some_and(|scope| {
            jellyfin_transcode_kind(
                relative,
                url.query(),
                &scope.session,
                &scope.item_id,
                state.identity.device_id(),
            )
            .is_some()
        }),
    }
}

/// Build the Jellyfin header once, so a token the header cannot carry fails
/// when the session starts rather than on every stream request.
fn upstream_authorization(
    auth: ProxyAuth,
    identity: &ClientIdentity,
    token: &str,
) -> AppResult<Option<String>> {
    if auth == ProxyAuth::Jellyfin {
        return identity.authorization(Some(token)).map(Some);
    }
    Ok(None)
}

async fn send_upstream(
    state: &ProxyState,
    url: &Url,
    headers: &HeaderMap,
    head: bool,
    transcode: Option<TranscodeKind>,
) -> Result<reqwest::Response, reqwest::Error> {
    let method = if head { Method::HEAD } else { Method::GET };
    let mut request = state
        .client
        .request(method, url.clone())
        .header(ACCEPT_ENCODING, "identity");
    if let Some(value) = &state.authorization {
        request = request.header(AUTHORIZATION, value);
    }
    if state.auth == ProxyAuth::Plex {
        request = request
            .header(PLEX_TOKEN_HEADER, &state.token)
            .header(
                ACCEPT,
                "application/vnd.apple.mpegurl, application/x-mpegurl, */*",
            )
            .header("X-Plex-Client-Identifier", PLEX_CLIENT_ID)
            .header("X-Plex-Product", "Marquee")
            .header("X-Plex-Version", env!("CARGO_PKG_VERSION"))
            .header("X-Plex-Platform", "Windows");
        if let Some(session) = state.transcode_session() {
            request = request.header("X-Plex-Session-Identifier", session);
        }
    }
    // A transcode playlist is small text. A Range header on it would make Plex
    // return a fragment that cannot be rewritten safely. Segments keep Range.
    let playlist = matches!(transcode, Some(TranscodeKind::Start))
        || (matches!(transcode, Some(TranscodeKind::Child))
            && url.path().to_ascii_lowercase().ends_with(".m3u8"));
    if !playlist {
        if let Some(value) = headers.get(RANGE) {
            request = request.header(RANGE, value);
        }
        if let Some(value) = headers.get(IF_RANGE) {
            request = request.header(IF_RANGE, value);
        }
    }
    request.send().await
}

fn forwarded_headers(response: &reqwest::Response) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for name in FORWARDED_HEADERS.iter().copied() {
        if let Some(value) = response.headers().get(name) {
            if let Ok(name) = name.parse::<HeaderName>() {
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

fn response_is_playlist(response: &reqwest::Response, path: &str) -> bool {
    path.to_ascii_lowercase().ends_with(".m3u8")
        || response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.to_ascii_lowercase().contains("mpegurl"))
}

async fn forward_playlist(
    response: reqwest::Response,
    head: bool,
    permit: OwnedSemaphorePermit,
    proxy_base: &str,
    state: &ProxyState,
    scope: PlaylistScope<'_>,
) -> Response {
    let _permit = permit;
    let too_large = if matches!(scope, PlaylistScope::Plex(_)) {
        "The Plex transcode playlist is too large."
    } else {
        "The Jellyfin transcode playlist is too large."
    };
    let not_text = if matches!(scope, PlaylistScope::Plex(_)) {
        "The Plex transcode playlist is not text."
    } else {
        "The Jellyfin transcode playlist is not text."
    };
    let outside = if matches!(scope, PlaylistScope::Plex(_)) {
        "The Plex playlist pointed outside the transcode session."
    } else {
        "The Jellyfin playlist pointed outside the transcode session."
    };
    let status =
        StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut headers = forwarded_headers(&response);
    if response
        .content_length()
        .is_some_and(|length| length > MAX_PLAYLIST_BYTES)
    {
        return plain(StatusCode::BAD_GATEWAY, too_large);
    }
    if head {
        return build_response(status, headers, Body::empty());
    }
    let bytes = match response.bytes().await {
        Ok(bytes) => bytes,
        Err(_) => return plain(StatusCode::BAD_GATEWAY, "The stream request failed."),
    };
    if bytes.len() as u64 > MAX_PLAYLIST_BYTES {
        return plain(StatusCode::BAD_GATEWAY, too_large);
    }
    let text = match String::from_utf8(bytes.to_vec()) {
        Ok(text) => text,
        Err(_) => return plain(StatusCode::BAD_GATEWAY, not_text),
    };
    let rewritten = match rewrite_playlist(&text, proxy_base, &state.base, scope) {
        Ok(rewritten) => rewritten,
        Err(()) => return plain(StatusCode::BAD_GATEWAY, outside),
    };
    if let Ok(length) = HeaderValue::from_str(&rewritten.len().to_string()) {
        headers.insert(CONTENT_LENGTH, length);
    }
    if !headers.contains_key(CONTENT_TYPE) {
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/vnd.apple.mpegurl"),
        );
    }
    build_response(status, headers, Body::from(rewritten))
}

fn rewrite_playlist(
    body: &str,
    proxy_base: &str,
    server_base: &Url,
    scope: PlaylistScope<'_>,
) -> Result<String, ()> {
    let mut output = String::with_capacity(body.len() + 128);
    let mut wrote = false;
    for line in body.lines() {
        if wrote {
            output.push('\n');
        }
        output.push_str(&rewrite_playlist_line(
            line,
            proxy_base,
            server_base,
            scope,
        )?);
        wrote = true;
    }
    if body.ends_with('\n') && wrote {
        output.push('\n');
    }
    Ok(output)
}

fn rewrite_playlist_line(
    line: &str,
    proxy_base: &str,
    server_base: &Url,
    scope: PlaylistScope<'_>,
) -> Result<String, ()> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(line.to_string());
    }
    if trimmed.starts_with('#') {
        if !line.contains("URI=\"") {
            return Ok(line.to_string());
        }
        let mut output = String::with_capacity(line.len() + 64);
        let mut cursor = 0;
        while let Some(relative) = line[cursor..].find("URI=\"") {
            let start = cursor + relative + 5;
            let Some(end_relative) = line[start..].find('"') else {
                return Err(());
            };
            let end = start + end_relative;
            output.push_str(&line[cursor..start]);
            let rewritten =
                rewrite_playlist_url(&line[start..end], proxy_base, server_base, scope)?;
            output.push_str(&rewritten);
            cursor = end;
        }
        output.push_str(&line[cursor..]);
        return Ok(output);
    }
    rewrite_playlist_url(trimmed, proxy_base, server_base, scope)
}

fn rewrite_playlist_url(
    raw: &str,
    proxy_base: &str,
    server_base: &Url,
    scope: PlaylistScope<'_>,
) -> Result<String, ()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(raw.to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    if trimmed.starts_with('/') || lower.starts_with("http://") || lower.starts_with("https://") {
        let url = if trimmed.starts_with('/') {
            server_base.join(trimmed).map_err(|_| ())?
        } else {
            Url::parse(trimmed).map_err(|_| ())?
        };
        if !same_origin(server_base, &url) {
            return Err(());
        }
        let relative = relative_path(server_base, &url).ok_or(())?;
        if !scope.target_allowed(relative, url.query()) {
            return Err(());
        }
        let mut output = format!("{proxy_base}/{relative}");
        if let Some(query) = url.query() {
            let cleaned = clean_transcode_query(query);
            if !cleaned.is_empty() {
                output.push('?');
                output.push_str(&cleaned);
            }
        }
        return Ok(output);
    }
    if trimmed.contains("://")
        || lower.starts_with("data:")
        || lower.starts_with("skd:")
        || trimmed
            .split('/')
            .any(|segment| segment == ".." || segment == ".")
    {
        return Err(());
    }
    if let Some((scheme, _)) = trimmed.split_once(':') {
        if !scheme.is_empty()
            && scheme.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '+' | '-' | '.')
            })
        {
            return Err(());
        }
    }
    if trimmed.contains('#') {
        return Err(());
    }
    let (path, query) = match trimmed.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (trimmed, None),
    };
    let mut output = path.to_string();
    if let Some(query) = query {
        let cleaned = clean_transcode_query(query);
        if !cleaned.is_empty() {
            output.push('?');
            output.push_str(&cleaned);
        }
    }
    Ok(output)
}

fn clean_transcode_query(query: &str) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (name, value) in url::form_urlencoded::parse(query.as_bytes()) {
        if TOKEN_QUERY_NAMES.contains(&name.to_ascii_lowercase().as_str()) {
            continue;
        }
        serializer.append_pair(&name, &value);
    }
    serializer.finish()
}

async fn forward_subtitle(
    response: reqwest::Response,
    head: bool,
    permit: OwnedSemaphorePermit,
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
        return plain(StatusCode::BAD_GATEWAY, "The Plex subtitle is too large.");
    }
    if head {
        return build_response(status, headers, Body::empty());
    }
    let bytes = match response.bytes().await {
        Ok(bytes) => bytes,
        Err(_) => return plain(StatusCode::BAD_GATEWAY, "The subtitle request failed."),
    };
    if bytes.len() as u64 > MAX_SUBTITLE_BYTES {
        return plain(StatusCode::BAD_GATEWAY, "The Plex subtitle is too large.");
    }
    let text = match String::from_utf8(bytes.to_vec()) {
        Ok(text) => text,
        Err(_) => return plain(StatusCode::BAD_GATEWAY, "The Plex subtitle is not text."),
    };
    let Some(vtt) = srt_to_vtt(&text) else {
        return plain(
            StatusCode::BAD_GATEWAY,
            "The Plex subtitle is not WebVTT or SRT.",
        );
    };
    if let Ok(length) = HeaderValue::from_str(&vtt.len().to_string()) {
        headers.insert(CONTENT_LENGTH, length);
    }
    build_response(status, headers, Body::from(vtt))
}

/// Plex serves text subtitles as SRT and does not convert them to WebVTT at the
/// stream endpoint. Convert the simple SRT cue shape here and pass WebVTT
/// through unchanged. A body with no cues is rejected instead of returning a
/// blank track.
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
        // Keep the cue above the player's control bar. SRT coordinates are
        // dropped; the two timestamps are the only portable settings.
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

async fn forward_response(
    response: reqwest::Response,
    head: bool,
    permit: OwnedSemaphorePermit,
) -> Response {
    let status =
        StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let headers = forwarded_headers(&response);
    let is_image = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().starts_with("image/"));
    let cap = if is_image {
        MAX_IMAGE_BYTES
    } else {
        MAX_STREAM_BYTES
    };
    if response.content_length().is_some_and(|length| length > cap) {
        return plain(
            StatusCode::BAD_GATEWAY,
            "The media server response is too large.",
        );
    }

    if head {
        return build_response(status, headers, Body::empty());
    }

    let stream = response.bytes_stream();
    let limited = futures_util::stream::try_unfold(
        (stream, cap, permit),
        |(mut stream, remaining, permit)| async move {
            match stream.next().await {
                None => Ok(None),
                Some(Err(_)) => Err(std::io::Error::other("upstream stream failed")),
                Some(Ok(bytes)) => {
                    if bytes.len() as u64 > remaining {
                        return Err(std::io::Error::other("upstream body exceeded the cap"));
                    }
                    let left = remaining - bytes.len() as u64;
                    Ok(Some((bytes, (stream, left, permit))))
                }
            }
        },
    );
    build_response(status, headers, Body::from_stream(limited))
}

fn build_response(status: StatusCode, headers: HeaderMap, body: Body) -> Response {
    let mut response = Response::new(body);
    *response.status_mut() = status;
    for (name, value) in headers.iter() {
        response.headers_mut().insert(name.clone(), value.clone());
    }
    response
}

pub fn random_hex(bytes: usize) -> AppResult<String> {
    random_hex_with(bytes, getrandom::getrandom)
}

/// Shared random token path. The fill seam exists so a test can prove that a
/// failed random source never yields a token, even when the buffer was partly
/// written. A failed OS random source must not fall back to a predictable
/// token.
fn random_hex_with<S>(
    bytes: usize,
    fill: impl FnOnce(&mut [u8]) -> Result<(), S>,
) -> AppResult<String> {
    let mut value = vec![0u8; bytes];
    fill(&mut value)
        .map_err(|_| AppError::internal("The operating system random source is unavailable."))?;
    let mut output = String::with_capacity(bytes * 2);
    for byte in value {
        use std::fmt::Write;
        let _ = write!(output, "{byte:02x}");
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jellyfin::client::TEST_DEVICE_ID;
    use crate::jellyfin::mock::{MockJellyfin, Reply};
    use axum::http::header::{ACCEPT_RANGES, CONTENT_RANGE, CONTENT_TYPE};

    async fn session(base: &Url) -> ProxySession {
        ProxySession::start(
            base.clone(),
            "tok-secret-123".to_string(),
            ProxyAuth::Jellyfin,
            ClientIdentity::for_test(),
            media_client(base).expect("client"),
        )
        .await
        .expect("proxy")
    }

    async fn plex_session(base: &Url) -> ProxySession {
        ProxySession::start(
            base.clone(),
            "plex-secret-456".to_string(),
            ProxyAuth::Plex,
            ClientIdentity::for_test(),
            media_client(base).expect("client"),
        )
        .await
        .expect("plex proxy")
    }

    fn client() -> reqwest::Client {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("client")
    }

    #[tokio::test]
    async fn same_origin_manager_registers_without_a_listener() {
        let manager = ProxyManager::same_origin();
        assert!(!manager.loopback_enabled());
        let base = manager
            .ensure(
                "jf_same_origin",
                "http://127.0.0.1:8096",
                "tok-secret-123",
                "jellyfin",
                &ClientIdentity::for_test(),
            )
            .await
            .expect("same origin session");
        assert_eq!(base, "/media/jf_same_origin");
        assert!(!base.contains("tok-secret-123"));
        assert!(manager.state_for("jf_same_origin").is_some());
        let again = manager
            .ensure(
                "jf_same_origin",
                "http://127.0.0.1:8096",
                "tok-secret-123",
                "jellyfin",
                &ClientIdentity::for_test(),
            )
            .await
            .expect("same origin session again");
        assert_eq!(again, base);
    }

    #[tokio::test]
    async fn posters_wait_for_their_turn_without_holding_up_playback() {
        let server = MockJellyfin::start(|_| Reply::bytes(200, "image/png", b"DATA".to_vec()));
        let proxy = session(server.base_url()).await;
        let forward = |path: &'static str| {
            let request = Request::new(Body::empty());
            forward_media_request(Arc::clone(&proxy.state), request, path, "")
        };
        let busy = proxy
            .state
            .image_permits
            .clone()
            .acquire_many_owned(MAX_CONCURRENT_IMAGES as u32)
            .await
            .expect("every image permit");

        let mut poster = Box::pin(forward("Items/movie-1/Images/Primary"));
        assert!(futures_util::poll!(&mut poster).is_pending());
        assert_eq!(
            proxy.state.permits.available_permits(),
            MAX_CONCURRENT_REQUESTS
        );
        assert_eq!(forward("Videos/movie-1/stream").await.status(), 200);

        drop(busy);
        assert_eq!(poster.await.status(), 200);
    }

    #[tokio::test(start_paused = true)]
    async fn image_wait_timeout_answers_busy_without_holding_playback_permits() {
        let server = MockJellyfin::start(|_| Reply::bytes(200, "image/png", b"DATA".to_vec()));
        let proxy = session(server.base_url()).await;
        let busy = proxy
            .state
            .image_permits
            .clone()
            .acquire_many_owned(MAX_CONCURRENT_IMAGES as u32)
            .await
            .expect("every image permit");
        let request = Request::new(Body::empty());
        let mut poster = Box::pin(forward_media_request(
            Arc::clone(&proxy.state),
            request,
            "Items/movie-1/images/Primary",
            "",
        ));
        assert!(
            futures_util::poll!(&mut poster).is_pending(),
            "a mixed-case image request should wait for an image permit"
        );
        assert_eq!(
            proxy.state.permits.available_permits(),
            MAX_CONCURRENT_REQUESTS,
            "an image waiting for its pool must not hold a playback permit"
        );

        tokio::time::advance(MAX_IMAGE_WAIT + Duration::from_millis(1)).await;
        let response = match futures_util::poll!(&mut poster) {
            std::task::Poll::Ready(response) => response,
            std::task::Poll::Pending => panic!("image wait did not time out"),
        };
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("busy body");
        assert_eq!(body.as_ref(), b"The proxy is busy.");
        assert!(server.requests().is_empty());
        drop(busy);
    }

    #[tokio::test(start_paused = true)]
    async fn non_image_request_fails_immediately_when_the_media_pool_is_full() {
        let server = MockJellyfin::start(|_| Reply::bytes(200, "video/mp4", b"VIDEO".to_vec()));
        let proxy = session(server.base_url()).await;
        let busy = proxy
            .state
            .permits
            .clone()
            .acquire_many_owned(MAX_CONCURRENT_REQUESTS as u32)
            .await
            .expect("every non-image permit");
        assert_eq!(
            proxy.state.image_permits.available_permits(),
            MAX_CONCURRENT_IMAGES
        );
        let request = Request::new(Body::empty());
        let mut video = Box::pin(forward_media_request(
            Arc::clone(&proxy.state),
            request,
            "Videos/movie-1/stream.mp4",
            "",
        ));
        let response = match futures_util::poll!(&mut video) {
            std::task::Poll::Ready(response) => response,
            std::task::Poll::Pending => {
                panic!("a video request must not wait when the media pool is full")
            }
        };
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("busy body");
        assert_eq!(body.as_ref(), b"The proxy is busy.");
        assert!(server.requests().is_empty());
        drop(busy);
    }

    #[test]
    fn image_classification_matches_only_artwork() {
        assert!(ProxyAuth::Plex.is_image("library/metadata/123/thumb"));
        assert!(ProxyAuth::Plex.is_image("library/metadata/123/art/1700000000"));
        assert!(!ProxyAuth::Plex.is_image("library/parts/456/1700000000/film.mp4"));
        assert!(!ProxyAuth::Plex.is_image("library/streams/5"));
        assert!(!ProxyAuth::Plex.is_image("video/:/transcode/universal/start.m3u8"));

        assert!(ProxyAuth::Jellyfin.is_image("Items/movie-1/Images/Primary"));
        assert!(ProxyAuth::Jellyfin.is_image("Items/movie-1/images/Primary"));
        assert!(!ProxyAuth::Jellyfin.is_image("Items/movie-1/PlaybackInfo"));
        assert!(!ProxyAuth::Jellyfin.is_image("Videos/movie-1/stream.mp4"));
        assert!(!ProxyAuth::Jellyfin.is_image("Audio/track-1/stream.mp3"));
    }

    #[tokio::test]
    async fn forwards_get_with_the_token_header_and_content_type() {
        let server = MockJellyfin::start(|request| {
            if request.path == "/jellyfin/Items/movie-1/Images/Primary?maxHeight=450" {
                Reply::bytes(200, "image/png", b"PNGDATA".to_vec())
            } else {
                Reply::status(404)
            }
        });
        let mut base = server.base_url().clone();
        base.set_path("/jellyfin");
        let proxy = session(&base).await;
        let url = format!(
            "{}/Items/movie-1/Images/Primary?maxHeight=450",
            proxy.public_base()
        );

        let response = client().get(url).send().await.expect("proxy response");
        assert_eq!(response.status(), 200);
        assert_eq!(
            response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("image/png")
        );
        assert_eq!(response.bytes().await.expect("body").as_ref(), b"PNGDATA");

        let request = server.requests().pop().expect("upstream request");
        assert_eq!(request.jellyfin_token(), Some("tok-secret-123"));
        assert!(!proxy.public_base().contains("tok-secret-123"));
    }

    #[tokio::test]
    async fn forwards_range_and_preserves_206_headers() {
        let server = MockJellyfin::start(|request| {
            if request.headers.get("range").map(String::as_str) == Some("bytes=0-3") {
                Reply::bytes_with_headers(
                    206,
                    "video/mp4",
                    b"RIFF".to_vec(),
                    vec![
                        ("Content-Range".to_string(), "bytes 0-3/16".to_string()),
                        ("Accept-Ranges".to_string(), "bytes".to_string()),
                    ],
                )
            } else {
                Reply::status(416)
            }
        });
        let proxy = session(server.base_url()).await;
        let url = format!("{}/Videos/movie-1/stream.mp4", proxy.public_base());

        let response = client()
            .get(url)
            .header(RANGE, "bytes=0-3")
            .send()
            .await
            .expect("range response");
        assert_eq!(response.status(), 206);
        assert_eq!(
            response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|value| value.to_str().ok()),
            Some("bytes 0-3/16")
        );
        assert_eq!(
            response
                .headers()
                .get(ACCEPT_RANGES)
                .and_then(|value| value.to_str().ok()),
            Some("bytes")
        );
        assert_eq!(
            response.bytes().await.expect("range body").as_ref(),
            b"RIFF"
        );
    }

    #[tokio::test]
    async fn rejects_bad_tokens_methods_hosts_and_path_escapes() {
        let server = MockJellyfin::start(|_| Reply::status(200));
        let proxy = session(server.base_url()).await;
        let base = proxy.public_base();
        let client = client();
        let origin = base
            .rsplit_once('/')
            .map(|(origin, _)| origin)
            .unwrap_or(base);

        let wrong = client
            .get(format!("{origin}/deadbeef/Items/movie-1/Images/Primary"))
            .send()
            .await
            .expect("wrong token");
        assert_eq!(wrong.status(), 404);

        let post = client
            .post(format!("{base}/Videos/movie-1/stream.mp4"))
            .send()
            .await
            .expect("post");
        assert_eq!(post.status(), 405);

        let host = client
            .get(format!("{base}/Items/movie-1/Images/Primary"))
            .header(HOST, "evil.example")
            .send()
            .await
            .expect("host");
        assert_eq!(host.status(), 403);

        for path in ["../secret", "%2e%2e/secret", "System/Info", "Users/me"] {
            let response = client
                .get(format!("{base}/{path}"))
                .send()
                .await
                .expect("bad path");
            assert!(
                response.status() == 400 || response.status() == 404,
                "{path} returned {}",
                response.status()
            );
        }
        assert!(server.requests().is_empty());
    }

    #[tokio::test]
    async fn redirects_outside_the_server_origin_are_rejected() {
        let server = MockJellyfin::start(|_| {
            Reply::bytes_with_headers(
                302,
                "text/plain",
                Vec::new(),
                vec![(
                    "Location".to_string(),
                    "http://evil.example/steal".to_string(),
                )],
            )
        });
        let proxy = session(server.base_url()).await;
        let response = client()
            .get(format!(
                "{}/Items/movie-1/Images/Primary",
                proxy.public_base()
            ))
            .send()
            .await
            .expect("redirect");
        assert_eq!(response.status(), 502);
    }

    #[test]
    fn path_rules_allow_only_media_prefixes() {
        assert!(ProxyAuth::Jellyfin.path_allowed("Items/movie-1/Images/Primary"));
        assert!(ProxyAuth::Jellyfin.path_allowed("Videos/movie-1/stream.mp4"));
        assert!(ProxyAuth::Jellyfin.path_allowed("Audio/track-1/stream.mp3"));
        assert!(!ProxyAuth::Jellyfin.path_allowed("System/Info"));
        assert!(!ProxyAuth::Jellyfin.path_allowed("Users/user-1/Items"));
        assert!(!ProxyAuth::Jellyfin.path_allowed("Items/../System/Info"));
        assert!(!ProxyAuth::Jellyfin.path_allowed("Items/%2e%2e/System/Info"));
        assert!(!ProxyAuth::Jellyfin.path_allowed("library/metadata/123/thumb"));

        assert!(ProxyAuth::Plex.path_allowed("library/metadata/123/thumb"));
        assert!(ProxyAuth::Plex.path_allowed("library/metadata/123/art/1700000000"));
        assert!(ProxyAuth::Plex.path_allowed("library/parts/456/1700000000/film.mp4"));
        assert!(ProxyAuth::Plex.path_allowed("library/parts/456/film.webm"));
        assert!(ProxyAuth::Plex.path_allowed("library/streams/5"));
        assert!(!ProxyAuth::Plex.path_allowed("library/streams/5.vtt"));
        assert!(!ProxyAuth::Plex.path_allowed("library/streams/5/extra"));
        assert!(!ProxyAuth::Plex.path_allowed("library/streams/../5"));
        assert!(!ProxyAuth::Plex.path_allowed("library/metadata/123/children"));
        assert!(!ProxyAuth::Plex.path_allowed("library/sections/1/all"));
        assert!(!ProxyAuth::Plex.path_allowed("library/parts/456"));
        assert!(!ProxyAuth::Plex.path_allowed("library/parts/456/../film.mp4"));
        assert!(!ProxyAuth::Plex.path_allowed("Items/movie-1/Images/Primary"));
    }

    #[tokio::test]
    async fn plex_media_parts_forward_range_and_the_token_header() {
        let server = MockJellyfin::start(|request| {
            if request.path == "/library/parts/456/1700000000/film.mp4"
                && request.headers.get("range").map(String::as_str) == Some("bytes=0-3")
            {
                Reply::bytes_with_headers(
                    206,
                    "video/mp4",
                    b"RIFF".to_vec(),
                    vec![
                        ("Content-Range".to_string(), "bytes 0-3/16".to_string()),
                        ("Accept-Ranges".to_string(), "bytes".to_string()),
                    ],
                )
            } else {
                Reply::status(416)
            }
        });
        let proxy = plex_session(server.base_url()).await;
        let response = client()
            .get(format!(
                "{}/library/parts/456/1700000000/film.mp4",
                proxy.public_base()
            ))
            .header(RANGE, "bytes=0-3")
            .send()
            .await
            .expect("plex media range");
        assert_eq!(response.status(), 206);
        assert_eq!(
            response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|value| value.to_str().ok()),
            Some("bytes 0-3/16")
        );
        assert_eq!(
            response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("video/mp4")
        );
        assert_eq!(
            response.bytes().await.expect("range body").as_ref(),
            b"RIFF"
        );

        let request = server.requests().pop().expect("upstream request");
        assert_eq!(
            request.headers.get("x-plex-token").map(String::as_str),
            Some("plex-secret-456")
        );
        assert_eq!(
            request
                .headers
                .get("x-plex-client-identifier")
                .map(String::as_str),
            Some(PLEX_CLIENT_ID)
        );
        assert!(!proxy.public_base().contains("plex-secret-456"));
    }

    /// A 600 MiB film is an ordinary response, not an oversized one. The old
    /// 512 MiB stream cap answered it with a 502 before a single frame.
    #[tokio::test]
    async fn plex_proxy_streams_a_video_above_the_old_stream_cap() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind upstream");
        let address = listener.local_addr().expect("upstream address");
        let upstream = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut request = [0u8; 1024];
                let _ = stream.read(&mut request);
                let head = "HTTP/1.1 200 OK\r\nContent-Type: video/x-matroska\r\n\
                            Content-Length: 629145600\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(head.as_bytes());
                let mut body = vec![0u8; 128];
                body[..4].copy_from_slice(&[0x1a, 0x45, 0xdf, 0xa3]);
                let _ = stream.write_all(&body);
                let _ = stream.flush();
                // Hold the connection open until the client drops it, so the
                // declared length is never contradicted mid-test. The timeout
                // keeps the thread from outliving a failed assertion.
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut sink = [0u8; 1];
                let _ = stream.read(&mut sink);
            }
        });
        let base = Url::parse(&format!("http://{address}/")).expect("upstream url");
        let proxy = plex_session(&base).await;
        let mut response = client()
            .get(format!(
                "{}/library/parts/456/1700000000/film.mkv",
                proxy.public_base()
            ))
            .header(RANGE, "bytes=0-")
            .send()
            .await
            .expect("proxy fetch");
        assert_eq!(
            response.status(),
            reqwest::StatusCode::OK,
            "a 600 MiB film must not be rejected"
        );
        let first = response
            .chunk()
            .await
            .expect("first chunk")
            .expect("video bytes");
        assert!(first.len() >= 64);
        assert_eq!(&first[..4], &[0x1a, 0x45, 0xdf, 0xa3]);
        drop(response);
        upstream.join().expect("upstream thread");
    }

    #[tokio::test]
    async fn plex_subtitles_are_converted_to_webvtt() {
        let server = MockJellyfin::start(|request| {
            if request.path == "/library/streams/5" {
                Reply::bytes(
                    200,
                    "text/html",
                    b"\xEF\xBB\xBF1\r\n00:00:01,000 --> 00:00:05,000\r\nHello\r\n\r\n2\r\n00:00:06,000 --> 00:00:08,000\r\nSecond\r\n"
                        .to_vec(),
                )
            } else {
                Reply::status(404)
            }
        });
        let proxy = plex_session(server.base_url()).await;
        let response = client()
            .get(format!("{}/library/streams/5", proxy.public_base()))
            .send()
            .await
            .expect("subtitle response");
        assert_eq!(response.status(), 200);
        assert_eq!(
            response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("text/vtt; charset=utf-8")
        );
        let body = response.text().await.expect("subtitle body");
        assert!(body.starts_with("WEBVTT\n\n"));
        assert!(body.contains("00:00:01.000 --> 00:00:05.000 line:85%"));
        assert!(body.contains("00:00:06.000 --> 00:00:08.000 line:85%"));
        assert!(body.contains("Hello"));
        assert!(!body.contains("00:00:01,000"));

        let request = server.requests().pop().expect("subtitle request");
        assert_eq!(
            request.headers.get("x-plex-token").map(String::as_str),
            Some("plex-secret-456")
        );
        assert!(!request.path.contains("plex-secret-456"));
    }

    #[tokio::test]
    async fn plex_subtitle_paths_reject_escapes_and_extra_segments() {
        let server = MockJellyfin::start(|_| Reply::status(200));
        let proxy = plex_session(server.base_url()).await;
        for path in [
            "library/streams/5/extra",
            "library/streams/5.vtt",
            "library/streams/../5",
            "library/streams/%2e%2e/5",
        ] {
            let response = client()
                .get(format!("{}/{}", proxy.public_base(), path))
                .send()
                .await
                .expect("bad subtitle path");
            assert_eq!(response.status(), 400, "{path}");
        }
        assert!(server.requests().is_empty());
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

    #[tokio::test]
    async fn plex_media_paths_reject_other_items_and_escapes() {
        let server = MockJellyfin::start(|_| Reply::status(200));
        let proxy = plex_session(server.base_url()).await;
        let http = client();
        for path in [
            "library/parts/456",
            "library/parts/456/../film.mp4",
            "library/metadata/456/children",
            "library/sections/1/all",
        ] {
            let response = http
                .get(format!("{}/{path}", proxy.public_base()))
                .send()
                .await
                .expect("bad plex path");
            assert!(
                response.status() == 400 || response.status() == 404,
                "{path} returned {}",
                response.status()
            );
        }
        assert!(server.requests().is_empty());
    }

    #[test]
    fn build_upstream_preserves_an_encoded_filename() {
        let base = Url::parse("http://192.168.50.20:32400/plex").expect("base");
        let upstream = build_upstream(&base, "library/parts/456/1700000000/My%20Film.mp4", None)
            .expect("upstream");
        assert_eq!(
            upstream.as_str(),
            "http://192.168.50.20:32400/plex/library/parts/456/1700000000/My%20Film.mp4"
        );
        assert!(build_upstream(&base, "../secret", None).is_none());
    }

    #[tokio::test]
    async fn plex_images_use_the_plex_token_header_and_a_narrow_path() {
        let server = MockJellyfin::start(|request| {
            if request.path == "/library/metadata/123/thumb?width=300" {
                Reply::bytes(200, "image/jpeg", b"JPEGDATA".to_vec())
            } else {
                Reply::status(404)
            }
        });
        let proxy = plex_session(server.base_url()).await;
        let http = client();
        let image = http
            .get(format!(
                "{}/library/metadata/123/thumb?width=300",
                proxy.public_base()
            ))
            .send()
            .await
            .expect("plex image");
        assert_eq!(image.status(), 200);
        assert_eq!(
            image
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("image/jpeg")
        );
        assert_eq!(image.bytes().await.expect("body").as_ref(), b"JPEGDATA");

        let metadata = http
            .get(format!(
                "{}/library/metadata/123/children",
                proxy.public_base()
            ))
            .send()
            .await
            .expect("metadata path");
        assert_eq!(metadata.status(), 400);

        let request = server.requests().pop().expect("upstream request");
        assert_eq!(
            request.headers.get("x-plex-token").map(String::as_str),
            Some("plex-secret-456")
        );
        assert_eq!(
            request
                .headers
                .get("x-plex-client-identifier")
                .map(String::as_str),
            Some(PLEX_CLIENT_ID)
        );
        assert!(!request.headers.contains_key("x-emby-token"));
        assert!(!proxy.public_base().contains("plex-secret-456"));
    }

    #[tokio::test]
    async fn plex_proxy_forwards_range_and_content_headers() {
        let server = MockJellyfin::start(|request| {
            if request.headers.get("range").map(String::as_str) == Some("bytes=0-3") {
                Reply::bytes_with_headers(
                    206,
                    "image/jpeg",
                    b"RIFF".to_vec(),
                    vec![
                        ("Content-Range".to_string(), "bytes 0-3/16".to_string()),
                        ("Accept-Ranges".to_string(), "bytes".to_string()),
                    ],
                )
            } else {
                Reply::status(416)
            }
        });
        let proxy = plex_session(server.base_url()).await;
        let response = client()
            .get(format!(
                "{}/library/metadata/123/art?width=1280",
                proxy.public_base()
            ))
            .header(RANGE, "bytes=0-3")
            .send()
            .await
            .expect("plex range");
        assert_eq!(response.status(), 206);
        assert_eq!(
            response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|value| value.to_str().ok()),
            Some("bytes 0-3/16")
        );
        assert_eq!(
            response
                .headers()
                .get(ACCEPT_RANGES)
                .and_then(|value| value.to_str().ok()),
            Some("bytes")
        );
        assert_eq!(
            response.bytes().await.expect("range body").as_ref(),
            b"RIFF"
        );
    }

    const PLEX_SESSION: &str = "abcdef0123456789abcdef0123456789";

    async fn plex_transcode_session(base: &Url) -> ProxySession {
        let proxy = plex_session(base).await;
        proxy.set_transcode(Some(PLEX_SESSION.to_string()));
        proxy
    }

    fn transcode_start_query() -> String {
        format!(
            "path=%2Flibrary%2Fmetadata%2F1001&mediaIndex=0&partIndex=0&protocol=hls&directPlay=0&directStream=1&fastSeek=1&copyts=1&subtitles=none&session={PLEX_SESSION}"
        )
    }

    #[tokio::test]
    async fn plex_transcode_playlists_are_rewritten_through_the_proxy() {
        let server = MockJellyfin::start(|request| {
            let index =
                format!("/video/:/transcode/universal/session/{PLEX_SESSION}/base/index.m3u8");
            if request
                .path
                .starts_with("/video/:/transcode/universal/start.m3u8?")
            {
                Reply::bytes(
                    200,
                    "application/vnd.apple.mpegurl",
                    format!(
                        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=8000000\n/video/:/transcode/universal/session/{PLEX_SESSION}/base/index.m3u8\n"
                    )
                    .into_bytes(),
                )
            } else if request.path.starts_with(&index) {
                let host = request.headers.get("host").expect("host");
                Reply::bytes(
                    200,
                    "application/vnd.apple.mpegurl",
                    format!(
                        "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\nhttp://{host}/video/:/transcode/universal/session/{PLEX_SESSION}/base/00000.ts?X-Plex-Token=plex-secret-456\n"
                    )
                    .into_bytes(),
                )
            } else {
                Reply::status(404)
            }
        });
        let proxy = plex_transcode_session(server.base_url()).await;
        let http = client();

        let start = http
            .get(format!(
                "{}/video/:/transcode/universal/start.m3u8?{}",
                proxy.public_base(),
                transcode_start_query()
            ))
            .send()
            .await
            .expect("start playlist");
        assert_eq!(start.status(), 200);
        let start_body = start.text().await.expect("start body");
        assert!(start_body.contains(&format!(
            "{}/video/:/transcode/universal/session/{PLEX_SESSION}/base/index.m3u8",
            proxy.public_base()
        )));
        let mock_origin = server.base_url().as_str().trim_end_matches('/');
        assert!(!start_body.contains(mock_origin));
        assert!(!start_body.contains("plex-secret-456"));

        let child = http
            .get(format!(
                "{}/video/:/transcode/universal/session/{PLEX_SESSION}/base/index.m3u8",
                proxy.public_base()
            ))
            .send()
            .await
            .expect("child playlist");
        assert_eq!(child.status(), 200);
        let child_body = child.text().await.expect("child body");
        assert!(child_body.contains(&format!(
            "{}/video/:/transcode/universal/session/{PLEX_SESSION}/base/00000.ts",
            proxy.public_base()
        )));
        assert!(!child_body.contains("X-Plex-Token"));
        assert!(!child_body.contains("plex-secret-456"));

        let requests = server.requests();
        assert!(requests.iter().any(|request| request
            .path
            .starts_with("/video/:/transcode/universal/start.m3u8?")));
        assert!(requests.iter().any(|request| request
            .path
            .starts_with("/video/:/transcode/universal/session/")));
        for request in requests {
            assert_eq!(
                request.headers.get("x-plex-token").map(String::as_str),
                Some("plex-secret-456")
            );
            assert_eq!(
                request
                    .headers
                    .get("x-plex-client-identifier")
                    .map(String::as_str),
                Some(PLEX_CLIENT_ID)
            );
            assert!(!request.path.contains("plex-secret-456"));
        }
    }

    #[tokio::test]
    async fn plex_transcode_segments_forward_range_and_content_headers() {
        let segment = format!("/video/:/transcode/universal/session/{PLEX_SESSION}/base/00000.ts");
        let server = MockJellyfin::start(move |request| {
            if request.path == segment
                && request.headers.get("range").map(String::as_str) == Some("bytes=0-3")
            {
                Reply::bytes_with_headers(
                    206,
                    "video/mp2t",
                    b"TS!!".to_vec(),
                    vec![
                        ("Content-Range".to_string(), "bytes 0-3/16".to_string()),
                        ("Accept-Ranges".to_string(), "bytes".to_string()),
                    ],
                )
            } else {
                Reply::status(416)
            }
        });
        let proxy = plex_transcode_session(server.base_url()).await;
        let response = client()
            .get(format!(
                "{}/video/:/transcode/universal/session/{PLEX_SESSION}/base/00000.ts",
                proxy.public_base()
            ))
            .header(RANGE, "bytes=0-3")
            .send()
            .await
            .expect("segment");
        assert_eq!(response.status(), 206);
        assert_eq!(
            response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("video/mp2t")
        );
        assert_eq!(
            response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|value| value.to_str().ok()),
            Some("bytes 0-3/16")
        );
        assert_eq!(
            response.bytes().await.expect("segment body").as_ref(),
            b"TS!!"
        );
        let request = server.requests().pop().expect("segment request");
        assert_eq!(
            request.headers.get("range").map(String::as_str),
            Some("bytes=0-3")
        );
    }

    #[tokio::test]
    async fn plex_transcode_stop_clears_the_session_and_keeps_the_token_in_the_header() {
        let server = MockJellyfin::start(|request| {
            if request
                .path
                .starts_with("/video/:/transcode/universal/stop?")
            {
                Reply::status(200)
            } else {
                Reply::status(404)
            }
        });
        let proxy = plex_transcode_session(server.base_url()).await;
        let http = client();
        let stop = http
            .get(format!(
                "{}/video/:/transcode/universal/stop?session={PLEX_SESSION}",
                proxy.public_base()
            ))
            .send()
            .await
            .expect("stop");
        assert_eq!(stop.status(), 200);
        let request = server.requests().pop().expect("stop request");
        assert_eq!(
            request.path,
            format!("/video/:/transcode/universal/stop?session={PLEX_SESSION}")
        );
        assert_eq!(
            request.headers.get("x-plex-token").map(String::as_str),
            Some("plex-secret-456")
        );
        assert_eq!(
            request
                .headers
                .get("x-plex-client-identifier")
                .map(String::as_str),
            Some(PLEX_CLIENT_ID)
        );
        assert!(!request.path.contains("plex-secret-456"));

        let after_stop = server.requests().len();
        let child = http
            .get(format!(
                "{}/video/:/transcode/universal/session/{PLEX_SESSION}/base/index.m3u8",
                proxy.public_base()
            ))
            .send()
            .await
            .expect("stopped child");
        assert_eq!(child.status(), 400);
        assert_eq!(server.requests().len(), after_stop);
    }

    #[tokio::test]
    async fn plex_transcode_paths_reject_other_sessions_and_unsupported_methods() {
        let server = MockJellyfin::start(|_| Reply::status(200));
        let proxy = plex_transcode_session(server.base_url()).await;
        let http = client();
        let other = "ffffffffffffffffffffffffffffffff";
        let bad_paths = [
            format!(
                "video/:/transcode/universal/start.m3u8?path=%2Flibrary%2Fmetadata%2F1001&session={other}"
            ),
            format!("video/:/transcode/universal/session/{other}/base/index.m3u8"),
            format!("video/:/transcode/universal/session/{PLEX_SESSION}/../secret.ts"),
            "video/:/transcode/universal/start.m3u8?session=abcdef0123456789abcdef0123456789"
                .to_string(),
            "video/:/transcode/universal/session/abcdef0123456789abcdef0123456789/secret.exe"
                .to_string(),
            format!(
                "video/:/transcode/universal/session/{PLEX_SESSION}/base/00000.ts?X-Plex-Token=secret"
            ),
        ];
        for path in bad_paths {
            let response = http
                .get(format!("{}/{}", proxy.public_base(), path))
                .send()
                .await
                .expect("bad transcode path");
            assert_eq!(response.status(), 400, "{path}");
        }

        let post = http
            .post(format!(
                "{}/video/:/transcode/universal/start.m3u8?{}",
                proxy.public_base(),
                transcode_start_query()
            ))
            .send()
            .await
            .expect("post");
        assert_eq!(post.status(), 405);

        let host = http
            .get(format!(
                "{}/video/:/transcode/universal/start.m3u8?{}",
                proxy.public_base(),
                transcode_start_query()
            ))
            .header(HOST, "evil.example")
            .send()
            .await
            .expect("host");
        assert_eq!(host.status(), 403);

        let preflight = http
            .request(
                reqwest::Method::OPTIONS,
                format!(
                    "{}/video/:/transcode/universal/start.m3u8",
                    proxy.public_base()
                ),
            )
            .header("Access-Control-Request-Method", "GET")
            .send()
            .await
            .expect("preflight");
        assert_eq!(preflight.status(), 204);
        assert_eq!(
            preflight
                .headers()
                .get(ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|value| value.to_str().ok()),
            Some("*")
        );
        assert!(server.requests().is_empty());
    }

    #[tokio::test]
    async fn a_proxy_without_a_transcode_session_rejects_transcode_paths() {
        let server = MockJellyfin::start(|_| Reply::status(200));
        let proxy = plex_session(server.base_url()).await;
        let response = client()
            .get(format!(
                "{}/video/:/transcode/universal/start.m3u8?{}",
                proxy.public_base(),
                transcode_start_query()
            ))
            .send()
            .await
            .expect("unscoped transcode");
        assert_eq!(response.status(), 400);
        assert!(server.requests().is_empty());
    }

    #[test]
    fn playlist_rewrite_keeps_only_the_active_transcode_session() {
        let base = Url::parse("http://192.168.50.20:32400/plex").expect("base");
        let body = format!(
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=8000000\nhttp://192.168.50.20:32400/plex/video/:/transcode/universal/session/{PLEX_SESSION}/base/index.m3u8?X-Plex-Token=secret&session={PLEX_SESSION}\n#EXT-X-MAP:URI=\"/plex/video/:/transcode/universal/session/{PLEX_SESSION}/base/init.mp4\"\n00000.ts?X-Plex-Token=secret&session={PLEX_SESSION}\n"
        );
        let rewritten = rewrite_playlist(
            &body,
            "http://127.0.0.1:9/abc",
            &base,
            PlaylistScope::Plex(PLEX_SESSION),
        )
        .expect("rewrite");
        assert!(rewritten.contains(&format!(
            "http://127.0.0.1:9/abc/video/:/transcode/universal/session/{PLEX_SESSION}/base/index.m3u8?session={PLEX_SESSION}"
        )));
        assert!(!rewritten.contains("X-Plex-Token"));
        assert!(!rewritten.contains("secret"));
        assert!(rewritten.contains(&format!(
            "#EXT-X-MAP:URI=\"http://127.0.0.1:9/abc/video/:/transcode/universal/session/{PLEX_SESSION}/base/init.mp4\""
        )));
        assert!(rewritten.contains(&format!("\n00000.ts?session={PLEX_SESSION}\n")));
        assert!(!rewritten.contains("secret"));

        let foreign = format!(
            "#EXTM3U\nhttps://evil.example/video/:/transcode/universal/session/{PLEX_SESSION}/base/00000.ts\n"
        );
        assert!(rewrite_playlist(
            &foreign,
            "http://127.0.0.1:9/abc",
            &base,
            PlaylistScope::Plex(PLEX_SESSION),
        )
        .is_err());

        let other = "#EXTM3U\n/video/:/transcode/universal/session/ffffffffffffffffffffffffffffffff/base/00000.ts\n";
        assert!(rewrite_playlist(
            other,
            "http://127.0.0.1:9/abc",
            &base,
            PlaylistScope::Plex(PLEX_SESSION),
        )
        .is_err());
    }

    #[test]
    fn transcode_upstream_paths_keep_the_colon_and_query() {
        let base = Url::parse("http://192.168.50.20:32400").expect("base");
        let upstream = build_upstream(
            &base,
            "video/:/transcode/universal/start.m3u8",
            Some(&transcode_start_query()),
        )
        .expect("upstream");
        assert_eq!(upstream.path(), "/video/:/transcode/universal/start.m3u8");
        assert_eq!(upstream.query(), Some(transcode_start_query().as_str()));
        assert!(build_upstream(&base, "../secret", None).is_none());
    }

    const JELLYFIN_SESSION: &str = "abcdef0123456789abcdef0123456789";

    async fn jellyfin_transcode_session(base: &Url) -> ProxySession {
        let proxy = session(base).await;
        proxy.set_jellyfin_transcode(Some(JellyfinTranscode {
            session: JELLYFIN_SESSION.to_string(),
            sessions: [JELLYFIN_SESSION.to_string()].into_iter().collect(),
            item_id: "movie-1".to_string(),
        }));
        proxy
    }

    fn jellyfin_start_query() -> String {
        format!(
            "MediaSourceId=source-1&DeviceId={TEST_DEVICE_ID}&PlaySessionId={JELLYFIN_SESSION}&Container=ts&VideoCodec=h264&AudioCodec=aac&TranscodeReasons=ContainerNotSupported&StartTimeTicks=1200000000"
        )
    }

    #[tokio::test]
    async fn jellyfin_transcode_playlists_are_rewritten_through_the_proxy() {
        let server = MockJellyfin::start(|request| {
            if request.path.starts_with("/Videos/movie-1/master.m3u8?") {
                Reply::bytes(
                    200,
                    "application/vnd.apple.mpegurl",
                    format!(
                        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=8000000\n/Videos/movie-1/source-1/master.m3u8?PlaySessionId={JELLYFIN_SESSION}\n"
                    )
                    .into_bytes(),
                )
            } else if request
                .path
                .starts_with("/Videos/movie-1/source-1/master.m3u8?")
            {
                let host = request.headers.get("host").expect("host");
                Reply::bytes(
                    200,
                    "application/vnd.apple.mpegurl",
                    format!(
                        "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\nhttp://{host}/Videos/movie-1/hls/00000.ts?PlaySessionId={JELLYFIN_SESSION}&api_key=tok-secret-123\n"
                    )
                    .into_bytes(),
                )
            } else {
                Reply::status(404)
            }
        });
        let proxy = jellyfin_transcode_session(server.base_url()).await;
        let http = client();

        let master = http
            .get(format!(
                "{}/Videos/movie-1/master.m3u8?{}",
                proxy.public_base(),
                jellyfin_start_query()
            ))
            .send()
            .await
            .expect("master playlist");
        assert_eq!(master.status(), 200);
        let master_body = master.text().await.expect("master body");
        assert!(master_body.contains(&format!(
            "{}/Videos/movie-1/source-1/master.m3u8?PlaySessionId={JELLYFIN_SESSION}",
            proxy.public_base()
        )));
        assert!(!master_body.contains(server.base_url().as_str().trim_end_matches('/')));

        let child = http
            .get(format!(
                "{}/Videos/movie-1/source-1/master.m3u8?PlaySessionId={JELLYFIN_SESSION}",
                proxy.public_base()
            ))
            .send()
            .await
            .expect("child playlist");
        assert_eq!(child.status(), 200);
        let child_body = child.text().await.expect("child body");
        assert!(child_body.contains(&format!(
            "{}/Videos/movie-1/hls/00000.ts?PlaySessionId={JELLYFIN_SESSION}",
            proxy.public_base()
        )));
        assert!(!child_body.contains("api_key"));
        assert!(!child_body.contains("tok-secret-123"));

        for request in server.requests() {
            assert_eq!(request.jellyfin_token(), Some("tok-secret-123"));
            assert!(!request.path.contains("tok-secret-123"));
            assert!(!request.path.to_ascii_lowercase().contains("api_key"));
        }
    }

    #[tokio::test]
    async fn jellyfin_transcode_segments_forward_range_and_the_token_header() {
        let server = MockJellyfin::start(|request| {
            if request.path.starts_with("/Videos/movie-1/hls/00000.ts?")
                && request.headers.get("range").map(String::as_str) == Some("bytes=0-3")
            {
                Reply::bytes_with_headers(
                    206,
                    "video/mp2t",
                    b"TS!!".to_vec(),
                    vec![
                        ("Content-Range".to_string(), "bytes 0-3/16".to_string()),
                        ("Accept-Ranges".to_string(), "bytes".to_string()),
                    ],
                )
            } else {
                Reply::status(416)
            }
        });
        let proxy = jellyfin_transcode_session(server.base_url()).await;
        let response = client()
            .get(format!(
                "{}/Videos/movie-1/hls/00000.ts?PlaySessionId={JELLYFIN_SESSION}",
                proxy.public_base()
            ))
            .header(RANGE, "bytes=0-3")
            .send()
            .await
            .expect("segment");
        assert_eq!(response.status(), 206);
        assert_eq!(
            response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|value| value.to_str().ok()),
            Some("bytes 0-3/16")
        );
        assert_eq!(
            response.bytes().await.expect("segment body").as_ref(),
            b"TS!!"
        );
        let request = server.requests().pop().expect("segment request");
        assert_eq!(
            request.headers.get("range").map(String::as_str),
            Some("bytes=0-3")
        );
        assert_eq!(request.jellyfin_token(), Some("tok-secret-123"));
        assert!(!request.path.contains("tok-secret-123"));
    }

    #[tokio::test]
    async fn jellyfin_transcode_paths_reject_other_sessions_and_escapes() {
        let server = MockJellyfin::start(|_| Reply::status(200));
        let proxy = jellyfin_transcode_session(server.base_url()).await;
        let http = client();
        let other = "ffffffffffffffffffffffffffffffff";
        let bad_paths = [
            format!(
                "Videos/movie-1/master.m3u8?{}",
                jellyfin_start_query().replace(JELLYFIN_SESSION, other)
            ),
            format!("Videos/movie-1/hls/00000.ts?PlaySessionId={other}"),
            format!("Videos/movie-1/%2e%2e/secret.ts?PlaySessionId={JELLYFIN_SESSION}"),
            format!("Videos/other-item/hls/00000.ts?PlaySessionId={JELLYFIN_SESSION}"),
            format!("Videos/movie-1/hls/00000.ts?PlaySessionId={JELLYFIN_SESSION}&api_key=tok"),
        ];
        for path in bad_paths {
            let response = http
                .get(format!("{}/{path}", proxy.public_base()))
                .send()
                .await
                .expect("bad transcode path");
            assert_eq!(response.status(), 400, "{path}");
        }
        let post = http
            .post(format!(
                "{}/Videos/movie-1/master.m3u8?{}",
                proxy.public_base(),
                jellyfin_start_query()
            ))
            .send()
            .await
            .expect("post");
        assert_eq!(post.status(), 405);
        let host = http
            .get(format!(
                "{}/Videos/movie-1/master.m3u8?{}",
                proxy.public_base(),
                jellyfin_start_query()
            ))
            .header(HOST, "evil.example")
            .send()
            .await
            .expect("foreign host");
        assert_eq!(host.status(), 403);
        assert!(server.requests().is_empty());
    }

    #[tokio::test]
    async fn a_jellyfin_proxy_without_a_session_rejects_transcode_paths() {
        let server = MockJellyfin::start(|_| Reply::status(200));
        let proxy = session(server.base_url()).await;
        let response = client()
            .get(format!(
                "{}/Videos/movie-1/hls/00000.ts?PlaySessionId={JELLYFIN_SESSION}",
                proxy.public_base()
            ))
            .send()
            .await
            .expect("unscoped transcode");
        assert_eq!(response.status(), 400);
        assert!(server.requests().is_empty());
    }

    #[tokio::test]
    async fn jellyfin_transcode_registration_is_scoped_and_replaced() {
        let manager = ProxyManager::new();
        manager
            .ensure(
                "jf-test",
                "http://127.0.0.1:8096",
                "tok-secret-123",
                "jellyfin",
                &ClientIdentity::for_test(),
            )
            .await
            .expect("jellyfin proxy");
        manager
            .register_jellyfin_transcodes("jf-test", &[JELLYFIN_SESSION.to_string()], "movie-1")
            .expect("register");
        assert!(manager.jellyfin_transcode_has_session("jf-test", JELLYFIN_SESSION));
        assert!(manager
            .register_jellyfin_transcodes("jf-test", &["../escape".to_string()], "movie-1")
            .is_err());
        // A later plan replaces the whole scope, so an old session id cannot
        // serve under the new item.
        manager
            .register_jellyfin_transcodes("jf-test", &["next-session".to_string()], "movie-2")
            .expect("replace");
        assert!(!manager.jellyfin_transcode_has_session("jf-test", JELLYFIN_SESSION));
        assert!(manager.jellyfin_transcode_has_session("jf-test", "next-session"));
    }

    fn jellyfin_master_query(session: &str, max_height: i64, bitrate: i64) -> String {
        format!(
            "MediaSourceId=source-1&DeviceId={TEST_DEVICE_ID}&PlaySessionId={session}&Container=ts&VideoCodec=h264&AudioCodec=aac&TranscodeReasons=ContainerNotSupported&StartTimeTicks=0&MaxHeight={max_height}&VideoBitrate={bitrate}"
        )
    }

    #[tokio::test]
    async fn jellyfin_quality_switches_accept_both_queries_and_keep_the_plan_scope() {
        let server = MockJellyfin::start(|request| {
            if request.path.starts_with("/Videos/movie-1/master.m3u8?") {
                Reply::bytes(
                    200,
                    "application/vnd.apple.mpegurl",
                    b"#EXTM3U\n#EXT-X-VERSION:3\n".to_vec(),
                )
            } else {
                Reply::status(404)
            }
        });
        let manager = ProxyManager::new();
        let proxy_base = manager
            .ensure(
                "jf-test",
                server.base_url().as_str(),
                "tok-secret-123",
                "jellyfin",
                &ClientIdentity::for_test(),
            )
            .await
            .expect("proxy");
        let sessions = crate::jellyfin::service::jellyfin_transcode_session_ids("switch-session");
        manager
            .register_jellyfin_transcodes("jf-test", &sessions, "movie-1")
            .expect("register three qualities and the server session");
        assert_eq!(sessions.len(), 4);
        assert!(manager.jellyfin_transcode_has_session("jf-test", &sessions[0]));
        let http = client();
        for (index, height, bitrate) in [(0usize, 1080, 8_000_000), (2, 480, 1_500_000)] {
            let query = jellyfin_master_query(&sessions[index], height, bitrate);
            let response = http
                .get(format!("{proxy_base}/Videos/movie-1/master.m3u8?{query}"))
                .send()
                .await
                .expect("quality master playlist");
            assert_eq!(response.status(), 200, "quality {height}");
        }
        let requests = server.requests();
        assert!(requests
            .iter()
            .any(|request| request.path.contains("MaxHeight=1080&VideoBitrate=8000000")));
        assert!(requests
            .iter()
            .any(|request| request.path.contains("MaxHeight=480&VideoBitrate=1500000")));

        // The switch stops the server job it left, but the plan keeps both
        // sessions registered so switching back does not need a new plan.
        assert!(manager.jellyfin_transcode_has_session("jf-test", &sessions[0]));
        assert!(manager.jellyfin_transcode_has_session("jf-test", &sessions[2]));
        let old = http
            .get(format!(
                "{proxy_base}/Videos/movie-1/master.m3u8?{}",
                jellyfin_master_query(&sessions[0], 1080, 8_000_000)
            ))
            .send()
            .await
            .expect("old session");
        assert_eq!(old.status(), 200);
        let current = http
            .get(format!(
                "{proxy_base}/Videos/movie-1/master.m3u8?{}",
                jellyfin_master_query(&sessions[2], 480, 1_500_000)
            ))
            .send()
            .await
            .expect("new session");
        assert_eq!(current.status(), 200);

        let other = "ffffffffffffffffffffffffffffffff";
        for path in [
            format!(
                "Videos/movie-1/master.m3u8?{}",
                jellyfin_master_query(other, 1080, 8_000_000)
            ),
            format!(
                "Videos/movie-1/%2e%2e/secret.ts?PlaySessionId={}",
                sessions[2]
            ),
            format!(
                "Videos/movie-1/master.m3u8?{}&api_key=tok",
                jellyfin_master_query(&sessions[2], 1080, 8_000_000)
            ),
        ] {
            let response = http
                .get(format!("{proxy_base}/{path}"))
                .send()
                .await
                .expect("refused path");
            assert_eq!(response.status(), 400, "{path}");
        }
        let foreign = http
            .get(format!(
                "{proxy_base}/Videos/movie-1/master.m3u8?{}",
                jellyfin_master_query(&sessions[2], 1080, 8_000_000)
            ))
            .header(HOST, "evil.example")
            .send()
            .await
            .expect("foreign host");
        assert_eq!(foreign.status(), 403);
    }

    #[test]
    fn jellyfin_playlist_rewrite_keeps_only_the_active_item_and_session() {
        let base = Url::parse("http://192.168.50.20:8096/jellyfin").expect("base");
        let scope = PlaylistScope::Jellyfin {
            session: JELLYFIN_SESSION,
            item_id: "movie-1",
            device_id: TEST_DEVICE_ID,
        };
        let body = format!(
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=8000000\nhttp://192.168.50.20:8096/jellyfin/Videos/movie-1/hls/00000.ts?PlaySessionId={JELLYFIN_SESSION}&api_key=tok-secret-123\n#EXT-X-MAP:URI=\"/jellyfin/Videos/movie-1/hls/init.mp4\"\n00001.ts?PlaySessionId={JELLYFIN_SESSION}\n"
        );
        let rewritten = rewrite_playlist(&body, "http://127.0.0.1:9/abc", &base, scope)
            .expect("jellyfin rewrite");
        assert!(rewritten.contains(&format!(
            "http://127.0.0.1:9/abc/Videos/movie-1/hls/00000.ts?PlaySessionId={JELLYFIN_SESSION}"
        )));
        assert!(rewritten
            .contains("#EXT-X-MAP:URI=\"http://127.0.0.1:9/abc/Videos/movie-1/hls/init.mp4\""));
        assert!(rewritten.contains(&format!("\n00001.ts?PlaySessionId={JELLYFIN_SESSION}\n")));
        assert!(!rewritten.contains("api_key"));
        assert!(!rewritten.contains("tok-secret-123"));

        let foreign = format!(
            "#EXTM3U\nhttps://evil.example/Videos/movie-1/hls/00000.ts?PlaySessionId={JELLYFIN_SESSION}\n"
        );
        assert!(rewrite_playlist(&foreign, "http://127.0.0.1:9/abc", &base, scope).is_err());
        let other =
            "#EXTM3U\n/Videos/movie-1/hls/00000.ts?PlaySessionId=ffffffffffffffffffffffffffffffff\n"
                .to_string();
        assert!(rewrite_playlist(&other, "http://127.0.0.1:9/abc", &base, scope).is_err());
    }

    #[test]
    fn tokens_are_random_hex_and_constant_time_compared() {
        let first = random_hex(32).expect("first token");
        let second = random_hex(32).expect("second token");
        assert_eq!(first.len(), 64);
        assert_ne!(first, second);
        assert!(constant_time_eq(first.as_bytes(), first.as_bytes()));
        assert!(!constant_time_eq(first.as_bytes(), second.as_bytes()));
    }

    #[test]
    fn a_failed_random_source_never_yields_a_token() {
        let failed = random_hex_with(32, |value| {
            // Even a partly written buffer must not become a token.
            value.fill(0x5a);
            Err(())
        });
        assert!(failed.is_err());
    }
}
