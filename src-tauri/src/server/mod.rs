pub mod browser_check;
pub mod config;
pub mod console;
pub mod dispatch;
pub mod external_open;
pub mod front_proxy;
pub mod media;
pub mod media_proxy;
pub mod native_player;
pub mod stremio;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use axum::body::Body;
use axum::extract::{Extension, Path as AxumPath, Request, State};
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};

use crate::db::scoped;
use crate::error::{AppError, ErrorCode};
use crate::ext::aether::MAX_PACK_BYTES;
use crate::ext::package::MAX_ARCHIVE_BYTES;
use crate::profiling::{self, Profiler};
use crate::state::AppState;
use dispatch::InvokeRequest;
use front_proxy::{require_front_proxy, FrontProxyConfig, RemoteUser};
use tracing::Instrument;

/// A JSON command body is small. The bounded upload route is the only place a
/// large package body is accepted, so the invoke limit stays modest while the
/// exact package caps are enforced by the upload route and the package reader.
const INVOKE_BODY_LIMIT: usize = 1024 * 1024;

/// The two package shapes the upload transport knows. Each has its own cap;
/// the bytes are never written to disk and no path is accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UploadKind {
    Mqx,
    Aether,
}

impl UploadKind {
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "mqx" => Some(Self::Mqx),
            "aether" => Some(Self::Aether),
            _ => None,
        }
    }

    fn max_bytes(self) -> usize {
        match self {
            Self::Mqx => MAX_ARCHIVE_BYTES,
            Self::Aether => MAX_PACK_BYTES as usize,
        }
    }

    fn megabytes(self) -> usize {
        self.max_bytes() / (1024 * 1024)
    }
}

#[derive(Clone)]
pub struct ServerState {
    pub app: Arc<AppState>,
    pub dist_dir: PathBuf,
}

pub fn router(state: ServerState, front_proxy: FrontProxyConfig) -> Router {
    router_with_profiling(state, front_proxy, None)
}

/// The router with an optional profiler. Without one the request path is the
/// same as before profiling existed: no extra layer, and `/api/metrics`
/// answers not found. With one, the profiling layer sits inside the front
/// proxy check, so only authenticated requests are timed and only the owner
/// can read the metrics.
pub fn router_with_profiling(
    state: ServerState,
    front_proxy: FrontProxyConfig,
    profiler: Option<Arc<Profiler>>,
) -> Router {
    let mut protected = Router::new()
        .route("/api/invoke", post(invoke_handler))
        .route("/api/metrics", get(metrics_handler))
        .route(
            "/api/extensions/upload/{kind}",
            post(extension_upload_handler),
        )
        .route("/healthz", get(healthz))
        .route("/media", any(media_proxy::media_handler))
        .route("/media/{server_id}", any(media_proxy::media_handler))
        .route(
            "/media/{server_id}/{*rest}",
            any(media_proxy::media_handler),
        )
        .route(
            "/native/{session_id}/master.m3u8",
            get(native_player::playlist_handler),
        )
        .route(
            "/native/{session_id}/{name}",
            get(native_player::segment_handler),
        )
        .route(
            "/extension-stream/{entry_id}",
            any(extension_stream_handler),
        )
        .fallback(any(static_handler));
    if let Some(profiler) = profiler {
        protected = protected.layer(axum::middleware::from_fn_with_state(
            profiler,
            profiling::http::track,
        ));
    }
    let protected = protected.layer(axum::middleware::from_fn_with_state(
        front_proxy,
        require_front_proxy,
    ));
    // The loopback input route is intentionally outside the front proxy
    // middleware: mpv cannot send Remote-User proof. It fails closed unless the
    // peer is loopback and the per-session token matches.
    let internal = Router::new().route(
        "/native-input/{session_id}/{token}/media",
        any(native_player::input_handler),
    );
    protected.merge(internal).with_state(Arc::new(state))
}

pub(super) fn status_for(code: ErrorCode) -> StatusCode {
    match code {
        ErrorCode::Validation => StatusCode::BAD_REQUEST,
        ErrorCode::NotFound => StatusCode::NOT_FOUND,
        ErrorCode::NotImplemented => StatusCode::NOT_IMPLEMENTED,
        ErrorCode::Unauthorized => StatusCode::UNAUTHORIZED,
        ErrorCode::ExtensionDenied | ErrorCode::OwnerOnly => StatusCode::FORBIDDEN,
        ErrorCode::DbBusy => StatusCode::SERVICE_UNAVAILABLE,
        ErrorCode::MediaServerInvalid
        | ErrorCode::MediaServerDenied
        | ErrorCode::MediaPlaybackRejected => StatusCode::BAD_REQUEST,
        ErrorCode::MediaServerAuth
        | ErrorCode::MediaServerUnreachable
        | ErrorCode::MediaPlaybackFailed
        | ErrorCode::MediaPlaybackProxy
        | ErrorCode::JellyfinTranscodeRequired
        | ErrorCode::PlexTranscodeRequired
        | ErrorCode::PlexTranscodeFailed => StatusCode::BAD_GATEWAY,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

pub(super) fn error_response(error: AppError) -> Response {
    let status = status_for(error.code);
    (status, Json(error)).into_response()
}

async fn invoke_handler(
    State(state): State<Arc<ServerState>>,
    Extension(subject): Extension<RemoteUser>,
    profiler: Option<Extension<Arc<Profiler>>>,
    request: Request,
) -> Response {
    let bytes = match axum::body::to_bytes(request.into_body(), INVOKE_BODY_LIMIT).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return error_response(AppError::validation(
                "The invoke request body could not be read or is too large.",
            ));
        }
    };
    let parsed: InvokeRequest = match serde_json::from_slice(&bytes) {
        Ok(parsed) => parsed,
        Err(_) => {
            return error_response(AppError::validation(
                "The invoke request must be JSON with command and args.",
            ));
        }
    };
    if parsed.command.trim().is_empty() {
        return error_response(AppError::validation("A command name is required."));
    }
    let Some(Extension(profiler)) = profiler else {
        return match dispatch::dispatch(&state.app, &subject.0, parsed).await {
            Ok(value) => Json(value).into_response(),
            Err(error) => error_response(error),
        };
    };
    let command = parsed.command.clone();
    let started = Instant::now();
    let result = dispatch::dispatch(&state.app, &subject.0, parsed)
        .instrument(tracing::debug_span!("invoke", command = %command))
        .await;
    let outcome = match &result {
        Ok(_) => "ok",
        Err(error) => error.code.as_str(),
    };
    // An unknown name answers NOT_IMPLEMENTED. Folding those into one label
    // keeps a caller from filling the series cap with made-up commands.
    let label = if matches!(&result, Err(error) if error.code == ErrorCode::NotImplemented) {
        "unknown"
    } else {
        command.as_str()
    };
    profiler.registry.observe(
        &profiling::registry::INVOKE_DURATION,
        &[("command", label), ("outcome", outcome)],
        started.elapsed().as_secs_f64(),
    );
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => error_response(error),
    }
}

/// Owner-only Prometheus text. It answers not found when profiling is off,
/// for an unknown subject and for anyone but the owner, so the route reveals
/// nothing to a member. The owner comes from users.role, never a header.
async fn metrics_handler(
    State(state): State<Arc<ServerState>>,
    Extension(subject): Extension<RemoteUser>,
    profiler: Option<Extension<Arc<Profiler>>>,
) -> Response {
    let Some(Extension(profiler)) = profiler else {
        return error_response(AppError::not_found("That file was not found."));
    };
    let subject = subject.0;
    let owner = state
        .app
        .db
        .run(move |conn| match scoped::resolve(conn, &subject)? {
            Some(scope) => scoped::user_is_owner(conn, scope),
            None => Ok(false),
        })
        .await;
    match owner {
        Ok(true) => profiling::http::metrics_response(&profiler),
        Ok(false) => error_response(AppError::not_found("That file was not found.")),
        Err(error) => error_response(error),
    }
}

/// The bounded package upload route. It accepts raw bytes only: .mqx inspects
/// through the in-memory package reader at 4 MB, and an Aether pack is bounded
/// at 5 MB, parsed by the real Aether parser and installed owner-only in the
/// caller's tenant, disabled by default. No local path is ever accepted from
/// the browser and no bytes are written to disk.
async fn extension_upload_handler(
    State(state): State<Arc<ServerState>>,
    Extension(subject): Extension<RemoteUser>,
    AxumPath(kind): AxumPath<String>,
    request: Request,
) -> Response {
    let Some(kind) = UploadKind::parse(&kind) else {
        return error_response(AppError::not_found("That upload kind does not exist."));
    };
    let subject = subject.0;
    let subject_for_scope = subject.clone();
    let scope = match state
        .app
        .db
        .run(move |conn| scoped::resolve_or_claim(conn, &subject_for_scope))
        .await
    {
        Ok(scope) => scope,
        Err(error) => return error_response(error),
    };
    let bytes = match axum::body::to_bytes(request.into_body(), kind.max_bytes()).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return error_response(AppError::validation(format!(
                "The upload must be a readable body of at most {} MB.",
                kind.megabytes()
            )));
        }
    };
    match kind {
        UploadKind::Mqx => {
            match state
                .app
                .extensions
                .inspect_upload(scope, &subject, bytes.to_vec())
                .await
            {
                Ok(value) => Json(value).into_response(),
                Err(error) => error_response(error),
            }
        }
        UploadKind::Aether => {
            match state
                .app
                .extensions
                .aether_import_scoped(
                    scope,
                    crate::ext::service::AetherPackSource::Upload(bytes.to_vec()),
                    state.app.version.to_string(),
                )
                .await
            {
                Ok(value) => Json(value).into_response(),
                Err(error) => error_response(error),
            }
        }
    }
}

/// The authenticated same-origin extension stream route.
///
/// The front proxy middleware has already verified the subject. The entry id
/// is then checked against that subject's tenant inside the proxy: an entry
/// registered by another tenant answers not found. The upstream URL and any
/// stored header stay in Rust; the browser only sees this route's response.
async fn extension_stream_handler(
    State(state): State<Arc<ServerState>>,
    Extension(subject): Extension<RemoteUser>,
    AxumPath(entry_id): AxumPath<String>,
    request: Request,
) -> Response {
    let subject = subject.0;
    let scope = match state
        .app
        .db
        .run(move |conn| scoped::resolve_or_claim(conn, &subject))
        .await
    {
        Ok(scope) => scope,
        Err(error) => return error_response(error),
    };
    state
        .app
        .pstream_proxy
        .serve_same_origin(scope.tenant_id, &entry_id, request)
        .await
}

async fn healthz(Extension(_subject): Extension<RemoteUser>) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "status": "ok" }))
}

async fn static_handler(
    State(state): State<Arc<ServerState>>,
    Extension(_subject): Extension<RemoteUser>,
    request: Request,
) -> Response {
    let method = request.method().clone();
    if method != Method::GET && method != Method::HEAD {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            Json(AppError::validation(
                "Only GET and HEAD requests can load static files.",
            )),
        )
            .into_response();
    }
    let raw_path = request.uri().path().to_string();
    let decoded = match percent_decode(&raw_path) {
        Some(decoded) => decoded,
        None => {
            return error_response(AppError::validation("The request path is invalid."));
        }
    };
    match resolve_static_path(&state.dist_dir, &decoded) {
        StaticResolution::File(path) => serve_file(&path, &method, &decoded).await,
        StaticResolution::Index => {
            let index = state.dist_dir.join("index.html");
            serve_file(&index, &method, "index.html").await
        }
        StaticResolution::NotFound => {
            error_response(AppError::not_found("That file was not found."))
        }
    }
}

enum StaticResolution {
    File(PathBuf),
    Index,
    NotFound,
}

fn resolve_static_path(dist_dir: &Path, decoded_path: &str) -> StaticResolution {
    let relative = decoded_path.trim_start_matches('/');
    if relative.is_empty() {
        return StaticResolution::Index;
    }
    let mut joined = dist_dir.to_path_buf();
    let mut last_segment = String::new();
    for segment in relative.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." || segment.contains('\\') || segment.contains('\0') {
            return StaticResolution::NotFound;
        }
        last_segment = segment.to_string();
        joined.push(segment);
    }
    if joined.is_file() {
        return StaticResolution::File(joined);
    }
    if joined.is_dir() {
        let index = joined.join("index.html");
        if index.is_file() {
            return StaticResolution::File(index);
        }
    }
    if last_segment.contains('.') {
        StaticResolution::NotFound
    } else {
        StaticResolution::Index
    }
}

async fn serve_file(path: &Path, method: &Method, requested: &str) -> Response {
    let bytes = match tokio::fs::read(path).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return error_response(AppError::internal(
                "The static files are missing or unreadable.",
            ));
        }
    };
    let content_type = mime_for(path);
    let cache = if requested.ends_with("index.html") || requested == "/" {
        "no-cache"
    } else {
        "public, max-age=3600"
    };
    let builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, cache)
        .header(header::CONTENT_LENGTH, HeaderValue::from(bytes.len()));
    if *method == Method::HEAD {
        return builder.body(Body::empty()).unwrap_or_else(|_| {
            error_response(AppError::internal("A static response could not be built."))
        });
    }
    match builder.body(Body::from(bytes)) {
        Ok(response) => response,
        Err(_) => error_response(AppError::internal("A static response could not be built.")),
    }
}

fn mime_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "webmanifest" => "application/manifest+json",
        "txt" | "md" => "text/plain; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "m3u8" => "application/vnd.apple.mpegurl",
        "ts" => "video/mp2t",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

pub(super) fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return None;
            }
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok()?;
            let byte = u8::from_str_radix(hex, 16).ok()?;
            out.push(byte);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body as TestBody;
    use axum::http::Request as HttpRequest;
    use tower::ServiceExt;

    const TEST_PROOF: &str = "test-proxy-proof-value";

    struct TestServer {
        router: Router,
        root: PathBuf,
        app: Arc<AppState>,
    }

    fn build_test_server(name: &str) -> TestServer {
        build_test_server_with_key(name, None)
    }

    /// A server whose TMDB service holds an in-memory stand-in credential.
    /// Tests use it only for paths that validate before any network call, so
    /// the value is never sent anywhere.
    fn build_test_server_with_key(name: &str, tmdb_key: Option<&str>) -> TestServer {
        build_test_server_inner(name, tmdb_key, None, None)
    }

    /// A server whose Stremio service answers through a mock upstream, so
    /// the nine Stremio commands run end to end without any network.
    fn build_stremio_test_server(
        name: &str,
        upstream: crate::stremio::mock::MockStremioUpstream,
    ) -> TestServer {
        build_test_server_inner(
            name,
            None,
            Some(std::sync::Arc::new(upstream)
                as std::sync::Arc<
                    dyn crate::stremio::service::StremioUpstream,
                >),
            None,
        )
    }

    /// A server whose TMDB service answers through a local stand-in, so key
    /// validation runs end to end without the network.
    fn build_test_server_with_tmdb(name: &str, tmdb_base_url: &str) -> TestServer {
        build_test_server_inner(name, None, None, Some(tmdb_base_url))
    }

    fn build_test_server_inner(
        name: &str,
        tmdb_key: Option<&str>,
        stremio_upstream: Option<std::sync::Arc<dyn crate::stremio::service::StremioUpstream>>,
        tmdb_base_url: Option<&str>,
    ) -> TestServer {
        let root = std::env::temp_dir().join(format!(
            "marquee-self-hosted-test-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let dist = root.join("dist");
        std::fs::create_dir_all(dist.join("assets")).expect("dist dir");
        std::fs::write(dist.join("index.html"), "<html>shell</html>").expect("index");
        std::fs::write(dist.join("assets/app.js"), "console.log(1);").expect("asset");

        let db = crate::db::Db::open_in_memory().expect("memory db");
        let images =
            crate::image_cache::ImageCache::new(root.join("images"), "0.1.0").expect("images");
        let mut app_state = crate::state::AppState::new(db, images, "0.1.0").expect("app state");
        if let Some(upstream) = stremio_upstream {
            let db = app_state.db.clone();
            let version = app_state.version;
            app_state.stremio =
                crate::stremio::service::StremioService::new_for_tests(db, version, upstream);
        }
        let host_key = tmdb_key.map(|key| {
            crate::security::keyring::Credential::from_key(key).expect("test credential")
        });
        app_state = app_state.with_host_tmdb_key(host_key);
        if let Some(base_url) = tmdb_base_url {
            app_state.tmdb = app_state
                .tmdb
                .with_base_url(base_url)
                .expect("tmdb test base url");
        }
        let app = Arc::new(app_state);
        let state = ServerState {
            app: Arc::clone(&app),
            dist_dir: dist,
        };
        let router = router(
            state,
            FrontProxyConfig::from_secret(Some(TEST_PROOF.to_string())),
        );
        TestServer { router, root, app }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn authed(builder: axum::http::request::Builder) -> HttpRequest<TestBody> {
        authed_as("alice", builder)
    }

    fn authed_as(subject: &str, builder: axum::http::request::Builder) -> HttpRequest<TestBody> {
        builder
            .header(front_proxy::PROOF_HEADER, TEST_PROOF)
            .header(front_proxy::REMOTE_USER_HEADER, subject)
            .body(TestBody::empty())
            .expect("request")
    }

    fn invoke_request(payload: &str) -> HttpRequest<TestBody> {
        invoke_request_as("alice", payload)
    }

    fn invoke_request_as(subject: &str, payload: &str) -> HttpRequest<TestBody> {
        HttpRequest::builder()
            .method(Method::POST)
            .uri("/api/invoke")
            .header(header::CONTENT_TYPE, "application/json")
            .header(front_proxy::PROOF_HEADER, TEST_PROOF)
            .header(front_proxy::REMOTE_USER_HEADER, subject)
            .body(TestBody::from(payload.to_string()))
            .expect("request")
    }

    async fn body_text(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        String::from_utf8_lossy(bytes.as_ref()).to_string()
    }

    async fn invoke_json(
        server: &TestServer,
        subject: &str,
        payload: &str,
    ) -> (StatusCode, serde_json::Value) {
        let response = server
            .router
            .clone()
            .oneshot(invoke_request_as(subject, payload))
            .await
            .expect("response");
        let status = response.status();
        let text = body_text(response).await;
        let value =
            serde_json::from_str(&text).unwrap_or_else(|_| serde_json::json!({ "raw": text }));
        (status, value)
    }

    /// Seed one shared series title the way the scoped tests do, and return
    /// its boundary id. Title metadata is global; user rows stay scoped.
    fn seed_series_title(server: &TestServer) -> String {
        server
            .app
            .db
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO titles (kind, title, sort_title, fetched_at, updated_at)
                     VALUES ('series', 'Scoped Show', 'scoped show', 0, 0)",
                    [],
                )?;
                let title_id = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO external_ids
                       (title_id, source, external_id, kind, is_primary, updated_at)
                     VALUES (?1, 'tmdb', '900', 'tv', 1, 0)",
                    [title_id],
                )?;
                Ok(())
            })
            .expect("seed series title");
        "tmdb:tv:900".to_string()
    }

    #[tokio::test]
    async fn invoke_without_proof_is_rejected() {
        let server = build_test_server("no-proof");
        let request = HttpRequest::builder()
            .method(Method::POST)
            .uri("/api/invoke")
            .header(header::CONTENT_TYPE, "application/json")
            .body(TestBody::from(r#"{"command":"bootstrap","args":{}}"#))
            .expect("request");
        let response = server
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn bootstrap_dispatch_returns_the_boot_payload() {
        let server = build_test_server("bootstrap");
        let response = server
            .router
            .clone()
            .oneshot(invoke_request(r#"{"command":"bootstrap","args":{}}"#))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let text = body_text(response).await;
        assert!(
            text.contains("\"schemaVersion\""),
            "unexpected body: {text}"
        );
        assert!(text.contains("\"settings\""), "unexpected body: {text}");
    }

    #[tokio::test]
    async fn settings_get_dispatch_returns_defaults() {
        let server = build_test_server("settings");
        let response = server
            .router
            .clone()
            .oneshot(invoke_request(r#"{"command":"settings_get","args":{}}"#))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let text = body_text(response).await;
        assert!(
            text.contains("\"region\":\"US\""),
            "unexpected body: {text}"
        );
    }

    #[tokio::test]
    async fn library_list_dispatch_returns_a_list() {
        let server = build_test_server("library");
        let response = server
            .router
            .clone()
            .oneshot(invoke_request(
                r#"{"command":"library_list","args":{"input":null}}"#,
            ))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let text = body_text(response).await;
        assert_eq!(text.trim(), "[]");
    }

    #[tokio::test]
    async fn unimplemented_command_returns_not_implemented() {
        let server = build_test_server("unknown");
        let response = server
            .router
            .clone()
            .oneshot(invoke_request(
                r#"{"command":"fork_registry_preview","args":{"source":"https://example.com/registry.json"}}"#,
            ))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
        let text = body_text(response).await;
        assert!(text.contains("NOT_IMPLEMENTED"), "unexpected body: {text}");
        assert!(text.contains("diagnosticsId"), "unexpected body: {text}");
    }

    const PUBLIC_DOMAIN_TITLE: &str = "builtin:night-of-the-living-dead-1968";

    fn public_domain_payload() -> String {
        format!(r#"{{"command":"player_source","args":{{"titleId":"{PUBLIC_DOMAIN_TITLE}"}}}}"#)
    }

    #[tokio::test]
    async fn player_source_returns_the_public_domain_plan() {
        let server = build_test_server("player-source");
        let (status, plan) = invoke_json(&server, "alice", &public_domain_payload()).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {plan}");
        assert_eq!(plan["titleId"], serde_json::json!(PUBLIC_DOMAIN_TITLE));
        assert_eq!(plan["title"], serde_json::json!("Night of the Living Dead"));
        assert_eq!(plan["year"], serde_json::json!(1968));
        assert_eq!(plan["kind"], serde_json::json!("mp4"));
        assert_eq!(plan["durationSec"], serde_json::json!(5717));
        assert_eq!(plan["defaultVariantId"], serde_json::json!("original"));
        let variants = plan["variants"].as_array().expect("variants");
        assert_eq!(variants.len(), 1);
        assert_eq!(variants[0]["id"], serde_json::json!("original"));
        assert_eq!(variants[0]["decoder"], serde_json::json!("web"));
        assert_eq!(variants[0]["url"], plan["url"]);
        let url = plan["url"].as_str().expect("plan url");
        assert!(url.starts_with("https://archive.org/download/"));
        assert!(plan["licenseLabel"]
            .as_str()
            .expect("license label")
            .contains("Public domain"));
        assert!(plan.get("playSessionId").is_none());
        assert!(plan.get("serverId").is_none());
    }

    #[tokio::test]
    async fn player_source_plan_carries_no_upstream_token() {
        let server = build_test_server("player-source-token");
        let response = server
            .router
            .clone()
            .oneshot(invoke_request(&public_domain_payload()))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let text = body_text(response).await;
        let lower = text.to_ascii_lowercase();
        for needle in [
            "token",
            "api_key",
            "apikey",
            "access_token",
            "authorization",
            "secret",
            "password",
        ] {
            assert!(
                !lower.contains(needle),
                "a returned plan must not carry {needle}: {text}"
            );
        }
        let plan: serde_json::Value = serde_json::from_str(&text).expect("plan json");
        let urls = std::iter::once(&plan["url"]).chain(
            plan["variants"]
                .as_array()
                .expect("variants")
                .iter()
                .map(|variant| &variant["url"]),
        );
        for raw in urls {
            let parsed = url::Url::parse(raw.as_str().expect("url")).expect("valid url");
            assert!(parsed.username().is_empty(), "no userinfo in {parsed}");
            assert!(parsed.password().is_none(), "no password in {parsed}");
            assert!(parsed.query().is_none(), "no query string in {parsed}");
        }
    }

    #[tokio::test]
    async fn player_source_requires_a_title_id() {
        let server = build_test_server("player-source-input");
        for payload in [
            r#"{"command":"player_source","args":{}}"#,
            r#"{"command":"player_source","args":{"titleId":null}}"#,
            r#"{"command":"player_source","args":{"titleId":"   "}}"#,
            r#"{"command":"player_source","args":{"titleId":42}}"#,
        ] {
            let (status, value) = invoke_json(&server, "alice", payload).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "{payload} must be a validation error: {value}"
            );
            assert_eq!(value["code"], serde_json::json!("VALIDATION"));
        }
    }

    #[tokio::test]
    async fn player_source_refuses_a_missing_or_reserved_subject() {
        let server = build_test_server("player-source-subject");
        for subject in ["   ", crate::db::scoped::MAINTENANCE_SUBJECT] {
            let (status, value) = invoke_json(&server, subject, &public_domain_payload()).await;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "subject {subject:?} must be refused: {value}"
            );
            assert_eq!(value["code"], serde_json::json!("UNAUTHORIZED"));
        }
    }

    #[tokio::test]
    async fn player_source_rejects_an_unknown_title() {
        let server = build_test_server("player-source-unknown");
        let (status, value) = invoke_json(
            &server,
            "alice",
            r#"{"command":"player_source","args":{"titleId":"builtin:not-a-source"}}"#,
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(value["code"], serde_json::json!("PLAYBACK_REJECTED"));
        assert!(value["diagnosticsId"].is_string());
    }

    #[tokio::test]
    async fn role_commands_are_not_on_the_web_surface() {
        let server = build_test_server("role-web");
        for command in ["user_set_role", "console_set_role", "set_owner"] {
            let payload = format!(r#"{{"command":"{command}","args":{{}}}}"#);
            let response = server
                .router
                .clone()
                .oneshot(invoke_request(&payload))
                .await
                .expect("response");
            assert_eq!(
                response.status(),
                StatusCode::NOT_IMPLEMENTED,
                "{command} must stay console only"
            );
        }
    }

    #[tokio::test]
    async fn settings_written_by_one_subject_are_not_visible_to_another() {
        let server = build_test_server("settings-scope");
        let update = r#"{"command":"settings_update","args":{"patch":{"region":"GB"}}}"#;
        let response = server
            .router
            .clone()
            .oneshot(invoke_request_as("alice", update))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);

        let read = r#"{"command":"settings_get","args":{}}"#;
        let response = server
            .router
            .clone()
            .oneshot(invoke_request_as("bob", read))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let text = body_text(response).await;
        assert!(
            text.contains("\"region\":\"US\""),
            "unexpected body: {text}"
        );

        let response = server
            .router
            .clone()
            .oneshot(invoke_request_as("alice", read))
            .await
            .expect("response");
        let text = body_text(response).await;
        assert!(
            text.contains("\"region\":\"GB\""),
            "unexpected body: {text}"
        );
    }

    #[tokio::test]
    async fn spa_fallback_serves_index_for_a_client_route() {
        let server = build_test_server("spa");
        let request = authed(HttpRequest::builder().uri("/watch/some-title"));
        let response = server
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let text = body_text(response).await;
        assert_eq!(text, "<html>shell</html>");
    }

    #[tokio::test]
    async fn missing_asset_returns_not_found() {
        let server = build_test_server("asset-404");
        let request = authed(HttpRequest::builder().uri("/assets/missing.js"));
        let response = server
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn static_file_requires_proof_too() {
        let server = build_test_server("static-proof");
        let request = HttpRequest::builder()
            .uri("/assets/app.js")
            .body(TestBody::empty())
            .expect("request");
        let response = server
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn pwa_manifest_and_icons_are_served_with_their_types_behind_the_proxy_only() {
        let server = build_test_server("pwa-assets");
        let dist = server.root.join("dist");
        std::fs::create_dir_all(dist.join("icons")).expect("icons dir");
        std::fs::write(dist.join("manifest.webmanifest"), r#"{"name":"Marquee"}"#)
            .expect("manifest");
        std::fs::write(dist.join("icons/icon-192.png"), b"\x89PNG\r\n\x1a\n").expect("png");
        std::fs::write(dist.join("favicon.svg"), "<svg/>").expect("svg");
        std::fs::write(dist.join("favicon.ico"), [0u8, 0, 1, 0]).expect("ico");
        let cases = [
            ("/manifest.webmanifest", "application/manifest+json"),
            ("/icons/icon-192.png", "image/png"),
            ("/favicon.svg", "image/svg+xml"),
            ("/favicon.ico", "image/x-icon"),
        ];
        for (path, content_type) in cases {
            let response = server
                .router
                .clone()
                .oneshot(authed(HttpRequest::builder().uri(path)))
                .await
                .expect("response");
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            assert_eq!(
                response.headers().get(header::CONTENT_TYPE).expect("type"),
                content_type,
                "{path}"
            );

            let anonymous = HttpRequest::builder()
                .uri(path)
                .body(TestBody::empty())
                .expect("request");
            let response = server
                .router
                .clone()
                .oneshot(anonymous)
                .await
                .expect("response");
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");

            let user_without_proof = HttpRequest::builder()
                .uri(path)
                .header(front_proxy::REMOTE_USER_HEADER, "alice")
                .body(TestBody::empty())
                .expect("request");
            let response = server
                .router
                .clone()
                .oneshot(user_without_proof)
                .await
                .expect("response");
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
        }
    }

    #[tokio::test]
    async fn catalogue_commands_refuse_a_missing_or_reserved_subject() {
        let server = build_test_server("catalogue-subject");
        let commands = [
            r#"{"command":"catalog_home","args":{}}"#,
            r#"{"command":"catalog_search","args":{"input":{"query":"fight"}}}"#,
            r#"{"command":"catalog_browse","args":{"input":{"kind":"movie"}}}"#,
            r#"{"command":"calendar","args":{"input":{}}}"#,
            r#"{"command":"providers_list","args":{}}"#,
            r#"{"command":"title_detail","args":{"input":{"id":"tmdb:movie:550"}}}"#,
            r#"{"command":"season_detail","args":{"input":{"titleId":"tmdb:tv:1","season":1}}}"#,
        ];
        for subject in ["   ", crate::db::scoped::MAINTENANCE_SUBJECT] {
            for payload in commands {
                let response = server
                    .router
                    .clone()
                    .oneshot(invoke_request_as(subject, payload))
                    .await
                    .expect("response");
                assert_eq!(
                    response.status(),
                    StatusCode::UNAUTHORIZED,
                    "subject {subject:?} must be refused for {payload}"
                );
            }
        }
    }

    #[tokio::test]
    async fn catalog_home_without_a_tmdb_key_answers_no_tmdb_key() {
        let server = build_test_server("catalog-home-key");
        let response = server
            .router
            .clone()
            .oneshot(invoke_request(r#"{"command":"catalog_home","args":{}}"#))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let text = body_text(response).await;
        assert!(text.contains("NO_TMDB_KEY"), "unexpected body: {text}");
    }

    #[tokio::test]
    async fn catalog_search_with_an_empty_query_returns_an_empty_page() {
        let server = build_test_server("catalog-search-empty");
        let response = server
            .router
            .clone()
            .oneshot(invoke_request(
                r#"{"command":"catalog_search","args":{"input":{"query":"   "}}}"#,
            ))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let text = body_text(response).await;
        assert!(
            text.contains("\"totalResults\":0"),
            "unexpected body: {text}"
        );
        assert!(text.contains("\"items\":[]"), "unexpected body: {text}");
    }

    #[tokio::test]
    async fn catalog_search_without_a_tmdb_key_answers_no_tmdb_key() {
        let server = build_test_server("catalog-search-key");
        let response = server
            .router
            .clone()
            .oneshot(invoke_request(
                r#"{"command":"catalog_search","args":{"input":{"query":"fight"}}}"#,
            ))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let text = body_text(response).await;
        assert!(text.contains("NO_TMDB_KEY"), "unexpected body: {text}");
    }

    #[tokio::test]
    async fn title_detail_requires_an_input() {
        let server = build_test_server("title-detail-input");
        let response = server
            .router
            .clone()
            .oneshot(invoke_request(r#"{"command":"title_detail","args":{}}"#))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let text = body_text(response).await;
        assert!(text.contains("VALIDATION"), "unexpected body: {text}");
    }

    #[tokio::test]
    async fn title_detail_without_a_tmdb_key_answers_no_tmdb_key() {
        let server = build_test_server("title-detail-key");
        let response = server
            .router
            .clone()
            .oneshot(invoke_request(
                r#"{"command":"title_detail","args":{"input":{"id":"tmdb:movie:550"}}}"#,
            ))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let text = body_text(response).await;
        assert!(text.contains("NO_TMDB_KEY"), "unexpected body: {text}");
    }

    #[tokio::test]
    async fn season_detail_rejects_a_negative_season() {
        let server = build_test_server("season-detail-negative");
        let response = server
            .router
            .clone()
            .oneshot(invoke_request(
                r#"{"command":"season_detail","args":{"input":{"titleId":"tmdb:tv:1","season":-1}}}"#,
            ))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let text = body_text(response).await;
        assert!(text.contains("VALIDATION"), "unexpected body: {text}");
    }

    #[tokio::test]
    async fn season_detail_requires_an_input() {
        let server = build_test_server("season-detail-input");
        let response = server
            .router
            .clone()
            .oneshot(invoke_request(r#"{"command":"season_detail","args":{}}"#))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let text = body_text(response).await;
        assert!(text.contains("VALIDATION"), "unexpected body: {text}");
    }

    #[tokio::test]
    async fn season_detail_without_a_tmdb_key_answers_no_tmdb_key() {
        let server = build_test_server("season-detail-key");
        let response = server
            .router
            .clone()
            .oneshot(invoke_request(
                r#"{"command":"season_detail","args":{"input":{"titleId":"tmdb:tv:1","season":1}}}"#,
            ))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let text = body_text(response).await;
        assert!(text.contains("NO_TMDB_KEY"), "unexpected body: {text}");
    }

    #[tokio::test]
    async fn catalog_browse_requires_an_input() {
        let server = build_test_server("browse-input");
        let response = server
            .router
            .clone()
            .oneshot(invoke_request(r#"{"command":"catalog_browse","args":{}}"#))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let text = body_text(response).await;
        assert!(text.contains("VALIDATION"), "unexpected body: {text}");
    }

    #[tokio::test]
    async fn catalog_browse_without_a_tmdb_key_answers_no_tmdb_key() {
        let server = build_test_server("browse-key");
        let response = server
            .router
            .clone()
            .oneshot(invoke_request(
                r#"{"command":"catalog_browse","args":{"input":{"kind":"movie"}}}"#,
            ))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let text = body_text(response).await;
        assert!(text.contains("NO_TMDB_KEY"), "unexpected body: {text}");
    }

    #[tokio::test]
    async fn catalog_browse_rejects_an_unknown_kind_before_any_tmdb_call() {
        let server = build_test_server_with_key("browse-kind", Some("not-a-real-tmdb-key"));
        let response = server
            .router
            .clone()
            .oneshot(invoke_request(
                r#"{"command":"catalog_browse","args":{"input":{"kind":"book"}}}"#,
            ))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let text = body_text(response).await;
        assert!(text.contains("VALIDATION"), "unexpected body: {text}");
    }

    #[tokio::test]
    async fn catalog_browse_rejects_an_unknown_service_before_any_tmdb_call() {
        let server = build_test_server_with_key("browse-service", Some("not-a-real-tmdb-key"));
        let response = server
            .router
            .clone()
            .oneshot(invoke_request(
                r#"{"command":"catalog_browse","args":{"input":{"kind":"movie","service":"unknown-service"}}}"#,
            ))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let text = body_text(response).await;
        assert!(text.contains("VALIDATION"), "unexpected body: {text}");
    }

    #[tokio::test]
    async fn providers_list_returns_the_registry_with_the_callers_subscriptions() {
        let server = build_test_server("providers");
        let update =
            r#"{"command":"settings_update","args":{"patch":{"subscribedProviders":["netflix"]}}}"#;
        let response = server
            .router
            .clone()
            .oneshot(invoke_request_as("alice", update))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);

        let read = r#"{"command":"providers_list","args":{}}"#;
        let response = server
            .router
            .clone()
            .oneshot(invoke_request_as("alice", read))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let providers: Vec<serde_json::Value> =
            serde_json::from_str(&body_text(response).await).expect("providers json");
        let netflix = providers
            .iter()
            .find(|provider| provider["slug"] == "netflix")
            .expect("netflix in the registry");
        assert_eq!(netflix["enabled"], serde_json::json!(true));

        let response = server
            .router
            .clone()
            .oneshot(invoke_request_as("bob", read))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let providers: Vec<serde_json::Value> =
            serde_json::from_str(&body_text(response).await).expect("providers json");
        let netflix = providers
            .iter()
            .find(|provider| provider["slug"] == "netflix")
            .expect("netflix in the registry");
        assert_eq!(
            netflix["enabled"],
            serde_json::json!(false),
            "another user's subscription must not leak"
        );
    }

    #[tokio::test]
    async fn calendar_requires_an_input() {
        let server = build_test_server("calendar-input");
        let response = server
            .router
            .clone()
            .oneshot(invoke_request(r#"{"command":"calendar","args":{}}"#))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let text = body_text(response).await;
        assert!(text.contains("VALIDATION"), "unexpected body: {text}");
    }

    #[tokio::test]
    async fn calendar_without_a_tmdb_key_answers_no_tmdb_key() {
        let server = build_test_server("calendar-key");
        let response = server
            .router
            .clone()
            .oneshot(invoke_request(
                r#"{"command":"calendar","args":{"input":{}}}"#,
            ))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let text = body_text(response).await;
        assert!(text.contains("NO_TMDB_KEY"), "unexpected body: {text}");
    }

    #[tokio::test]
    async fn calendar_with_no_library_series_returns_an_empty_window() {
        let server = build_test_server_with_key("calendar-empty", Some("not-a-real-tmdb-key"));
        let response = server
            .router
            .clone()
            .oneshot(invoke_request(
                r#"{"command":"calendar","args":{"input":{"from":"2026-11-21","to":"2026-11-27"}}}"#,
            ))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let payload: serde_json::Value =
            serde_json::from_str(&body_text(response).await).expect("calendar json");
        assert_eq!(payload["entries"], serde_json::json!([]));
        assert_eq!(payload["fromDate"], serde_json::json!("2026-11-21"));
        assert_eq!(payload["toDate"], serde_json::json!("2026-11-27"));
        assert_eq!(payload["source"], serde_json::json!("TMDB"));
        assert_eq!(payload["demo"], serde_json::json!(false));
    }

    #[tokio::test]
    async fn state_write_commands_refuse_a_missing_or_reserved_subject() {
        let server = build_test_server("state-write-subject");
        let commands = [
            r#"{"command":"library_upsert","args":{"input":{"titleId":"tmdb:tv:900","status":"watching"}}}"#,
            r#"{"command":"library_remove","args":{"titleId":"tmdb:tv:900"}}"#,
            r#"{"command":"progress_set","args":{"input":{"titleId":"tmdb:tv:900","positionSec":10,"durationSec":100}}}"#,
            r#"{"command":"history_clear","args":{}}"#,
        ];
        for subject in ["   ", crate::db::scoped::MAINTENANCE_SUBJECT] {
            for payload in commands {
                let (status, value) = invoke_json(&server, subject, payload).await;
                assert_eq!(
                    status,
                    StatusCode::UNAUTHORIZED,
                    "subject {subject:?} must be refused for {payload}: {value}"
                );
            }
        }
    }

    #[tokio::test]
    async fn library_upsert_is_scoped_and_unknown_titles_answer_not_found() {
        let server = build_test_server("library-upsert-scope");
        let _boundary = seed_series_title(&server);

        // A tenant or user id in the body must never select the target.
        let alice_upsert = r#"{"command":"library_upsert","args":{"input":{"titleId":"tmdb:tv:900","status":"watching","rating":9,"favorite":true,"notes":"Alice note","tenantId":999,"userId":999}}}"#;
        let (status, entry) = invoke_json(&server, "alice", alice_upsert).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {entry}");
        assert_eq!(entry["titleId"], serde_json::json!("tmdb:tv:900"));
        assert_eq!(entry["status"], serde_json::json!("watching"));
        assert_eq!(entry["rating"], serde_json::json!(9.0));
        assert_eq!(entry["favorite"], serde_json::json!(true));
        assert_eq!(entry["notes"], serde_json::json!("Alice note"));

        let list = r#"{"command":"library_list","args":{"input":null}}"#;
        let (status, entries) = invoke_json(&server, "alice", list).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(entries.as_array().expect("list").len(), 1);
        assert_eq!(entries[0]["status"], serde_json::json!("watching"));

        let (status, entries) = invoke_json(&server, "bob", list).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(entries.as_array().expect("list").len(), 0);

        // Bob writes his own row for the same global title. Alice is unchanged.
        let bob_upsert = r#"{"command":"library_upsert","args":{"input":{"titleId":"tmdb:tv:900","status":"planned","rating":1}}}"#;
        let (status, _) = invoke_json(&server, "bob", bob_upsert).await;
        assert_eq!(status, StatusCode::OK);
        let (status, entries) = invoke_json(&server, "alice", list).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(entries[0]["status"], serde_json::json!("watching"));
        assert_eq!(entries[0]["rating"], serde_json::json!(9.0));

        // An unknown title answers as not found and writes nothing.
        let unknown = r#"{"command":"library_upsert","args":{"input":{"titleId":"tmdb:tv:404404","status":"watching"}}}"#;
        let (status, value) = invoke_json(&server, "bob", unknown).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "unexpected body: {value}");
        assert_eq!(value["code"], serde_json::json!("NOT_FOUND"));
        let (status, entries) = invoke_json(&server, "bob", list).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(entries.as_array().expect("list").len(), 1);
        assert_eq!(entries[0]["status"], serde_json::json!("planned"));
    }

    #[tokio::test]
    async fn library_upsert_requires_an_input_and_valid_values() {
        let server = build_test_server("library-upsert-input");
        let payloads = [
            r#"{"command":"library_upsert","args":{}}"#,
            r#"{"command":"library_upsert","args":{"input":null}}"#,
            r#"{"command":"library_upsert","args":{"input":{"titleId":"tmdb:tv:900"}}}"#,
            r#"{"command":"library_upsert","args":{"input":{"titleId":"tmdb:tv:900","status":"bogus"}}}"#,
            r#"{"command":"library_upsert","args":{"input":{"titleId":"tmdb:tv:900","status":"watching","rating":11}}}"#,
        ];
        for payload in payloads {
            let (status, value) = invoke_json(&server, "alice", payload).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "{payload} must be a validation error: {value}"
            );
            assert_eq!(value["code"], serde_json::json!("VALIDATION"));
        }
    }

    #[tokio::test]
    async fn library_remove_is_scoped_and_cross_tenant_answers_not_found() {
        let server = build_test_server("library-remove-scope");
        let _boundary = seed_series_title(&server);
        let upsert = r#"{"command":"library_upsert","args":{"input":{"titleId":"tmdb:tv:900","status":"watching"}}}"#;
        let (status, _) = invoke_json(&server, "alice", upsert).await;
        assert_eq!(status, StatusCode::OK);

        let list = r#"{"command":"library_list","args":{"input":null}}"#;
        let remove = r#"{"command":"library_remove","args":{"titleId":"tmdb:tv:900"}}"#;
        let (status, value) = invoke_json(&server, "bob", remove).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "unexpected body: {value}");
        assert_eq!(value["code"], serde_json::json!("NOT_FOUND"));
        let (status, entries) = invoke_json(&server, "alice", list).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            entries.as_array().expect("list").len(),
            1,
            "alice keeps her row after bob remove attempt"
        );

        for payload in [
            r#"{"command":"library_remove","args":{}}"#,
            r#"{"command":"library_remove","args":{"titleId":""}}"#,
            r#"{"command":"library_remove","args":{"titleId":123}}"#,
        ] {
            let (status, value) = invoke_json(&server, "alice", payload).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "{payload} must be a validation error: {value}"
            );
            assert_eq!(value["code"], serde_json::json!("VALIDATION"));
        }

        let (status, value) = invoke_json(&server, "alice", remove).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {value}");
        assert_eq!(value, serde_json::Value::Null);
        let (status, entries) = invoke_json(&server, "alice", list).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(entries.as_array().expect("list").len(), 0);

        let (status, value) = invoke_json(&server, "alice", remove).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "unexpected body: {value}");
        assert_eq!(value["code"], serde_json::json!("NOT_FOUND"));
    }

    #[tokio::test]
    async fn progress_set_is_scoped_and_unknown_titles_answer_not_found() {
        let server = build_test_server("progress-scope");
        let _boundary = seed_series_title(&server);

        let alice_set = r#"{"command":"progress_set","args":{"input":{"titleId":"tmdb:tv:900","positionSec":30,"durationSec":100,"completed":false,"tenantId":999}}}"#;
        let (status, progress) = invoke_json(&server, "alice", alice_set).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {progress}");
        assert_eq!(progress["positionSec"], serde_json::json!(30));
        assert_eq!(progress["durationSec"], serde_json::json!(100));
        assert_eq!(progress["percent"], serde_json::json!(30));

        let bob_set = r#"{"command":"progress_set","args":{"input":{"titleId":"tmdb:tv:900","positionSec":90,"durationSec":100,"completed":false}}}"#;
        let (status, _) = invoke_json(&server, "bob", bob_set).await;
        assert_eq!(status, StatusCode::OK);

        let continue_list = r#"{"command":"continue_list","args":{"input":null}}"#;
        let (status, entries) = invoke_json(&server, "alice", continue_list).await;
        assert_eq!(status, StatusCode::OK);
        let entries = entries.as_array().expect("continue list");
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0]["progress"]["percent"],
            serde_json::json!(30),
            "bob progress must not change alice progress"
        );

        let (status, entries) = invoke_json(&server, "bob", continue_list).await;
        assert_eq!(status, StatusCode::OK);
        let entries = entries.as_array().expect("continue list");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["progress"]["percent"], serde_json::json!(90));

        let unknown = r#"{"command":"progress_set","args":{"input":{"titleId":"tmdb:tv:404404","positionSec":10,"durationSec":100}}}"#;
        let (status, value) = invoke_json(&server, "bob", unknown).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "unexpected body: {value}");
        assert_eq!(value["code"], serde_json::json!("NOT_FOUND"));

        let (status, entries) = invoke_json(&server, "alice", continue_list).await;
        assert_eq!(status, StatusCode::OK);
        let entries = entries.as_array().expect("continue list");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["progress"]["percent"], serde_json::json!(30));
    }

    #[tokio::test]
    async fn progress_set_requires_an_input_and_non_negative_values() {
        let server = build_test_server("progress-input");
        let payloads = [
            r#"{"command":"progress_set","args":{}}"#,
            r#"{"command":"progress_set","args":{"input":null}}"#,
            r#"{"command":"progress_set","args":{"input":{"titleId":"tmdb:tv:900"}}}"#,
            r#"{"command":"progress_set","args":{"input":{"titleId":"tmdb:tv:900","positionSec":-1,"durationSec":100}}}"#,
            r#"{"command":"progress_set","args":{"input":{"titleId":"tmdb:tv:900","positionSec":10,"durationSec":-1}}}"#,
        ];
        for payload in payloads {
            let (status, value) = invoke_json(&server, "alice", payload).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "{payload} must be a validation error: {value}"
            );
            assert_eq!(value["code"], serde_json::json!("VALIDATION"));
        }
    }

    #[tokio::test]
    async fn history_clear_is_scoped_to_the_caller() {
        let server = build_test_server("history-clear-scope");
        let _boundary = seed_series_title(&server);

        let complete = r#"{"command":"progress_set","args":{"input":{"titleId":"tmdb:tv:900","positionSec":100,"durationSec":100,"completed":true}}}"#;
        let (status, _) = invoke_json(&server, "alice", complete).await;
        assert_eq!(status, StatusCode::OK);

        let history = r#"{"command":"history_list","args":{"input":null}}"#;
        let clear = r#"{"command":"history_clear","args":{}}"#;

        let (status, entries) = invoke_json(&server, "bob", history).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(entries.as_array().expect("history").len(), 0);

        // Bob clearing his own empty history must leave Alice history intact.
        let (status, value) = invoke_json(&server, "bob", clear).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {value}");
        assert_eq!(value["cleared"], serde_json::json!(0));
        let (status, entries) = invoke_json(&server, "alice", history).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(entries.as_array().expect("history").len(), 1);

        let (status, value) = invoke_json(&server, "alice", clear).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {value}");
        assert_eq!(value["cleared"], serde_json::json!(1));
        let (status, entries) = invoke_json(&server, "alice", history).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(entries.as_array().expect("history").len(), 0);

        let (status, value) = invoke_json(&server, "alice", clear).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {value}");
        assert_eq!(value["cleared"], serde_json::json!(0));
    }

    #[tokio::test]
    async fn native_stream_routes_require_the_owner_and_a_known_session() {
        let server = build_test_server("native-stream-owner");
        let request = authed(
            HttpRequest::builder().uri("/native/0123456789abcdef0123456789abcdef/master.m3u8"),
        );
        let response = server
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        let request = HttpRequest::builder()
            .uri("/native/0123456789abcdef0123456789abcdef/master.m3u8")
            .body(TestBody::empty())
            .expect("request");
        let response = server
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn native_input_route_fails_closed_without_a_loopback_peer() {
        let server = build_test_server("native-input-peer");
        let request = HttpRequest::builder()
            .uri("/native-input/0123456789abcdef0123456789abcdef/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/media")
            .body(TestBody::empty())
            .expect("request");
        let response = server
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn player_native_close_is_owner_only_and_never_unknown_ok() {
        let server = build_test_server("native-close");
        let payload = r#"{"command":"player_native_close","args":{"sessionId":"0123456789abcdef0123456789abcdef"}}"#;
        let (status, value) = invoke_json(&server, "alice", payload).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(value["code"], serde_json::json!("NATIVE_SESSION_UNKNOWN"));
    }

    const EXTENSION_CODE_SENTINEL: &str = "CODE_LEAK_SENTINEL";
    const EXTENSION_MANIFEST_SENTINEL: &str = "MANIFEST_LEAK_SENTINEL";
    const EXTENSION_STORAGE_SENTINEL: &str = "STORAGE_LEAK_SENTINEL";

    fn claim_tenant(server: &TestServer, subject: &str) -> i64 {
        server
            .app
            .db
            .with_conn(|conn| crate::db::scoped::resolve_or_claim(conn, subject))
            .expect("claim subject")
            .tenant_id
    }

    /// A valid manifest whose homepage carries the manifest-only sentinel.
    fn extension_manifest(id: &str, name: &str) -> String {
        serde_json::json!({
            "id": id,
            "name": name,
            "version": "1.0.0",
            "apiVersion": "1.1",
            "kind": "provider",
            "entry": "index.js",
            "capabilities": ["catalog", "pstream"],
            "metadata": {
                "description": "A sentinel test provider.",
                "homepage": format!("https://example.com/{EXTENSION_MANIFEST_SENTINEL}")
            },
            "availability": { "regions": ["US"] },
            "stream": { "kinds": ["hls"] },
            "legal": { "kind": "third-party-explicit" },
            "permissions": {
                "network": true,
                "mediaOrigins": ["https://media.example.com"],
                "storageKb": 128
            }
        })
        .to_string()
    }

    /// Code that defines the optional embed stage and carries a body sentinel.
    fn extension_code() -> String {
        format!(
            "const marker = \"{EXTENSION_CODE_SENTINEL}\";\n\
             globalThis.marquee = {{ \"pstream.embed\": async () => null }};"
        )
    }

    fn seed_extension(server: &TestServer, tenant_id: i64, id: &str, name: &str) {
        server
            .app
            .db
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO extensions
                       (tenant_id, id, name, version, api_version, manifest_json, code,
                        code_sha256, trust, enabled, storage_kb, installed_at, updated_at)
                     VALUES (?1, ?2, ?3, '1.0.0', '1.1', ?4, ?5, 'sha256-safe', 'community',
                             1, 128, 100, 200)",
                    rusqlite::params![
                        tenant_id,
                        id,
                        name,
                        extension_manifest(id, name),
                        extension_code().as_bytes()
                    ],
                )?;
                conn.execute(
                    "INSERT INTO extension_storage
                       (tenant_id, extension_id, key, value, value_bytes, updated_at)
                     VALUES (?1, ?2, 'blob', ?3, ?4, 0)",
                    rusqlite::params![
                        tenant_id,
                        id,
                        EXTENSION_STORAGE_SENTINEL.as_bytes(),
                        EXTENSION_STORAGE_SENTINEL.len() as i64
                    ],
                )?;
                Ok(())
            })
            .expect("seed extension");
    }

    /// Install one enabled community pstream package in one tenant whose
    /// resolve returns one header-bearing file row. The manifest, code and
    /// storage carry the existing leak sentinels, and the code would throw if
    /// resolve ran twice or if the embed stage ran at all.
    fn seed_verifiable_extension(server: &TestServer, tenant_id: i64, id: &str) {
        server
            .app
            .db
            .with_conn(|conn| {
                let manifest = serde_json::json!({
                    "id": id,
                    "name": "Verify Pack",
                    "version": "1.0.0",
                    "apiVersion": "1.1",
                    "kind": "provider",
                    "entry": "index.js",
                    "capabilities": ["pstream"],
                    "metadata": {
                        "description": EXTENSION_MANIFEST_SENTINEL,
                        "homepage": "https://example.com/verify"
                    },
                    "availability": { "regions": ["US"] },
                    "stream": { "kinds": ["mp4"] },
                    "legal": { "kind": "third-party-explicit" },
                    "permissions": {
                        "network": true,
                        "mediaOrigins": ["https://media.example.com"],
                        "storageKb": 128
                    }
                })
                .to_string();
                let code = format!(
                    "const marker = \"{EXTENSION_CODE_SENTINEL}\";\n\
                     let calls = 0;\n\
                     globalThis.marquee = {{\n\
                       \"pstream.resolve\": () => {{\n\
                         calls += 1;\n\
                         if (calls > 1) throw new Error(\"RESOLVE_RAN_TWICE\");\n\
                         return {{ streams: [{{ url: \"https://media.example.com/film.mp4\", kind: \"mp4\", headers: {{ referer: \"REFERER_SENTINEL\" }} }}], embeds: [] }};\n\
                       }},\n\
                       \"pstream.embed\": () => {{ throw new Error(\"EMBED_RAN\"); }}\n\
                     }};"
                );
                let sha = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(code.as_bytes()));
                conn.execute(
                    "INSERT INTO extensions
                       (tenant_id, id, name, version, api_version, manifest_json, code,
                        code_sha256, trust, enabled, storage_kb, installed_at, updated_at)
                     VALUES (?1, ?2, 'Verify Pack', '1.0.0', '1.1', ?3, ?4, ?5,
                             'community', 1, 128, 100, 200)",
                    rusqlite::params![tenant_id, id, manifest, code.as_bytes(), sha],
                )?;
                conn.execute(
                    "INSERT INTO extension_storage
                       (tenant_id, extension_id, key, value, value_bytes, updated_at)
                     VALUES (?1, ?2, 'blob', ?3, ?4, 0)",
                    rusqlite::params![
                        tenant_id,
                        id,
                        EXTENSION_STORAGE_SENTINEL.as_bytes(),
                        EXTENSION_STORAGE_SENTINEL.len() as i64
                    ],
                )?;
                Ok::<_, AppError>(())
            })
            .expect("seed verifiable extension");
    }

    /// Install one enabled community pstream package in one tenant whose
    /// resolve returns the given embed links and no streams. The embed URLs
    /// are test constants only.
    fn seed_openable_extension(server: &TestServer, tenant_id: i64, id: &str, embeds: &[&str]) {
        server
            .app
            .db
            .with_conn(|conn| {
                let manifest = extension_manifest(id, "Open Pack");
                let embed_list = embeds
                    .iter()
                    .map(|url| format!("\"{url}\""))
                    .collect::<Vec<_>>()
                    .join(", ");
                let code = format!(
                    "const marker = \"{EXTENSION_CODE_SENTINEL}\";\n\
                     globalThis.marquee = {{\n\
                       \"pstream.resolve\": () => ({{ streams: [], embeds: [{embed_list}] }}),\n\
                       \"pstream.embed\": async () => null\n\
                     }};"
                );
                let sha = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(code.as_bytes()));
                conn.execute(
                    "INSERT INTO extensions
                       (tenant_id, id, name, version, api_version, manifest_json, code,
                        code_sha256, trust, enabled, storage_kb, installed_at, updated_at)
                     VALUES (?1, ?2, 'Open Pack', '1.0.0', '1.1', ?3, ?4, ?5,
                             'community', 1, 128, 100, 200)",
                    rusqlite::params![tenant_id, id, manifest, code.as_bytes(), sha],
                )?;
                conn.execute(
                    "INSERT INTO extension_storage
                       (tenant_id, extension_id, key, value, value_bytes, updated_at)
                     VALUES (?1, ?2, 'blob', ?3, ?4, 0)",
                    rusqlite::params![
                        tenant_id,
                        id,
                        EXTENSION_STORAGE_SENTINEL.as_bytes(),
                        EXTENSION_STORAGE_SENTINEL.len() as i64
                    ],
                )?;
                Ok::<_, AppError>(())
            })
            .expect("seed openable extension");
    }

    fn extension_ids(items: &serde_json::Value) -> Vec<String> {
        items
            .as_array()
            .expect("extension list array")
            .iter()
            .filter_map(|item| item["id"].as_str().map(str::to_string))
            .collect()
    }

    #[tokio::test]
    async fn extension_list_dispatch_is_scoped_per_subject() {
        let server = build_test_server("extension-list-scope");
        let alice_tenant = claim_tenant(&server, "alice");
        let bob_tenant = claim_tenant(&server, "bob");
        seed_extension(&server, alice_tenant, "test.alice.extension", "Alice Pack");
        seed_extension(&server, bob_tenant, "test.bob.extension", "Bob Pack");

        let payload = r#"{"command":"extension_list","args":{}}"#;
        let (status, items) = invoke_json(&server, "alice", payload).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {items}");
        let ids = extension_ids(&items);
        assert!(
            ids.contains(&"test.alice.extension".to_string()),
            "alice must see her own extension: {ids:?}"
        );
        assert!(
            !ids.contains(&"test.bob.extension".to_string()),
            "alice must not see bob's extension: {ids:?}"
        );

        let (status, items) = invoke_json(&server, "bob", payload).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {items}");
        let ids = extension_ids(&items);
        assert!(
            ids.contains(&"test.bob.extension".to_string()),
            "bob must see his own extension: {ids:?}"
        );
        assert!(
            !ids.contains(&"test.alice.extension".to_string()),
            "bob must not see alice's extension: {ids:?}"
        );
    }

    #[tokio::test]
    async fn extension_list_ignores_a_tenant_id_in_the_body() {
        let server = build_test_server("extension-list-body");
        let alice_tenant = claim_tenant(&server, "alice");
        let bob_tenant = claim_tenant(&server, "bob");
        seed_extension(&server, alice_tenant, "test.alice.extension", "Alice Pack");
        seed_extension(&server, bob_tenant, "test.bob.extension", "Bob Pack");

        let payload = format!(
            r#"{{"command":"extension_list","args":{{"tenantId":{alice_tenant},"userId":999}}}}"#
        );
        let (status, items) = invoke_json(&server, "bob", &payload).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {items}");
        let ids = extension_ids(&items);
        assert!(
            ids.contains(&"test.bob.extension".to_string()),
            "bob keeps his own list: {ids:?}"
        );
        assert!(
            !ids.contains(&"test.alice.extension".to_string()),
            "the body must not select alice's tenant: {ids:?}"
        );
    }

    #[tokio::test]
    async fn extension_list_refuses_a_missing_or_reserved_subject() {
        let server = build_test_server("extension-list-subject");
        let payload = r#"{"command":"extension_list","args":{}}"#;
        for subject in ["   ", crate::db::scoped::MAINTENANCE_SUBJECT] {
            let (status, value) = invoke_json(&server, subject, payload).await;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "subject {subject:?} must be refused: {value}"
            );
            assert_eq!(value["code"], serde_json::json!("UNAUTHORIZED"));
        }
    }

    #[tokio::test]
    async fn extension_list_returns_derived_fields_without_code_or_manifest() {
        let server = build_test_server("extension-list-safe");
        let tenant = claim_tenant(&server, "alice");
        seed_extension(&server, tenant, "test.safe.extension", "Safe Pack");

        let payload = r#"{"command":"extension_list","args":{}}"#;
        let (status, items) = invoke_json(&server, "alice", payload).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {items}");
        let list = items.as_array().expect("extension list array");
        let item = list
            .iter()
            .find(|item| item["id"] == serde_json::json!("test.safe.extension"))
            .expect("seeded extension");
        assert_eq!(item["name"], serde_json::json!("Safe Pack"));
        assert_eq!(item["enabled"], serde_json::json!(true));
        assert_eq!(item["trust"], serde_json::json!("community"));
        assert_eq!(item["apiVersion"], serde_json::json!("1.1"));
        assert_eq!(item["storageKb"], serde_json::json!(128));
        assert_eq!(item["codeSha256"], serde_json::json!("sha256-safe"));
        assert_eq!(
            item["capabilities"],
            serde_json::json!(["catalog", "pstream"])
        );
        assert_eq!(item["legalKind"], serde_json::json!("third-party-explicit"));
        assert_eq!(
            item["description"],
            serde_json::json!("A sentinel test provider.")
        );
        assert_eq!(item["embedResolver"], serde_json::json!(true));
        assert!(item.get("code").is_none(), "no code key: {item}");
        assert!(
            item.get("manifestJson").is_none(),
            "no manifestJson key: {item}"
        );

        let text = serde_json::to_string(list).expect("extension json");
        for sentinel in [
            EXTENSION_CODE_SENTINEL,
            EXTENSION_MANIFEST_SENTINEL,
            EXTENSION_STORAGE_SENTINEL,
        ] {
            assert!(
                !text.contains(sentinel),
                "the extension list leaked {sentinel}: {text}"
            );
        }
        let lower = text.to_ascii_lowercase();
        for pattern in [
            "bearer ",
            "authorization",
            "token=",
            "api_key",
            "access_token",
            "refresh_token",
            "secret",
        ] {
            assert!(
                !lower.contains(pattern),
                "the extension list matched token pattern {pattern}: {text}"
            );
        }
    }

    /// A test-only Aether-format pack. It is parsed by the real Aether
    /// importer and runs in the real extension host; its single row carries a
    /// stored referer, so a browser-facing plan must never expose it.
    const AETHER_PLAN_TEST_PACK: &str = r#"{
  "version": "1.0.0",
  "sources": [{
    "id": "app.marquee.aether-plan-test",
    "name": "Aether Plan Test",
    "version": "1.0.0",
    "hosts": ["https://media.example.com"],
    "kinds": ["hls"],
    "code": "globalThis.marquee = { \"pstream.resolve\": function () { return { streams: [{ url: \"https://media.example.com/master.m3u8\", kind: \"hls\", headers: { referer: \"https://media.example.com/REFERER_SENTINEL\" } }], embeds: [] }; } };"
  }]
}"#;

    /// A test-only Aether-format pack whose one row carries a stored referer,
    /// two captions and one embed link. A browser-facing run must keep the row,
    /// caption and embed counts but none of their URLs or headers.
    const AETHER_RUN_TEST_PACK: &str = r#"{
  "version": "1.0.0",
  "sources": [{
    "id": "app.marquee.aether-run-test",
    "name": "Aether Run Test",
    "version": "1.0.0",
    "hosts": ["https://media.example.com"],
    "kinds": ["hls"],
    "code": "globalThis.marquee = { \"pstream.resolve\": function () { return { streams: [{ url: \"https://media.example.com/master.m3u8\", kind: \"hls\", headers: { referer: \"https://media.example.com/REFERER_SENTINEL\" }, captions: [{ url: \"https://media.example.com/en.vtt\", lang: \"en\", label: \"English\" }, { url: \"https://media.example.com/es.vtt\", lang: \"es\", label: \"Spanish\" }], sourceLabel: \"1080p\" }], embeds: [\"https://embed.example.com/watch/RUN_EMBED_SENTINEL\"], embedResolvers: [\"app.marquee.aether-run-test\"] }; } };"
  }]
}"#;

    fn seed_tmdb_movie(server: &TestServer, tmdb_id: i64) {
        server
            .app
            .db
            .with_conn(|conn| {
                let now = crate::db::now_secs();
                conn.execute(
                    "INSERT INTO titles
                       (kind, title, sort_title, year, fetched_at, updated_at)
                     VALUES ('movie', 'Plan Movie', 'plan movie', 2024, ?1, ?1)",
                    [now],
                )?;
                let title_id = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO external_ids
                       (title_id, source, external_id, kind, is_primary, confidence,
                        season_offset, episode_offset, updated_at)
                     VALUES (?1, 'tmdb', ?2, 'movie', 1, 1.0, 0, 0, ?3)",
                    rusqlite::params![title_id, tmdb_id.to_string(), now],
                )?;
                Ok::<_, AppError>(())
            })
            .expect("seed movie title");
    }

    /// Seed one extension into one tenant through the tenant-bound db layer,
    /// using the real Aether pack parser and manifest mapping.
    fn seed_aether_pack(server: &TestServer, tenant_id: i64, text: &str) -> String {
        let (entries, dropped, warnings) =
            crate::ext::aether::parse_pack(text).expect("test pack parses");
        assert_eq!(dropped, 0);
        assert!(warnings.is_empty());
        let (manifest, code) =
            crate::ext::aether::entry_to_manifest(&entries[0]).expect("manifest");
        let sha = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(code.as_bytes()));
        let id = manifest.id.clone();
        server
            .app
            .db
            .with_conn(|conn| {
                crate::db::extensions::install_community(conn, tenant_id, &manifest, &code, &sha)
            })
            .expect("seed aether pack");
        id
    }

    async fn seed_known_hint(server: &TestServer, tenant_id: i64, extension_id: &str) {
        server
            .app
            .extensions
            .seed_verify_hint(
                tenant_id,
                extension_id,
                550,
                "movie",
                0,
                crate::player::PlaybackFormatHint {
                    container: Some("hls".to_string()),
                    video_codec: Some("h264".to_string()),
                    audio_codec: Some("aac".to_string()),
                    confidence: crate::player::FormatConfidence::Known,
                },
            )
            .await;
    }

    fn extension_plan_payload(extension_id: &str) -> String {
        format!(
            r#"{{"command":"extension_plan","args":{{"input":{{"extensionId":"{extension_id}","tmdbId":550,"type":"movie","streamIndex":0}}}}}}"#
        )
    }

    fn extension_verify_payload(extension_id: &str) -> String {
        format!(
            r#"{{"command":"extension_verify","args":{{"input":{{"extensionId":"{extension_id}","tmdbId":550,"type":"movie","season":null,"episode":null,"imdbId":null}}}}}}"#
        )
    }

    fn extension_progress_command_payload(
        command: &str,
        extension_id: &str,
        event: &str,
        position_sec: i64,
        duration_sec: i64,
    ) -> String {
        format!(
            r#"{{"command":"{command}","args":{{"input":{{"extensionId":"{extension_id}","tmdbId":550,"type":"movie","season":null,"episode":null,"event":"{event}","positionSec":{position_sec},"durationSec":{duration_sec},"paused":false}}}}}}"#
        )
    }

    fn extension_progress_payload(
        extension_id: &str,
        event: &str,
        position_sec: i64,
        duration_sec: i64,
    ) -> String {
        extension_progress_command_payload(
            "extension_progress_set",
            extension_id,
            event,
            position_sec,
            duration_sec,
        )
    }

    static SECRET_STORE: std::sync::Once = std::sync::Once::new();

    /// Point the encrypted store at a temp file once per test process. Another
    /// test module may have done this already; init keeps the first path.
    fn ensure_secret_store() {
        SECRET_STORE.call_once(|| {
            let dir =
                std::env::temp_dir().join(format!("marquee-server-tests-{}", std::process::id()));
            let _ = std::fs::create_dir_all(&dir);
            crate::security::keyring::init_secret_store_path(dir.join("marquee-secret-store.json"));
        });
    }

    /// The key tests share one encrypted store file, so they run one at a
    /// time and delete their own subject entries on the way out.
    static TMDB_KEY_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    struct SubjectKeyCleanup(Vec<&'static str>);

    impl Drop for SubjectKeyCleanup {
        fn drop(&mut self) {
            for subject in &self.0 {
                let _ = crate::security::keyring::delete_tmdb_key_for_subject(subject);
            }
        }
    }

    fn tmdb_command(command: &str, args: &str) -> String {
        format!(r#"{{"command":"{command}","args":{args}}}"#)
    }

    struct TmdbMock {
        base_url: String,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for TmdbMock {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    /// A local stand-in for the TMDB API that answers every request with one
    /// status and a JSON body. The URL keeps the /3/ base path the real client
    /// expects, so key validation runs end to end without the network.
    async fn tmdb_mock(status: u16) -> TmdbMock {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind tmdb mock");
        let address = listener.local_addr().expect("tmdb mock address");
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buffer = [0u8; 4096];
                    let _ = stream.read(&mut buffer).await;
                    let body = "{\"images\":{}}";
                    let reason = if status == 200 { "OK" } else { "Unauthorized" };
                    let response = format!(
                        "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        TmdbMock {
            base_url: format!("http://{address}/3/"),
            task,
        }
    }

    #[tokio::test]
    async fn tmdb_key_set_and_clear_are_subject_scoped_and_never_return_the_value() {
        ensure_secret_store();
        let _guard = TMDB_KEY_LOCK.lock().await;
        let _cleanup = SubjectKeyCleanup(vec!["alice-tmdb-key"]);
        let mock = tmdb_mock(200).await;
        let server = build_test_server_with_tmdb("tmdb-key-round-trip", &mock.base_url);
        let _alice = claim_tenant(&server, "alice-tmdb-key");
        const DUMMY: &str = "0123456789abcdef0123456789abcdef";

        let (status, set) = invoke_json(
            &server,
            "alice-tmdb-key",
            &tmdb_command("tmdb_set_key", &format!(r#"{{"key":"{DUMMY}"}}"#)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {set}");
        assert_eq!(set["source"], serde_json::json!("own"));
        assert_eq!(set["kind"], serde_json::json!("api_key"));
        assert!(!set.to_string().contains(DUMMY), "the key came back: {set}");

        // The entry is the caller's own and the bootstrap reports it without
        // ever carrying the value.
        assert_eq!(
            crate::security::keyring::read_tmdb_key_for_subject("alice-tmdb-key")
                .expect("stored key"),
            Some(DUMMY.to_string())
        );
        let (status, boot) = invoke_json(
            &server,
            "alice-tmdb-key",
            r#"{"command":"bootstrap","args":{}}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(boot["tmdbKey"]["source"], serde_json::json!("own"));
        assert_eq!(boot["tmdbKey"]["kind"], serde_json::json!("api_key"));
        assert!(!boot.to_string().contains(DUMMY));

        // A malformed typed key is a validation answer with no value, and it
        // never reaches the network.
        let (status, test) = invoke_json(
            &server,
            "alice-tmdb-key",
            &tmdb_command("tmdb_test_key", r#"{"key":"short"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "unexpected body: {test}");
        assert_eq!(test["code"], serde_json::json!("VALIDATION"));

        // Clearing removes only the caller's entry.
        let (status, clear) = invoke_json(
            &server,
            "alice-tmdb-key",
            &tmdb_command("tmdb_clear_key", "{}"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {clear}");
        assert_eq!(clear["source"], serde_json::json!(null));
        assert_eq!(clear["ownSaved"], serde_json::json!(false));
        assert_eq!(
            crate::security::keyring::read_tmdb_key_for_subject("alice-tmdb-key").expect("read"),
            None
        );
    }

    #[tokio::test]
    async fn tmdb_key_is_isolated_between_subjects_and_tenants() {
        ensure_secret_store();
        let _guard = TMDB_KEY_LOCK.lock().await;
        let _cleanup = SubjectKeyCleanup(vec!["alice-tmdb-iso", "bob-tmdb-iso"]);
        let mock = tmdb_mock(200).await;
        let server = build_test_server_with_tmdb("tmdb-key-isolation", &mock.base_url);
        let alice = claim_tenant(&server, "alice-tmdb-iso");
        let bob = claim_tenant(&server, "bob-tmdb-iso");
        assert_ne!(alice, bob);
        const DUMMY: &str = "0123456789abcdef0123456789abcdef";

        let (status, _) = invoke_json(
            &server,
            "alice-tmdb-iso",
            &tmdb_command("tmdb_set_key", &format!(r#"{{"key":"{DUMMY}"}}"#)),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // Bob, in another tenant, sees no key, and his clear cannot touch hers.
        let (_, boot) = invoke_json(
            &server,
            "bob-tmdb-iso",
            r#"{"command":"bootstrap","args":{}}"#,
        )
        .await;
        assert_eq!(boot["tmdbKey"]["source"], serde_json::json!(null));
        let (status, clear) = invoke_json(
            &server,
            "bob-tmdb-iso",
            &tmdb_command("tmdb_clear_key", "{}"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {clear}");
        assert_eq!(
            crate::security::keyring::read_tmdb_key_for_subject("alice-tmdb-iso")
                .expect("alice key"),
            Some(DUMMY.to_string())
        );
        let (_, boot) = invoke_json(
            &server,
            "alice-tmdb-iso",
            r#"{"command":"bootstrap","args":{}}"#,
        )
        .await;
        assert_eq!(boot["tmdbKey"]["source"], serde_json::json!("own"));
        assert!(!boot.to_string().contains(DUMMY));
    }

    #[tokio::test]
    async fn only_the_owner_changes_the_tmdb_key_for_everyone() {
        ensure_secret_store();
        let server = build_test_server("tmdb-key-everyone");
        claim_tenant(&server, "owner-tmdb-everyone");
        claim_tenant(&server, "member-tmdb-everyone");
        for command in [
            tmdb_command(
                "tmdb_set_key",
                r#"{"key":"0123456789abcdef","forEveryone":true}"#,
            ),
            tmdb_command("tmdb_clear_key", r#"{"forEveryone":true}"#),
        ] {
            let (status, body) = invoke_json(&server, "member-tmdb-everyone", &command).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "unexpected body: {body}");
            assert_eq!(body["code"], serde_json::json!("OWNER_ONLY"));
        }

        for (subject, is_owner) in [
            ("owner-tmdb-everyone", true),
            ("member-tmdb-everyone", false),
        ] {
            let bootstrap = r#"{"command":"bootstrap","args":{}}"#;
            let (_, boot) = invoke_json(&server, subject, bootstrap).await;
            assert_eq!(boot["isOwner"], serde_json::json!(is_owner));
        }
    }

    #[tokio::test]
    async fn tmdb_set_key_refuses_a_key_tmdb_rejects_and_stores_nothing() {
        ensure_secret_store();
        let _guard = TMDB_KEY_LOCK.lock().await;
        let _cleanup = SubjectKeyCleanup(vec!["alice-tmdb-rejected"]);
        let mock = tmdb_mock(401).await;
        let server = build_test_server_with_tmdb("tmdb-key-rejected", &mock.base_url);
        let _alice = claim_tenant(&server, "alice-tmdb-rejected");
        const DUMMY: &str = "0123456789abcdef0123456789abcdef";

        let (status, value) = invoke_json(
            &server,
            "alice-tmdb-rejected",
            &tmdb_command("tmdb_set_key", &format!(r#"{{"key":"{DUMMY}"}}"#)),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "unexpected body: {value}"
        );
        assert_eq!(value["code"], serde_json::json!("TMDB_401"));
        assert!(
            !value.to_string().contains(DUMMY),
            "the key came back: {value}"
        );
        assert_eq!(
            crate::security::keyring::read_tmdb_key_for_subject("alice-tmdb-rejected")
                .expect("read"),
            None,
            "a rejected key must not be stored"
        );
    }

    #[tokio::test]
    async fn tmdb_key_commands_reject_smuggled_fields_and_reserved_subjects() {
        ensure_secret_store();
        let _guard = TMDB_KEY_LOCK.lock().await;
        let _cleanup = SubjectKeyCleanup(vec!["alice-tmdb-args"]);
        let server = build_test_server("tmdb-key-args");
        let _alice = claim_tenant(&server, "alice-tmdb-args");
        const DUMMY: &str = "0123456789abcdef0123456789abcdef";

        let payloads = [
            tmdb_command(
                "tmdb_set_key",
                &format!(r#"{{"key":"{DUMMY}","path":"C:\\media\\key.txt"}}"#),
            ),
            tmdb_command(
                "tmdb_set_key",
                &format!(r#"{{"key":"{DUMMY}","tenantId":2}}"#),
            ),
            tmdb_command(
                "tmdb_set_key",
                &format!(r#"{{"key":"{DUMMY}","url":"https://evil.example/"}}"#),
            ),
            tmdb_command(
                "tmdb_test_key",
                r#"{"key":"short","path":"C:\\media\\key.txt"}"#,
            ),
            tmdb_command("tmdb_clear_key", r#"{"tenantId":2}"#),
        ];
        for payload in payloads {
            let (status, value) = invoke_json(&server, "alice-tmdb-args", &payload).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "{payload} must be rejected: {value}"
            );
            assert_eq!(value["code"], serde_json::json!("VALIDATION"));
            assert!(!value.to_string().contains(DUMMY));
        }
        assert_eq!(
            crate::security::keyring::read_tmdb_key_for_subject("alice-tmdb-args").expect("read"),
            None,
            "a refused payload must write nothing"
        );

        for subject in ["   ", crate::db::scoped::MAINTENANCE_SUBJECT] {
            let (status, value) = invoke_json(
                &server,
                subject,
                &tmdb_command("tmdb_set_key", &format!(r#"{{"key":"{DUMMY}"}}"#)),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "subject {subject:?} must be refused: {value}"
            );
            assert_eq!(value["code"], serde_json::json!("UNAUTHORIZED"));
        }
    }

    #[tokio::test]
    async fn still_unimplemented_commands_stay_not_implemented() {
        let server = build_test_server("extension-501");
        // extension_open, player_source_open and offer_open now run on the
        // web surface. Everything listed here stays at 501 in this slice.
        for command in [
            "fork_registry_preview",
            "fork_registry_import",
            "cloudstream_preview",
            "cloudstream_import",
            "player_native_open",
            "player_native_command",
            "update_feed_probe",
            "image_cache_resolve",
            "image_cache_stats",
        ] {
            let payload = format!(r#"{{"command":"{command}","args":{{}}}}"#);
            let (status, value) = invoke_json(&server, "alice", &payload).await;
            assert_eq!(
                status,
                StatusCode::NOT_IMPLEMENTED,
                "{command} must stay 501 in this slice: {value}"
            );
            assert_eq!(value["code"], serde_json::json!("NOT_IMPLEMENTED"));
        }
    }

    fn browser_check_command(command: &str, args: &str) -> String {
        format!(r#"{{"command":"{command}","args":{args}}}"#)
    }

    fn extension_open_payload(extension_id: &str, embed_index: i64) -> String {
        format!(
            r#"{{"command":"extension_open","args":{{"input":{{"extensionId":"{extension_id}","tmdbId":550,"type":"movie","embedIndex":{embed_index}}}}}}}"#
        )
    }

    #[tokio::test]
    async fn external_open_commands_refuse_a_missing_or_reserved_subject() {
        let server = build_test_server("external-open-subject");
        let payloads = [
            extension_open_payload("test.alice.open", 0),
            format!(
                r#"{{"command":"player_source_open","args":{{"titleId":"{PUBLIC_DOMAIN_TITLE}"}}}}"#
            ),
            r#"{"command":"offer_open","args":{"input":{"titleId":"tmdb:movie:550","providerId":"netflix","offerLink":"https://www.netflix.com/search?q=Fight+Club","kind":"search"}}}"#
                .to_string(),
        ];
        for subject in ["   ", crate::db::scoped::MAINTENANCE_SUBJECT] {
            for payload in &payloads {
                let (status, value) = invoke_json(&server, subject, payload).await;
                assert_eq!(
                    status,
                    StatusCode::UNAUTHORIZED,
                    "subject {subject:?} must be refused for {payload}: {value}"
                );
                assert_eq!(value["code"], serde_json::json!("UNAUTHORIZED"));
            }
        }
        // No front proxy proof at all is refused before dispatch too.
        for payload in &payloads {
            let request = HttpRequest::builder()
                .method(Method::POST)
                .uri("/api/invoke")
                .header(header::CONTENT_TYPE, "application/json")
                .body(TestBody::from(payload.clone()))
                .expect("request");
            let response = server
                .router
                .clone()
                .oneshot(request)
                .await
                .expect("response");
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "an external open without proof must be refused: {payload}"
            );
        }
    }

    #[tokio::test]
    async fn extension_open_resolves_the_embed_by_index_in_the_callers_tenant() {
        let server = build_test_server("extension-open-flow");
        let alice = claim_tenant(&server, "alice");
        let bob = claim_tenant(&server, "bob");
        seed_openable_extension(
            &server,
            alice,
            "test.alice.open",
            &[
                "https://media.example.com/first",
                "https://media.example.com/second",
            ],
        );
        seed_openable_extension(
            &server,
            bob,
            "test.alice.open",
            &["https://media.example.com/bob-only"],
        );

        // The page sends ids and an index only. Rust re-runs the resolve in
        // the caller's tenant and returns the picked row.
        let (status, opened) = invoke_json(
            &server,
            "alice",
            &extension_open_payload("test.alice.open", 1),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {opened}");
        assert_eq!(
            opened["url"],
            serde_json::json!("https://media.example.com/second")
        );
        assert_eq!(
            opened["displayHost"],
            serde_json::json!("media.example.com")
        );
        let wire = opened.to_string();
        assert!(!wire.contains("media.example.com/first"), "{wire}");
        assert!(!wire.contains(EXTENSION_CODE_SENTINEL), "{wire}");
        assert!(!wire.contains(EXTENSION_MANIFEST_SENTINEL), "{wire}");
        assert!(!wire.contains(EXTENSION_STORAGE_SENTINEL), "{wire}");

        // The same id in the other tenant resolves that tenant's own row.
        let (status, opened) = invoke_json(
            &server,
            "bob",
            &extension_open_payload("test.alice.open", 0),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {opened}");
        assert_eq!(
            opened["url"],
            serde_json::json!("https://media.example.com/bob-only")
        );

        // An unknown id and an out of range index answer not found.
        for payload in [
            extension_open_payload("test.missing.open", 0),
            extension_open_payload("test.alice.open", 9),
        ] {
            let (status, value) = invoke_json(&server, "alice", &payload).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{payload}: {value}");
            assert_eq!(value["code"], serde_json::json!("NOT_FOUND"));
            assert!(!value.to_string().contains("media.example.com"), "{value}");
        }
    }

    #[tokio::test]
    async fn extension_open_refuses_a_token_bearing_embed_without_echoing_it() {
        let server = build_test_server("extension-open-token");
        let alice = claim_tenant(&server, "alice");
        let secret = "EMBED_SECRET_SENTINEL";
        seed_openable_extension(
            &server,
            alice,
            "test.alice.token",
            &[&format!("https://media.example.com/watch?token={secret}")],
        );
        seed_openable_extension(
            &server,
            alice,
            "test.alice.encoded",
            &[&format!(
                "https://media.example.com/watch?x=1%26token%3D{secret}"
            )],
        );
        // A non-https embed never survives resolve validation, so the index
        // answers not found instead of an openable link.
        seed_openable_extension(
            &server,
            alice,
            "test.alice.plain",
            &["http://media.example.com/watch"],
        );
        for id in ["test.alice.token", "test.alice.encoded"] {
            let (status, value) =
                invoke_json(&server, "alice", &extension_open_payload(id, 0)).await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{id} must be refused: {value}"
            );
            assert_eq!(value["code"], serde_json::json!("EXT_DENIED"));
            assert!(!value.to_string().contains(secret), "{value}");
            assert!(!value.to_string().contains("media.example.com"), "{value}");
        }
        let (status, value) = invoke_json(
            &server,
            "alice",
            &extension_open_payload("test.alice.plain", 0),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "unexpected body: {value}");
        assert!(!value.to_string().contains("media.example.com"), "{value}");
    }

    #[tokio::test]
    async fn external_open_arguments_refuse_smuggled_fields_at_both_levels() {
        let server = build_test_server("external-open-strict");
        let secret = "SMUGGLED_SECRET_SENTINEL";
        let payloads = [
            // Empty args for all three.
            r#"{"command":"extension_open","args":{}}"#.to_string(),
            r#"{"command":"player_source_open","args":{}}"#.to_string(),
            r#"{"command":"offer_open","args":{}}"#.to_string(),
            // Top level smuggles beside the documented shape.
            r#"{"command":"extension_open","args":{"input":{"extensionId":"test.alice.open","tmdbId":550,"type":"movie","embedIndex":0},"url":"https://evil.example/x"}"#
                .to_string(),
            format!(
                r#"{{"command":"player_source_open","args":{{"titleId":"{PUBLIC_DOMAIN_TITLE}","tenantId":9,"token":"{secret}"}}}}"#
            ),
            r#"{"command":"offer_open","args":{"input":{"titleId":"tmdb:movie:550","providerId":"netflix"},"tenantId":9}}"#
                .to_string(),
            // Nested input smuggles.
            r#"{"command":"extension_open","args":{"input":{"extensionId":"test.alice.open","tmdbId":550,"type":"movie","embedIndex":0,"headers":{"Authorization":"Bearer x"},"path":"D:\\media\\pack.js"}}}"#
                .to_string(),
            r#"{"command":"offer_open","args":{"input":{"titleId":"tmdb:movie:550","providerId":"netflix","token":"abc","subject":"bob"}}}"#
                .to_string(),
            // The desktop flat shape is not the web input shape for
            // extension_open: a bare externalUrl answers validation.
            r#"{"command":"extension_open","args":{"extensionId":"test.alice.open","externalUrl":"https://media.example.com/second"}}"#
                .to_string(),
            // Invalid values.
            r#"{"command":"player_source_open","args":{"titleId":"   "}}"#.to_string(),
            r#"{"command":"offer_open","args":{"input":{"titleId":"tmdb:movie:550","providerId":"netflix","kind":"bogus"}}}"#
                .to_string(),
            extension_open_payload("test.alice.open", -1),
        ];
        for payload in &payloads {
            let (status, value) = invoke_json(&server, "alice", payload).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "{payload} must be refused: {value}"
            );
            assert_eq!(value["code"], serde_json::json!("VALIDATION"));
            assert!(!value.to_string().contains(secret), "{value}");
        }
    }

    #[tokio::test]
    async fn player_source_open_returns_the_builtin_source_page() {
        let server = build_test_server("player-source-open");
        let payload = format!(
            r#"{{"command":"player_source_open","args":{{"titleId":"{PUBLIC_DOMAIN_TITLE}"}}}}"#
        );
        let (status, opened) = invoke_json(&server, "alice", &payload).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {opened}");
        assert_eq!(
            opened["url"],
            serde_json::json!("https://archive.org/details/night-of-the-living-dead-1968_202508")
        );
        assert_eq!(opened["displayHost"], serde_json::json!("archive.org"));
        let wire = opened.to_string();
        let lower = wire.to_ascii_lowercase();
        for needle in ["token", "api_key", "authorization", "secret", "password"] {
            assert!(
                !lower.contains(needle),
                "the answer carries {needle}: {wire}"
            );
        }

        let (status, value) = invoke_json(
            &server,
            "alice",
            r#"{"command":"player_source_open","args":{"titleId":"builtin:not-a-source"}}"#,
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(value["code"], serde_json::json!("PLAYBACK_REJECTED"));
    }

    #[tokio::test]
    async fn offer_open_returns_the_provider_page_and_refuses_token_links() {
        let server = build_test_server("offer-open-flow");
        let secret = "OFFER_SECRET_SENTINEL";

        // A provided provider search link for an uncatalogued title answers
        // the verified search page, exactly as on desktop.
        let search = r#"{"command":"offer_open","args":{"input":{"titleId":"tmdb:movie:550","providerId":"netflix","offerLink":"https://www.netflix.com/search?q=Fight+Club","kind":"search"}}}"#;
        let (status, opened) = invoke_json(&server, "alice", search).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {opened}");
        assert_eq!(
            opened["url"],
            serde_json::json!("https://www.netflix.com/search?q=Fight+Club")
        );
        assert_eq!(opened["provider"], serde_json::json!("netflix"));
        assert_eq!(opened["providerName"], serde_json::json!("Netflix"));
        assert_eq!(opened["kind"], serde_json::json!("search"));
        assert_eq!(opened["displayHost"], serde_json::json!("www.netflix.com"));

        // A catalogued title with no provided link answers the provider
        // search for the stored display name.
        let _boundary = seed_series_title(&server);
        let stored = r#"{"command":"offer_open","args":{"input":{"titleId":"tmdb:tv:900","providerId":"max"}}}"#;
        let (status, opened) = invoke_json(&server, "alice", stored).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {opened}");
        assert_eq!(
            opened["url"],
            serde_json::json!("https://play.max.com/search?q=Scoped+Show")
        );
        assert_eq!(opened["kind"], serde_json::json!("search"));

        // Token-bearing, credential-bearing and non-https provided links
        // are refused, and no refusal echoes the secret or the URL.
        for link in [
            format!("https://www.netflix.com/search?q=x&token={secret}"),
            format!("https://www.netflix.com/search?q=x%26token%3D{secret}"),
            format!("https://www.netflix.com/search?q=x#access_token={secret}"),
            format!("https://user:{secret}@www.netflix.com/search?q=x"),
            "http://www.netflix.com/search?q=x".to_string(),
            "javascript:alert(1)".to_string(),
        ] {
            let payload = format!(
                r#"{{"command":"offer_open","args":{{"input":{{"titleId":"tmdb:movie:550","providerId":"netflix","offerLink":"{link}","kind":"search"}}}}}}"#
            );
            let (status, value) = invoke_json(&server, "alice", &payload).await;
            assert_eq!(
                value["code"],
                serde_json::json!("OFFER_URL_REJECTED"),
                "{link}: {value}"
            );
            assert!(!value.to_string().contains(secret), "{value}");
            assert!(!value.to_string().contains("netflix.com/search"), "{value}");
            assert_ne!(status, StatusCode::OK);
        }

        // An unknown provider and an unknown title without a provided link
        // keep their honest desktop answers.
        let unknown_provider = r#"{"command":"offer_open","args":{"input":{"titleId":"tmdb:movie:550","providerId":"not-a-provider"}}}"#;
        let (status, value) = invoke_json(&server, "alice", unknown_provider).await;
        assert_eq!(
            value["code"],
            serde_json::json!("OFFER_UNAVAILABLE"),
            "{value}"
        );
        assert_ne!(status, StatusCode::OK);

        let unknown_title = r#"{"command":"offer_open","args":{"input":{"titleId":"tmdb:movie:404404","providerId":"netflix"}}}"#;
        let (status, value) = invoke_json(&server, "alice", unknown_title).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "unexpected body: {value}");
        assert_eq!(value["code"], serde_json::json!("NOT_FOUND"));
    }

    /// A mock upstream behind a challenge page. It answers the stream only
    /// when the request carries the one good clearance cookie value.
    fn challenge_upstream() -> crate::jellyfin::mock::MockJellyfin {
        crate::jellyfin::mock::MockJellyfin::start(|request| {
            let cookie = request.headers.get("cookie").cloned().unwrap_or_default();
            if cookie.contains("GOOD_COOKIE_SENTINEL") {
                crate::jellyfin::mock::Reply::bytes(200, "video/mp4", vec![1, 2, 3])
            } else {
                crate::jellyfin::mock::Reply::bytes_with_headers(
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

    /// Register one owned entry and one tenant-bound check handle for it,
    /// the state a confirmed probe leaves behind.
    fn seed_browser_check(
        server: &TestServer,
        tenant_id: i64,
        upstream_url: &reqwest::Url,
    ) -> (String, String) {
        let entry = server
            .app
            .pstream_proxy
            .register_owned(
                crate::ext::pstream_proxy::ProxyOwner {
                    tenant_id,
                    extension_id: "test.pack.browser-check".to_string(),
                },
                upstream_url.clone(),
                Vec::new(),
                Vec::new(),
            )
            .expect("entry");
        let handle = server
            .app
            .browser_check
            .register(
                tenant_id,
                upstream_url.host_str().expect("mock host"),
                &entry,
                Some(upstream_url.path()),
                "",
                "mp4",
            )
            .expect("check handle");
        (entry, handle)
    }

    #[tokio::test]
    async fn browser_check_commands_refuse_a_missing_or_reserved_subject() {
        let server = build_test_server("browser-check-subject");
        let payloads = [
            browser_check_command(
                "browser_check_probe",
                r#"{"input":{"extensionId":"app.marquee.aether-plan-test","tmdbId":550,"type":"movie","streamIndex":0}}"#,
            ),
            browser_check_command(
                "browser_check_open",
                r#"{"handle":"0123456789abcdef0123456789abcdef"}"#,
            ),
            browser_check_command(
                "browser_check_poll",
                r#"{"handle":"0123456789abcdef0123456789abcdef","cookie":"cf_clearance=GOOD_COOKIE_SENTINEL"}"#,
            ),
            browser_check_command(
                "browser_check_cancel",
                r#"{"handle":"0123456789abcdef0123456789abcdef"}"#,
            ),
        ];
        for payload in &payloads {
            let request = HttpRequest::builder()
                .method(Method::POST)
                .uri("/api/invoke")
                .header(header::CONTENT_TYPE, "application/json")
                .body(TestBody::from(payload.clone()))
                .expect("request");
            let response = server
                .router
                .clone()
                .oneshot(request)
                .await
                .expect("response");
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "a browser check without front proxy proof must be refused: {payload}"
            );
            for subject in ["   ", crate::db::scoped::MAINTENANCE_SUBJECT] {
                let (status, value) = invoke_json(&server, subject, payload).await;
                assert_eq!(
                    status,
                    StatusCode::UNAUTHORIZED,
                    "subject {subject:?} must be refused: {value}"
                );
                assert_eq!(value["code"], serde_json::json!("UNAUTHORIZED"));
                assert!(
                    !value.to_string().contains("GOOD_COOKIE_SENTINEL"),
                    "a refused answer must not echo a cookie: {value}"
                );
            }
        }
    }

    #[tokio::test]
    async fn browser_check_open_poll_and_cancel_are_tenant_bound_strict_and_verified() {
        let upstream = challenge_upstream();
        let upstream_url = upstream
            .base_url()
            .join("bulk/challenge")
            .expect("upstream url");
        let server = build_test_server("browser-check-flow");
        let alice = claim_tenant(&server, "alice");
        let _bob = claim_tenant(&server, "bob");
        let (entry, handle) = seed_browser_check(&server, alice, &upstream_url);
        let cookies = server.app.pstream_proxy.cookies();

        // Another tenant gets the ordinary not found answer for every verb,
        // and a submitted cookie is never stored for them.
        for payload in [
            browser_check_command("browser_check_open", &format!(r#"{{"handle":"{handle}"}}"#)),
            browser_check_command("browser_check_poll", &format!(r#"{{"handle":"{handle}"}}"#)),
            browser_check_command(
                "browser_check_poll",
                &format!(r#"{{"handle":"{handle}","cookie":"cf_clearance=GOOD_COOKIE_SENTINEL"}}"#),
            ),
            browser_check_command(
                "browser_check_cancel",
                &format!(r#"{{"handle":"{handle}"}}"#),
            ),
        ] {
            let (status, value) = invoke_json(&server, "bob", &payload).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{payload}: {value}");
            assert_eq!(value["code"], serde_json::json!("NOT_FOUND"));
            assert!(
                !value.to_string().contains("GOOD_COOKIE_SENTINEL"),
                "a cross-tenant answer must not echo a cookie: {value}"
            );
        }
        assert!(
            cookies
                .cookie_for_tenant_url(alice, &upstream_url)
                .is_none(),
            "a cross-tenant submission must store nothing"
        );

        // Smuggled fields and empty args are refused before anything runs.
        for payload in [
            browser_check_command(
                "browser_check_open",
                &format!(r#"{{"handle":"{handle}","tenantId":2}}"#),
            ),
            browser_check_command(
                "browser_check_poll",
                &format!(
                    r#"{{"handle":"{handle}","host":"evil.example","cookie":"cf_clearance=GOOD_COOKIE_SENTINEL"}}"#
                ),
            ),
            browser_check_command(
                "browser_check_cancel",
                &format!(r#"{{"handle":"{handle}","url":"https://evil.example/"}}"#),
            ),
            browser_check_command("browser_check_open", "{}"),
            browser_check_command("browser_check_poll", "{}"),
            browser_check_command("browser_check_cancel", "{}"),
            browser_check_command(
                "browser_check_probe",
                r#"{"input":{"extensionId":"app.marquee.aether-plan-test","tmdbId":550,"type":"movie","streamIndex":0},"url":"https://evil.example/"}"#,
            ),
        ] {
            let (status, value) = invoke_json(&server, "alice", &payload).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "{payload} must be refused: {value}"
            );
            assert_eq!(value["code"], serde_json::json!("VALIDATION"));
            assert!(
                !value.to_string().contains("GOOD_COOKIE_SENTINEL"),
                "a refused payload must not echo a cookie: {value}"
            );
        }

        // Open hands out only the server-computed challenged page.
        let (status, open) = invoke_json(
            &server,
            "alice",
            &browser_check_command("browser_check_open", &format!(r#"{{"handle":"{handle}"}}"#)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {open}");
        assert_eq!(open["state"], serde_json::json!("waiting"));
        let page_url = open["pageUrl"].as_str().expect("page url");
        assert!(
            !page_url.contains('?'),
            "page url carries a query: {page_url}"
        );
        assert!(
            !page_url.contains('#'),
            "page url carries a fragment: {page_url}"
        );
        assert!(
            !page_url.contains('@'),
            "page url carries credentials: {page_url}"
        );
        assert!(open.get("streamUrl").is_none());

        // A wrong cookie is verified upstream, fails, and is not kept.
        let (status, waiting) = invoke_json(
            &server,
            "alice",
            &browser_check_command(
                "browser_check_poll",
                &format!(
                    r#"{{"handle":"{handle}","cookie":"cf_clearance=WRONG_COOKIE_SENTINEL"}}"#
                ),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {waiting}");
        assert_eq!(waiting["state"], serde_json::json!("waiting"));
        assert!(
            !waiting.to_string().contains("WRONG_COOKIE_SENTINEL"),
            "the poll answer echoed the cookie: {waiting}"
        );
        assert!(
            cookies
                .cookie_for_tenant_url(alice, &upstream_url)
                .is_none(),
            "a cookie that fails verification must not be kept"
        );

        // The right cookie solves only after the same-entry verification.
        let (status, solved) = invoke_json(
            &server,
            "alice",
            &browser_check_command(
                "browser_check_poll",
                &format!(r#"{{"handle":"{handle}","cookie":"cf_clearance=GOOD_COOKIE_SENTINEL"}}"#),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {solved}");
        assert_eq!(solved["state"], serde_json::json!("solved"));
        assert_eq!(
            solved["streamUrl"],
            serde_json::json!(format!("/extension-stream/{entry}"))
        );
        assert_eq!(solved["kind"], serde_json::json!("mp4"));
        assert!(
            !solved.to_string().contains("GOOD_COOKIE_SENTINEL"),
            "the solved answer echoed the cookie: {solved}"
        );
        assert_eq!(
            cookies
                .cookie_for_tenant_url(alice, &upstream_url)
                .as_deref(),
            Some("cf_clearance=GOOD_COOKIE_SENTINEL")
        );

        // The tenant's own same-origin route now carries the cookie
        // upstream; another tenant still gets not found before any fetch.
        let response = server
            .router
            .clone()
            .oneshot(authed(
                HttpRequest::builder()
                    .method(Method::GET)
                    .uri(format!("/extension-stream/{entry}")),
            ))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let _ = body_text(response).await;
        let requests = upstream.requests();
        assert_eq!(
            requests
                .last()
                .and_then(|request| request.headers.get("cookie").map(String::as_str)),
            Some("cf_clearance=GOOD_COOKIE_SENTINEL"),
            "the tenant route must carry the verified cookie upstream"
        );
        let response = server
            .router
            .clone()
            .oneshot(authed_as(
                "bob",
                HttpRequest::builder()
                    .method(Method::GET)
                    .uri(format!("/extension-stream/{entry}")),
            ))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(upstream.requests().len(), requests.len());
    }

    #[tokio::test]
    async fn browser_check_cancel_clears_the_tenant_cookie() {
        let upstream = challenge_upstream();
        let upstream_url = upstream
            .base_url()
            .join("bulk/challenge")
            .expect("upstream url");
        let server = build_test_server("browser-check-cancel");
        let alice = claim_tenant(&server, "alice");
        let (_entry, handle) = seed_browser_check(&server, alice, &upstream_url);
        let cookies = server.app.pstream_proxy.cookies();
        assert!(cookies.insert_for_tenant(
            alice,
            upstream_url.host_str().expect("mock host"),
            "cf_clearance=GOOD_COOKIE_SENTINEL".to_string()
        ));
        let (status, cancelled) = invoke_json(
            &server,
            "alice",
            &browser_check_command(
                "browser_check_cancel",
                &format!(r#"{{"handle":"{handle}"}}"#),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {cancelled}");
        assert_eq!(cancelled["state"], serde_json::json!("cancelled"));
        assert!(
            !cancelled.to_string().contains("GOOD_COOKIE_SENTINEL"),
            "the cancel answer echoed the cookie: {cancelled}"
        );
        assert!(
            cookies
                .cookie_for_tenant_url(alice, &upstream_url)
                .is_none(),
            "cancel must clear the tenant cookie"
        );
        // A plain poll now reports the terminal cancelled state.
        let (status, polled) = invoke_json(
            &server,
            "alice",
            &browser_check_command("browser_check_poll", &format!(r#"{{"handle":"{handle}"}}"#)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {polled}");
        assert_eq!(polled["state"], serde_json::json!("cancelled"));
    }

    #[tokio::test]
    async fn browser_check_poll_rate_limits_cookie_submissions() {
        let upstream = challenge_upstream();
        let upstream_url = upstream
            .base_url()
            .join("bulk/challenge")
            .expect("upstream url");
        let server = build_test_server("browser-check-rate-limit");
        let alice = claim_tenant(&server, "alice");
        let (_entry, handle) = seed_browser_check(&server, alice, &upstream_url);
        for attempt in 0..5 {
            let (status, waiting) = invoke_json(
                &server,
                "alice",
                &browser_check_command(
                    "browser_check_poll",
                    &format!(
                        r#"{{"handle":"{handle}","cookie":"cf_clearance=WRONG_COOKIE_SENTINEL"}}"#
                    ),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "attempt {attempt}: {waiting}");
            assert_eq!(waiting["state"], serde_json::json!("waiting"));
        }
        let (status, refused) = invoke_json(
            &server,
            "alice",
            &browser_check_command(
                "browser_check_poll",
                &format!(
                    r#"{{"handle":"{handle}","cookie":"cf_clearance=WRONG_COOKIE_SENTINEL"}}"#
                ),
            ),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "unexpected body: {refused}"
        );
        assert_eq!(refused["code"], serde_json::json!("VALIDATION"));
        assert_eq!(refused["retryAfterSec"], serde_json::json!(60));
        assert!(
            !refused.to_string().contains("WRONG_COOKIE_SENTINEL"),
            "the rate limit answer echoed the cookie: {refused}"
        );
    }

    /// A headerless direct row: no same-origin entry exists for it.
    const BROWSER_CHECK_DIRECT_PACK: &str = r#"{
  "version": "1.0.0",
  "sources": [{
    "id": "app.marquee.browser-check-direct-test",
    "name": "Browser Check Direct Test",
    "version": "1.0.0",
    "hosts": ["https://media.example.com"],
    "kinds": ["hls"],
    "code": "globalThis.marquee = { \"pstream.resolve\": function () { return { streams: [{ url: \"https://media.example.com/master.m3u8\", kind: \"hls\" }], embeds: [] }; } };"
  }]
}"#;

    /// A header-bearing row whose sniffed format is native only.
    const BROWSER_CHECK_NATIVE_PACK: &str = r#"{
  "version": "1.0.0",
  "sources": [{
    "id": "app.marquee.browser-check-native-test",
    "name": "Browser Check Native Test",
    "version": "1.0.0",
    "hosts": ["https://media.example.com"],
    "kinds": ["hls"],
    "code": "globalThis.marquee = { \"pstream.resolve\": function () { return { streams: [{ url: \"https://media.example.com/master.m3u8\", kind: \"hls\", headers: { referer: \"https://media.example.com/\" } }], embeds: [] }; } };"
  }]
}"#;

    #[tokio::test]
    async fn browser_check_probe_refuses_direct_and_native_rows() {
        let server = build_test_server("browser-check-probe-rows");
        let tenant = claim_tenant(&server, "alice");
        seed_tmdb_movie(&server, 550);

        let direct_id = seed_aether_pack(&server, tenant, BROWSER_CHECK_DIRECT_PACK);
        seed_known_hint(&server, tenant, &direct_id).await;
        let (status, probe) = invoke_json(
            &server,
            "alice",
            &browser_check_command(
                "browser_check_probe",
                &format!(
                    r#"{{"input":{{"extensionId":"{direct_id}","tmdbId":550,"type":"movie","streamIndex":0}}}}"#
                ),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {probe}");
        assert_eq!(probe["required"], serde_json::json!(false));
        assert_eq!(probe["handle"], serde_json::json!(""));

        let native_id = seed_aether_pack(&server, tenant, BROWSER_CHECK_NATIVE_PACK);
        server
            .app
            .extensions
            .seed_verify_hint(
                tenant,
                &native_id,
                550,
                "movie",
                0,
                crate::player::PlaybackFormatHint {
                    container: Some("mkv".to_string()),
                    video_codec: Some("h264".to_string()),
                    audio_codec: Some("aac".to_string()),
                    confidence: crate::player::FormatConfidence::Known,
                },
            )
            .await;
        let (status, probe) = invoke_json(
            &server,
            "alice",
            &browser_check_command(
                "browser_check_probe",
                &format!(
                    r#"{{"input":{{"extensionId":"{native_id}","tmdbId":550,"type":"movie","streamIndex":0}}}}"#
                ),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {probe}");
        assert_eq!(probe["required"], serde_json::json!(false));
        assert_eq!(probe["handle"], serde_json::json!(""));
    }

    #[tokio::test]
    async fn extension_verify_and_progress_refuse_a_missing_or_reserved_subject() {
        let server = build_test_server("extension-verify-progress-subject");
        for payload in [
            extension_verify_payload("test.pack.verify"),
            extension_progress_payload("test.pack.progress", "progress", 1, 100),
        ] {
            let request = HttpRequest::builder()
                .method(Method::POST)
                .uri("/api/invoke")
                .header(header::CONTENT_TYPE, "application/json")
                .body(TestBody::from(payload.clone()))
                .expect("request");
            let response = server
                .router
                .clone()
                .oneshot(request)
                .await
                .expect("response");
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "a command without front proxy proof must be refused"
            );
            for subject in ["   ", crate::db::scoped::MAINTENANCE_SUBJECT] {
                let (status, value) = invoke_json(&server, subject, &payload).await;
                assert_eq!(
                    status,
                    StatusCode::UNAUTHORIZED,
                    "subject {subject:?} must be refused: {value}"
                );
                assert_eq!(value["code"], serde_json::json!("UNAUTHORIZED"));
            }
        }
    }

    #[tokio::test]
    async fn extension_verify_and_progress_reject_a_url_header_token_or_path_from_the_webview() {
        let server = build_test_server("extension-verify-progress-forbidden");
        let _alice = claim_tenant(&server, "alice");
        let verify = |extra: &str| {
            format!(
                r#"{{"command":"extension_verify","args":{{"input":{{"extensionId":"test.pack.verify","tmdbId":550,"type":"movie"{extra}}}}}}}"#
            )
        };
        let progress = |extra: &str| {
            format!(
                r#"{{"command":"extension_progress_set","args":{{"input":{{"extensionId":"test.pack.progress","tmdbId":550,"type":"movie","event":"progress","positionSec":1,"durationSec":100{extra}}}}}}}"#
            )
        };
        let payloads = [
            verify(r#","url":"https://evil.example/film.mp4""#),
            verify(r#","headers":{"referer":"https://evil.example/"}"#),
            verify(r#","token":"secret-token""#),
            verify(r#","path":"C:\\media\\film.mp4""#),
            // A URL cannot stand in for an IMDb id either.
            verify(r#","imdbId":"https://evil.example/""#),
            // Extra top-level arguments are refused too.
            r#"{"command":"extension_verify","args":{"input":{"extensionId":"test.pack.verify","tmdbId":550,"type":"movie"},"url":"https://evil.example/"}}"#.to_string(),
            progress(r#","url":"https://evil.example/film.mp4""#),
            progress(r#","headers":{"referer":"https://evil.example/"}"#),
            progress(r#","token":"secret-token""#),
            progress(r#","path":"C:\\media\\film.mp4""#),
            r#"{"command":"extension_progress_set","args":{"input":{"extensionId":"test.pack.progress","tmdbId":550,"type":"movie","event":"progress","positionSec":1,"durationSec":100},"path":"C:\\media\\film.mp4"}}"#.to_string(),
        ];
        for payload in payloads {
            let (status, value) = invoke_json(&server, "alice", &payload).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "{payload} must be rejected: {value}"
            );
            assert_eq!(value["code"], serde_json::json!("VALIDATION"));
        }
    }

    #[tokio::test]
    async fn extension_verify_answers_not_found_for_a_cross_tenant_extension_id() {
        let server = build_test_server("extension-verify-scope");
        let alice = claim_tenant(&server, "alice");
        let _bob = claim_tenant(&server, "bob");
        seed_verifiable_extension(&server, alice, "test.alice.verify");

        let (status, value) = invoke_json(
            &server,
            "bob",
            &extension_verify_payload("test.alice.verify"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "unexpected body: {value}");
        assert_eq!(value["code"], serde_json::json!("NOT_FOUND"));

        // The same row is usable by its own tenant, so not found is tenancy,
        // not a broken seed.
        let (status, value) = invoke_json(
            &server,
            "alice",
            &extension_verify_payload("test.alice.verify"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {value}");
    }

    #[tokio::test]
    async fn extension_verify_runs_one_real_resolve_and_leaks_no_package_secrets() {
        let server = build_test_server("extension-verify-real");
        let alice = claim_tenant(&server, "alice");
        seed_verifiable_extension(&server, alice, "test.alice.verify");

        let (status, result) = invoke_json(
            &server,
            "alice",
            &extension_verify_payload("test.alice.verify"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {result}");
        let rows = result["results"].as_array().expect("verify rows");
        assert_eq!(rows.len(), 1, "one resolved row is probed: {result}");
        assert_eq!(rows[0]["index"], serde_json::json!(0));
        assert_eq!(rows[0]["kind"], serde_json::json!("mp4"));
        assert_eq!(rows[0]["alive"], serde_json::json!(false));
        // A row that needs the loopback proxy cannot be probed on the web
        // surface, so it is unknown, not proven dead.
        assert_eq!(rows[0]["detail"], serde_json::json!("unverified"));
        assert!(
            server.app.pstream_proxy.ensure_base().await.is_err(),
            "verify must never start the loopback listener"
        );

        let text = serde_json::to_string(&result).expect("verify json");
        for forbidden in [
            EXTENSION_CODE_SENTINEL,
            EXTENSION_MANIFEST_SENTINEL,
            EXTENSION_STORAGE_SENTINEL,
            "media.example.com",
            "REFERER_SENTINEL",
            "RESOLVE_RAN_TWICE",
            "EMBED_RAN",
        ] {
            assert!(
                !text.contains(forbidden),
                "the verify result leaked {forbidden}: {text}"
            );
        }
    }

    #[tokio::test]
    async fn extension_progress_saves_in_the_caller_tenant_and_cross_tenant_is_not_found() {
        let server = build_test_server("extension-progress-scope");
        let alice = claim_tenant(&server, "alice");
        let bob = claim_tenant(&server, "bob");
        seed_tmdb_movie(&server, 550);
        seed_extension(&server, alice, "test.alice.progress", "Alice Progress");

        let (status, saved) = invoke_json(
            &server,
            "alice",
            &extension_progress_payload("test.alice.progress", "progress", 30, 100),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {saved}");
        assert_eq!(saved["percent"], serde_json::json!(30));
        assert_eq!(saved["positionSec"], serde_json::json!(30));

        let (position, alice_rows, bob_rows) = server
            .app
            .db
            .with_conn(|conn| {
                let position: i64 = conn.query_row(
                    "SELECT position_sec FROM playback_state
                      WHERE tenant_id = ?1 AND episode_id = 0
                        AND title_id = (SELECT title_id FROM external_ids
                                        WHERE source = 'tmdb' AND external_id = '550'
                                          AND kind = 'movie')",
                    [alice],
                    |row| row.get(0),
                )?;
                let alice_rows: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM playback_state WHERE tenant_id = ?1",
                    [alice],
                    |row| row.get(0),
                )?;
                let bob_rows: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM playback_state WHERE tenant_id = ?1",
                    [bob],
                    |row| row.get(0),
                )?;
                Ok::<_, AppError>((position, alice_rows, bob_rows))
            })
            .expect("progress rows");
        assert_eq!(position, 30);
        assert_eq!(alice_rows, 1);
        assert_eq!(bob_rows, 0, "nothing may be written into another tenant");

        // A cross-tenant target answers not found and writes nothing.
        let (status, value) = invoke_json(
            &server,
            "bob",
            &extension_progress_payload("test.alice.progress", "progress", 30, 100),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "unexpected body: {value}");
        assert_eq!(value["code"], serde_json::json!("NOT_FOUND"));
        let bob_rows: i64 = server
            .app
            .db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM playback_state WHERE tenant_id = ?1",
                    [bob],
                    |row| row.get(0),
                )
                .map_err(AppError::from)
            })
            .expect("bob rows");
        assert_eq!(bob_rows, 0);

        // The existing completion rule still applies: stopped at 95 percent of
        // a film completes it and records history in the caller's tenant only.
        let (status, stopped) = invoke_json(
            &server,
            "alice",
            &extension_progress_payload("test.alice.progress", "stopped", 95, 100),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {stopped}");
        let (completed, source, history, bob_history) = server
            .app
            .db
            .with_conn(|conn| {
                let completed: i64 = conn.query_row(
                    "SELECT completed FROM playback_state
                      WHERE tenant_id = ?1 AND episode_id = 0
                        AND title_id = (SELECT title_id FROM external_ids
                                        WHERE source = 'tmdb' AND external_id = '550'
                                          AND kind = 'movie')",
                    [alice],
                    |row| row.get(0),
                )?;
                let source: String = conn.query_row(
                    "SELECT source_id FROM history
                      WHERE tenant_id = ?1 AND deleted_at IS NULL
                      ORDER BY watched_at DESC LIMIT 1",
                    [alice],
                    |row| row.get(0),
                )?;
                let history: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM history WHERE tenant_id = ?1",
                    [alice],
                    |row| row.get(0),
                )?;
                let bob_history: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM history WHERE tenant_id = ?1",
                    [bob],
                    |row| row.get(0),
                )?;
                Ok::<_, AppError>((completed, source, history, bob_history))
            })
            .expect("history rows");
        assert_eq!(completed, 1);
        assert_eq!(source, "test.alice.progress");
        assert_eq!(history, 1);
        assert_eq!(bob_history, 0);
    }

    #[tokio::test]
    async fn extension_progress_command_saves_in_the_caller_tenant_and_cross_tenant_is_not_found() {
        let server = build_test_server("extension-progress-command-scope");
        let alice = claim_tenant(&server, "alice");
        let bob = claim_tenant(&server, "bob");
        seed_tmdb_movie(&server, 550);
        seed_extension(&server, alice, "test.alice.progress", "Alice Progress");

        let (status, saved) = invoke_json(
            &server,
            "alice",
            &extension_progress_command_payload(
                "extension_progress",
                "test.alice.progress",
                "progress",
                30,
                100,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {saved}");
        assert_eq!(saved["positionSec"], serde_json::json!(30));
        assert_eq!(saved["durationSec"], serde_json::json!(100));
        assert_eq!(saved["percent"], serde_json::json!(30));

        let (position, alice_rows, bob_rows) = server
            .app
            .db
            .with_conn(|conn| {
                let position: i64 = conn.query_row(
                    "SELECT position_sec FROM playback_state
                      WHERE tenant_id = ?1 AND episode_id = 0
                        AND title_id = (SELECT title_id FROM external_ids
                                        WHERE source = 'tmdb' AND external_id = '550'
                                          AND kind = 'movie')",
                    [alice],
                    |row| row.get(0),
                )?;
                let alice_rows: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM playback_state WHERE tenant_id = ?1",
                    [alice],
                    |row| row.get(0),
                )?;
                let bob_rows: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM playback_state WHERE tenant_id = ?1",
                    [bob],
                    |row| row.get(0),
                )?;
                Ok::<_, AppError>((position, alice_rows, bob_rows))
            })
            .expect("progress rows");
        assert_eq!(position, 30);
        assert_eq!(alice_rows, 1);
        assert_eq!(bob_rows, 0, "nothing may be written into another tenant");

        // A cross-tenant target answers not found and writes nothing.
        let (status, value) = invoke_json(
            &server,
            "bob",
            &extension_progress_command_payload(
                "extension_progress",
                "test.alice.progress",
                "progress",
                30,
                100,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "unexpected body: {value}");
        assert_eq!(value["code"], serde_json::json!("NOT_FOUND"));
        let bob_rows: i64 = server
            .app
            .db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM playback_state WHERE tenant_id = ?1",
                    [bob],
                    |row| row.get(0),
                )
                .map_err(AppError::from)
            })
            .expect("bob rows");
        assert_eq!(bob_rows, 0);
    }

    #[tokio::test]
    async fn extension_progress_command_refuses_bad_proof_and_webview_fields() {
        let server = build_test_server("extension-progress-command-refuse");
        let _alice = claim_tenant(&server, "alice");
        let payload = extension_progress_command_payload(
            "extension_progress",
            "test.pack.progress",
            "progress",
            1,
            100,
        );
        let request = HttpRequest::builder()
            .method(Method::POST)
            .uri("/api/invoke")
            .header(header::CONTENT_TYPE, "application/json")
            .body(TestBody::from(payload.clone()))
            .expect("request");
        let response = server
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("response");
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "a command without front proxy proof must be refused"
        );
        for subject in ["   ", crate::db::scoped::MAINTENANCE_SUBJECT] {
            let (status, value) = invoke_json(&server, subject, &payload).await;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "subject {subject:?} must be refused: {value}"
            );
            assert_eq!(value["code"], serde_json::json!("UNAUTHORIZED"));
        }

        let progress = |extra: &str| {
            format!(
                r#"{{"command":"extension_progress","args":{{"input":{{"extensionId":"test.pack.progress","tmdbId":550,"type":"movie","event":"progress","positionSec":1,"durationSec":100{extra}}}}}}}"#
            )
        };
        let payloads = [
            progress(r#","url":"https://evil.example/film.mp4""#),
            progress(r#","headers":{"referer":"https://evil.example/"}"#),
            progress(r#","token":"secret-token""#),
            progress(r#","path":"C:\\media\\film.mp4""#),
            r#"{"command":"extension_progress","args":{"input":{"extensionId":"test.pack.progress","tmdbId":550,"type":"movie","event":"progress","positionSec":1,"durationSec":100},"path":"C:\\media\\film.mp4"}}"#.to_string(),
        ];
        for payload in payloads {
            let (status, value) = invoke_json(&server, "alice", &payload).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "{payload} must be rejected: {value}"
            );
            assert_eq!(value["code"], serde_json::json!("VALIDATION"));
        }
    }

    #[tokio::test]
    async fn extension_plan_refuses_a_missing_or_reserved_subject() {
        let server = build_test_server("extension-plan-subject");
        let payload = extension_plan_payload("app.marquee.aether-plan-test");
        let request = HttpRequest::builder()
            .method(Method::POST)
            .uri("/api/invoke")
            .header(header::CONTENT_TYPE, "application/json")
            .body(TestBody::from(payload.clone()))
            .expect("request");
        let response = server
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("response");
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "a plan without front proxy proof must be refused"
        );
        for subject in ["   ", crate::db::scoped::MAINTENANCE_SUBJECT] {
            let (status, value) = invoke_json(&server, subject, &payload).await;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "subject {subject:?} must be refused: {value}"
            );
            assert_eq!(value["code"], serde_json::json!("UNAUTHORIZED"));
        }
    }

    #[tokio::test]
    async fn extension_plan_rejects_a_url_header_token_or_path_from_the_webview() {
        let server = build_test_server("extension-plan-forbidden");
        let with_extra = |extra: &str| {
            format!(
                r#"{{"command":"extension_plan","args":{{"input":{{"extensionId":"app.marquee.aether-plan-test","tmdbId":550,"type":"movie","streamIndex":0{extra}}}}}}}"#
            )
        };
        let payloads = [
            with_extra(r#","url":"https://evil.example/film.mp4""#),
            with_extra(r#","headers":{"referer":"https://evil.example/"}"#),
            with_extra(r#","token":"secret-token""#),
            with_extra(r#","path":"C:\\media\\film.mp4""#),
            // A URL or path cannot stand in for the extension id either.
            r#"{"command":"extension_plan","args":{"input":{"extensionId":"https://evil.example/film","tmdbId":550,"type":"movie","streamIndex":0}}}"#.to_string(),
            r#"{"command":"extension_plan","args":{"input":{"extensionId":"../../extensions/evil","tmdbId":550,"type":"movie","streamIndex":0}}}"#.to_string(),
            // Extra top-level arguments are refused too.
            r#"{"command":"extension_plan","args":{"input":{"extensionId":"app.marquee.aether-plan-test","tmdbId":550,"type":"movie","streamIndex":0},"url":"https://evil.example/"}}"#.to_string(),
        ];
        for payload in payloads {
            let (status, value) = invoke_json(&server, "alice", &payload).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "{payload} must be rejected: {value}"
            );
            assert_eq!(value["code"], serde_json::json!("VALIDATION"));
        }
    }

    #[tokio::test]
    async fn extension_plan_answers_not_found_for_a_cross_tenant_extension_id() {
        let server = build_test_server("extension-plan-scope");
        let alice = claim_tenant(&server, "alice");
        let _bob = claim_tenant(&server, "bob");
        seed_tmdb_movie(&server, 550);
        let id = seed_aether_pack(&server, alice, AETHER_PLAN_TEST_PACK);
        seed_known_hint(&server, alice, &id).await;
        let payload = extension_plan_payload(&id);

        let (status, value) = invoke_json(&server, "bob", &payload).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "unexpected body: {value}");
        assert_eq!(value["code"], serde_json::json!("NOT_FOUND"));

        // The same row is usable by its own tenant, so not found is tenancy,
        // not a broken seed.
        let (status, plan) = invoke_json(&server, "alice", &payload).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {plan}");
        assert!(plan["url"]
            .as_str()
            .expect("plan url")
            .starts_with("/extension-stream/"));
    }

    #[tokio::test]
    async fn extension_plan_from_an_aether_pack_keeps_upstream_url_and_headers_out_of_the_browser()
    {
        let server = build_test_server("extension-plan-aether");
        let tenant = claim_tenant(&server, "alice");
        seed_tmdb_movie(&server, 550);
        let id = seed_aether_pack(&server, tenant, AETHER_PLAN_TEST_PACK);
        seed_known_hint(&server, tenant, &id).await;

        let (status, plan) = invoke_json(&server, "alice", &extension_plan_payload(&id)).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {plan}");
        let url = plan["url"].as_str().expect("plan url");
        assert!(
            url.starts_with("/extension-stream/"),
            "a header-bearing row must use the same-origin route: {url}"
        );
        assert_eq!(plan["variants"][0]["url"], plan["url"]);
        assert_eq!(plan["headers"], serde_json::json!([]));
        assert_eq!(plan["subtitles"], serde_json::json!([]));

        let text = serde_json::to_string(&plan).expect("plan json");
        for forbidden in [
            "media.example.com",
            "REFERER_SENTINEL",
            "referer",
            "master.m3u8",
        ] {
            assert!(
                !text.contains(forbidden),
                "the browser plan leaked {forbidden}: {text}"
            );
        }
    }

    fn extension_run_payload(extension_id: &str, op: &str, args: &str) -> String {
        format!(
            r#"{{"command":"extension_run","args":{{"extensionId":"{extension_id}","op":"{op}","args":{args}}}}}"#
        )
    }

    fn pstream_run_payload(extension_id: &str) -> String {
        extension_run_payload(
            extension_id,
            "pstream.resolve",
            r#"{"tmdbId":550,"type":"movie"}"#,
        )
    }

    #[tokio::test]
    async fn extension_run_refuses_a_missing_or_reserved_subject() {
        let server = build_test_server("extension-run-subject");
        let payload = pstream_run_payload("app.marquee.aether-run-test");
        let request = HttpRequest::builder()
            .method(Method::POST)
            .uri("/api/invoke")
            .header(header::CONTENT_TYPE, "application/json")
            .body(TestBody::from(payload.clone()))
            .expect("request");
        let response = server
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("response");
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "a run without front proxy proof must be refused"
        );
        for subject in ["   ", crate::db::scoped::MAINTENANCE_SUBJECT] {
            let (status, value) = invoke_json(&server, subject, &payload).await;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "subject {subject:?} must be refused: {value}"
            );
            assert_eq!(value["code"], serde_json::json!("UNAUTHORIZED"));
        }
    }

    #[tokio::test]
    async fn extension_run_rejects_a_url_header_token_or_path_from_the_webview() {
        let server = build_test_server("extension-run-forbidden");
        let _alice = claim_tenant(&server, "alice");
        let with_extra = |extra: &str| {
            extension_run_payload(
                "app.marquee.aether-run-test",
                "pstream.resolve",
                &format!(r#"{{"tmdbId":550,"type":"movie"{extra}}}"#),
            )
        };
        let payloads = [
            with_extra(r#","url":"https://evil.example/film.mp4""#),
            with_extra(r#","headers":{"referer":"https://evil.example/"}"#),
            with_extra(r#","token":"secret-token""#),
            with_extra(r#","path":"C:\\media\\film.mp4""#),
            // A URL or path cannot stand in for the extension id either.
            extension_run_payload(
                "https://evil.example/film",
                "pstream.resolve",
                r#"{"tmdbId":550,"type":"movie"}"#,
            ),
            extension_run_payload(
                "../../extensions/evil",
                "pstream.resolve",
                r#"{"tmdbId":550,"type":"movie"}"#,
            ),
            // Extra top-level arguments are refused too.
            r#"{"command":"extension_run","args":{"extensionId":"app.marquee.aether-run-test","op":"pstream.resolve","args":{"tmdbId":550,"type":"movie"},"url":"https://evil.example/"}}"#.to_string(),
            // The ops that take or return an upstream URL belong to
            // extension_plan, and an unknown op is not part of the API.
            extension_run_payload(
                "app.marquee.aether-run-test",
                "pstream.embed",
                r#"{"tmdbId":550,"type":"movie","url":"https://evil.example/film"}"#,
            ),
            extension_run_payload(
                "app.marquee.aether-run-test",
                "stream.resolve",
                r#"{"id":"tmdb:movie:550"}"#,
            ),
            extension_run_payload("app.marquee.aether-run-test", "not.an.op", "{}"),
        ];
        for payload in payloads {
            let (status, value) = invoke_json(&server, "alice", &payload).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "{payload} must be rejected: {value}"
            );
            assert_eq!(value["code"], serde_json::json!("VALIDATION"));
        }
    }

    #[tokio::test]
    async fn extension_run_answers_not_found_for_a_cross_tenant_extension_id() {
        let server = build_test_server("extension-run-scope");
        let alice = claim_tenant(&server, "alice");
        let _bob = claim_tenant(&server, "bob");
        seed_tmdb_movie(&server, 550);
        let id = seed_aether_pack(&server, alice, AETHER_RUN_TEST_PACK);
        let payload = pstream_run_payload(&id);

        let (status, value) = invoke_json(&server, "bob", &payload).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "unexpected body: {value}");
        assert_eq!(value["code"], serde_json::json!("NOT_FOUND"));

        // The same row is usable by its own tenant, so not found is tenancy,
        // not a broken seed.
        let (status, run) = invoke_json(&server, "alice", &payload).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {run}");
    }

    #[tokio::test]
    async fn extension_run_from_an_aether_pack_keeps_urls_headers_and_captions_out_of_the_browser()
    {
        let server = build_test_server("extension-run-aether");
        let tenant = claim_tenant(&server, "alice");
        seed_tmdb_movie(&server, 550);
        let id = seed_aether_pack(&server, tenant, AETHER_RUN_TEST_PACK);

        let (status, run) = invoke_json(&server, "alice", &pstream_run_payload(&id)).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {run}");
        let rows = run["pstreams"].as_array().expect("run rows");
        assert_eq!(rows.len(), 1, "one resolved row: {run}");
        let url = rows[0]["url"].as_str().expect("row url");
        assert!(
            url.starts_with("/extension-stream/"),
            "a source row must use the same-origin route: {url}"
        );
        assert_eq!(rows[0]["headers"], serde_json::json!([]));
        assert_eq!(rows[0]["needsProxy"], serde_json::json!(true));
        assert_eq!(rows[0]["sourceLabel"], serde_json::json!("1080p"));
        let captions = rows[0]["captions"].as_array().expect("captions");
        assert_eq!(captions.len(), 2, "caption count is kept: {run}");
        assert_eq!(captions[0]["url"], serde_json::json!(""));
        assert_eq!(captions[0]["label"], serde_json::json!("English"));
        assert_eq!(captions[1]["label"], serde_json::json!("Spanish"));
        assert_eq!(run["embeds"], serde_json::json!(["source-link-0"]));
        assert_eq!(
            run["embedResolvers"],
            serde_json::json!(["app.marquee.aether-run-test"])
        );

        let text = serde_json::to_string(&run).expect("run json");
        for forbidden in [
            "media.example.com",
            "REFERER_SENTINEL",
            "referer",
            "master.m3u8",
            "en.vtt",
            "es.vtt",
            "embed.example.com",
            "RUN_EMBED_SENTINEL",
        ] {
            assert!(
                !text.contains(forbidden),
                "the browser run leaked {forbidden}: {text}"
            );
        }

        // The same-origin entry is tenant owned: another tenant gets the
        // ordinary not found answer before any upstream fetch.
        let bob = claim_tenant(&server, "bob");
        assert_ne!(tenant, bob);
        let response = server
            .router
            .clone()
            .oneshot(authed_as(
                "bob",
                HttpRequest::builder().method(Method::GET).uri(url),
            ))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn extension_run_serves_the_builtin_catalog() {
        let server = build_test_server("extension-run-builtin");
        let _alice = claim_tenant(&server, "alice");
        let payload =
            extension_run_payload(crate::ext::builtin::PUBLIC_DOMAIN_ID, "catalog.list", "{}");
        let (status, run) = invoke_json(&server, "alice", &payload).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {run}");
        assert_eq!(run["op"], serde_json::json!("catalog.list"));
        let items = run["items"].as_array().expect("catalog items");
        assert_eq!(items.len(), 3, "the built-in sample returns three items");
        assert_eq!(run["pstreams"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn extension_stream_route_is_tenant_scoped_and_keeps_stored_headers_upstream() {
        let upstream = crate::jellyfin::mock::MockJellyfin::start(|_| {
            crate::jellyfin::mock::Reply::bytes(200, "video/mp4", b"FILM".to_vec())
        });
        let server = build_test_server("extension-stream-route");
        let alice = claim_tenant(&server, "alice");
        let bob = claim_tenant(&server, "bob");
        let sentinel = "https://pack.example/STREAM_SENTINEL";
        let entry = server
            .app
            .pstream_proxy
            .register_owned(
                crate::ext::pstream_proxy::ProxyOwner {
                    tenant_id: alice,
                    extension_id: "app.marquee.aether-plan-test".to_string(),
                },
                upstream.base_url().join("film.mp4").expect("upstream"),
                vec![("referer".to_string(), sentinel.to_string())],
                Vec::new(),
            )
            .expect("entry");
        // The loopback listener is still gated off: only the authenticated
        // same-origin route can reach this entry.
        assert!(
            server
                .app
                .pstream_proxy
                .proxy_url_for(&entry)
                .await
                .is_err(),
            "no loopback listener may start for a web entry"
        );
        let uri = format!("/extension-stream/{entry}");

        let response = server
            .router
            .clone()
            .oneshot(authed(HttpRequest::builder().method(Method::GET).uri(&uri)))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        for (name, value) in response.headers().iter() {
            let text = value.to_str().unwrap_or("");
            assert!(
                !text.contains("STREAM_SENTINEL") && !text.contains("pack.example"),
                "response header {name} exposed the stored header: {text}"
            );
        }
        assert_eq!(body_text(response).await, "FILM");
        let requests = upstream.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].headers.get("referer").map(String::as_str),
            Some(sentinel),
            "the stored header belongs in the upstream request only"
        );

        // Another tenant cannot use the entry id, and never reaches upstream.
        let response = server
            .router
            .clone()
            .oneshot(authed_as(
                "bob",
                HttpRequest::builder().method(Method::GET).uri(&uri),
            ))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(upstream.requests().len(), 1);

        // A second tenant's own entry is not reachable by the first tenant.
        let bob_entry = server
            .app
            .pstream_proxy
            .register_owned(
                crate::ext::pstream_proxy::ProxyOwner {
                    tenant_id: bob,
                    extension_id: "app.marquee.aether-plan-test".to_string(),
                },
                upstream.base_url().join("bob.mp4").expect("upstream"),
                Vec::new(),
                Vec::new(),
            )
            .expect("bob entry");
        let response = server
            .router
            .clone()
            .oneshot(authed_as(
                "alice",
                HttpRequest::builder()
                    .method(Method::GET)
                    .uri(format!("/extension-stream/{bob_entry}")),
            ))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(upstream.requests().len(), 1);

        // No proof and the reserved subject are refused before any lookup.
        let request = HttpRequest::builder()
            .method(Method::GET)
            .uri(&uri)
            .body(TestBody::empty())
            .expect("request");
        let response = server
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let response = server
            .router
            .clone()
            .oneshot(authed_as(
                crate::db::scoped::MAINTENANCE_SUBJECT,
                HttpRequest::builder().method(Method::GET).uri(&uri),
            ))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(upstream.requests().len(), 1);
    }

    // -----------------------------------------------------------------------
    // Extension management over the web surface.
    // -----------------------------------------------------------------------

    fn management_package(id: &str, name: &str, version: &str, code: &str) -> Vec<u8> {
        let mut manifest = crate::ext::manifest::valid_manifest();
        manifest.id = id.to_string();
        manifest.name = name.to_string();
        manifest.version = version.to_string();
        crate::ext::package::fixtures::package_zip(&manifest, code, &[])
    }

    fn extension_inspect_payload(bytes: &[u8]) -> String {
        use base64::Engine as _;
        let data = base64::engine::general_purpose::STANDARD.encode(bytes);
        serde_json::json!({ "command": "extension_inspect", "args": { "data": data } }).to_string()
    }

    fn extension_install_payload(token: &str, consent: bool) -> String {
        serde_json::json!({
            "command": "extension_install",
            "args": { "token": token, "consent": consent }
        })
        .to_string()
    }

    async fn upload(
        server: &TestServer,
        subject: &str,
        kind: &str,
        body: Vec<u8>,
    ) -> (StatusCode, serde_json::Value) {
        let request = HttpRequest::builder()
            .method(Method::POST)
            .uri(format!("/api/extensions/upload/{kind}"))
            .header(front_proxy::PROOF_HEADER, TEST_PROOF)
            .header(front_proxy::REMOTE_USER_HEADER, subject)
            .body(TestBody::from(body))
            .expect("request");
        let response = server
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("response");
        let status = response.status();
        let text = body_text(response).await;
        let value =
            serde_json::from_str(&text).unwrap_or_else(|_| serde_json::json!({ "raw": text }));
        (status, value)
    }

    #[tokio::test]
    async fn extension_management_commands_refuse_a_missing_or_reserved_subject() {
        let server = build_test_server("extension-management-subject");
        let package = management_package(
            "test.subject.pack",
            "Subject Pack",
            "1.0.0",
            "globalThis.marquee = {};",
        );
        let commands = [
            extension_inspect_payload(&package),
            extension_install_payload("token", true),
            r#"{"command":"extension_remove","args":{"extensionId":"app.marquee.public-domain"}}"#
                .to_string(),
            r#"{"command":"extension_toggle","args":{"extensionId":"app.marquee.public-domain","enabled":false}}"#
                .to_string(),
            r#"{"command":"extension_health","args":{"extensionId":"app.marquee.public-domain"}}"#
                .to_string(),
            r#"{"command":"extension_logs","args":{"extensionId":"app.marquee.public-domain"}}"#
                .to_string(),
        ];
        for subject in ["   ", crate::db::scoped::MAINTENANCE_SUBJECT] {
            for payload in &commands {
                let (status, value) = invoke_json(&server, subject, payload).await;
                assert_eq!(
                    status,
                    StatusCode::UNAUTHORIZED,
                    "subject {subject:?} must be refused for {payload}: {value}"
                );
                assert_eq!(value["code"], serde_json::json!("UNAUTHORIZED"));
            }
            let (status, value) = upload(&server, subject, "mqx", package.clone()).await;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "subject {subject:?} must be refused for the upload route: {value}"
            );
            assert_eq!(value["code"], serde_json::json!("UNAUTHORIZED"));
        }

        // No proof at all is refused by the front proxy middleware.
        let request = HttpRequest::builder()
            .method(Method::POST)
            .uri("/api/extensions/upload/mqx")
            .body(TestBody::from(package))
            .expect("request");
        let response = server
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn owner_installs_and_removes_while_members_toggle_and_read() {
        let server = build_test_server("extension-owner");
        let _alice = claim_tenant(&server, "alice");
        let _bob = claim_tenant(&server, "bob");
        let package = management_package(
            "test.owner.pack",
            "Owner Pack",
            "1.0.0",
            "globalThis.marquee = {};",
        );

        let (status, inspection) =
            invoke_json(&server, "alice", &extension_inspect_payload(&package)).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {inspection}");
        assert_eq!(inspection["trust"], serde_json::json!("community"));
        assert!(inspection.get("path").is_none(), "no path is returned");
        let token = inspection["token"].as_str().expect("token").to_string();

        // A member cannot install, even with a token they can see.
        let (status, value) =
            invoke_json(&server, "bob", &extension_install_payload(&token, true)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "unexpected body: {value}");
        assert_eq!(value["code"], serde_json::json!("EXT_DENIED"));

        // The owner installs with consent.
        let (status, installed) =
            invoke_json(&server, "alice", &extension_install_payload(&token, true)).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {installed}");
        assert_eq!(installed["id"], serde_json::json!("test.owner.pack"));
        assert_eq!(installed["trust"], serde_json::json!("community"));

        // A same-id upload reports an update diff before it replaces the row.
        let next = management_package(
            "test.owner.pack",
            "Owner Pack",
            "1.1.0",
            "globalThis.marquee = { catalog: {} };",
        );
        let (status, inspection) =
            invoke_json(&server, "alice", &extension_inspect_payload(&next)).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {inspection}");
        let update = inspection["update"].clone();
        assert_eq!(update["previousVersion"], serde_json::json!("1.0.0"));
        assert_eq!(update["nextVersion"], serde_json::json!("1.1.0"));
        assert_eq!(update["codeChanged"], serde_json::json!(true));
        let token = inspection["token"].as_str().expect("token").to_string();
        let (status, updated) =
            invoke_json(&server, "alice", &extension_install_payload(&token, true)).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {updated}");
        assert_eq!(updated["version"], serde_json::json!("1.1.0"));

        // A member may toggle and read their own copy of the built-in.
        let toggle = r#"{"command":"extension_toggle","args":{"extensionId":"app.marquee.public-domain","enabled":false}}"#;
        let (status, toggled) = invoke_json(&server, "bob", toggle).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {toggled}");
        assert_eq!(toggled["enabled"], serde_json::json!(false));
        let read = r#"{"command":"extension_list","args":{}}"#;
        let (status, list) = invoke_json(&server, "bob", read).await;
        assert_eq!(status, StatusCode::OK);
        assert!(list.as_array().expect("list").iter().any(|item| {
            item["id"] == serde_json::json!("app.marquee.public-domain")
                && item["enabled"] == serde_json::json!(false)
        }));
        let enable = r#"{"command":"extension_toggle","args":{"extensionId":"app.marquee.public-domain","enabled":true}}"#;
        let (status, enabled) = invoke_json(&server, "bob", enable).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {enabled}");
        assert_eq!(enabled["enabled"], serde_json::json!(true));
        let (status, health) = invoke_json(
            &server,
            "bob",
            r#"{"command":"extension_health","args":{"extensionId":"app.marquee.public-domain"}}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {health}");
        let (status, logs) = invoke_json(
            &server,
            "bob",
            r#"{"command":"extension_logs","args":{"extensionId":"app.marquee.public-domain"}}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {logs}");

        // Remove is owner-only too.
        let remove = r#"{"command":"extension_remove","args":{"extensionId":"test.owner.pack"}}"#;
        let (status, value) = invoke_json(&server, "bob", remove).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "unexpected body: {value}");
        assert_eq!(value["code"], serde_json::json!("EXT_DENIED"));
        let (status, value) = invoke_json(&server, "alice", remove).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {value}");
        let (status, list) = invoke_json(&server, "alice", read).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!list
            .as_array()
            .expect("list")
            .iter()
            .any(|item| item["id"] == serde_json::json!("test.owner.pack")));
    }

    async fn owner_install(server: &TestServer, package: &[u8]) -> serde_json::Value {
        let (status, inspection) =
            invoke_json(server, "alice", &extension_inspect_payload(package)).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {inspection}");
        let token = inspection["token"].as_str().expect("token").to_string();
        let (status, installed) =
            invoke_json(server, "alice", &extension_install_payload(&token, true)).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {installed}");
        installed
    }

    async fn listed(server: &TestServer, subject: &str, id: &str) -> Option<serde_json::Value> {
        let (status, list) =
            invoke_json(server, subject, r#"{"command":"extension_list","args":{}}"#).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {list}");
        list.as_array()
            .expect("list")
            .iter()
            .find(|item| item["id"] == serde_json::json!(id))
            .cloned()
    }

    fn rows_for(server: &TestServer, table: &str, id: &str) -> Vec<i64> {
        let column = if table == "extensions" {
            "id"
        } else {
            "extension_id"
        };
        server
            .app
            .db
            .with_conn(|conn| {
                let mut statement = conn.prepare(&format!(
                    "SELECT DISTINCT tenant_id FROM {table} WHERE {column} = ?1 ORDER BY tenant_id"
                ))?;
                let tenants = statement
                    .query_map([id], |row| row.get(0))?
                    .collect::<Result<Vec<i64>, _>>()?;
                Ok::<_, AppError>(tenants)
            })
            .expect("tenant rows")
    }

    #[tokio::test]
    async fn owner_pack_reaches_every_tenant_and_keeps_member_state_private() {
        let server = build_test_server("extension-instance-wide");
        let alice = claim_tenant(&server, "alice");
        let bob = claim_tenant(&server, "bob");
        let id = "test.shared.pack";
        let v1 = management_package(id, "Shared Pack", "1.0.0", "globalThis.marquee = {};");
        let installed = owner_install(&server, &v1).await;
        assert_eq!(installed["enabled"], serde_json::json!(true));

        // The member gets the same code, disabled until they enable it.
        let bob_row = listed(&server, "bob", id).await.expect("member copy");
        assert_eq!(bob_row["enabled"], serde_json::json!(false));
        assert_eq!(bob_row["trust"], serde_json::json!("community"));
        assert_eq!(bob_row["ownerManaged"], serde_json::json!(true));
        assert_eq!(bob_row["codeSha256"], installed["codeSha256"]);
        let alice_row = listed(&server, "alice", id).await.expect("owner row");
        assert!(alice_row.get("ownerManaged").is_none());
        for forbidden in ["code", "manifestJson"] {
            assert!(bob_row.get(forbidden).is_none(), "{forbidden} on the wire");
        }

        // Each tenant toggles its own copy.
        let enable = serde_json::json!({
            "command": "extension_toggle",
            "args": { "extensionId": id, "enabled": true }
        })
        .to_string();
        let (status, toggled) = invoke_json(&server, "bob", &enable).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {toggled}");
        assert_eq!(toggled["enabled"], serde_json::json!(true));
        assert_eq!(toggled["ownerManaged"], serde_json::json!(true));
        let disable = enable.replace("true", "false");
        let (status, _) = invoke_json(&server, "alice", &disable).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            listed(&server, "bob", id).await.expect("bob")["enabled"],
            serde_json::json!(true),
            "the owner disabling their copy must not disable the member's"
        );

        // Storage and logs written in one tenant stay in that tenant.
        server
            .app
            .db
            .with_conn(|conn| {
                let alice_scope = crate::db::scoped::resolve(conn, "alice")?.expect("alice");
                let bob_scope = crate::db::scoped::resolve(conn, "bob")?.expect("bob");
                crate::db::scoped::extension_storage_set(
                    conn,
                    alice_scope,
                    id,
                    "cursor",
                    "alice-value",
                    128,
                )?;
                crate::db::scoped::extension_storage_set(
                    conn,
                    bob_scope,
                    id,
                    "cursor",
                    "bob-value",
                    128,
                )?;
                crate::db::scoped::extension_insert_log(
                    conn,
                    bob_scope,
                    id,
                    "info",
                    "bob private line",
                )?;
                Ok(())
            })
            .expect("tenant state");
        let logs_payload = serde_json::json!({
            "command": "extension_logs",
            "args": { "extensionId": id }
        })
        .to_string();
        let (status, alice_logs) = invoke_json(&server, "alice", &logs_payload).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!alice_logs.to_string().contains("bob private line"));

        // An update changes the code everywhere and keeps each tenant's state.
        let v2 = management_package(
            id,
            "Shared Pack",
            "1.1.0",
            "globalThis.marquee = { catalog: {} };",
        );
        let updated = owner_install(&server, &v2).await;
        assert_eq!(updated["version"], serde_json::json!("1.1.0"));
        assert_eq!(updated["enabled"], serde_json::json!(false));
        let bob_row = listed(&server, "bob", id).await.expect("member copy");
        assert_eq!(bob_row["version"], serde_json::json!("1.1.0"));
        assert_eq!(bob_row["codeSha256"], updated["codeSha256"]);
        assert_ne!(bob_row["codeSha256"], installed["codeSha256"]);
        assert_eq!(bob_row["enabled"], serde_json::json!(true));
        let (status, bob_logs) = invoke_json(&server, "bob", &logs_payload).await;
        assert_eq!(status, StatusCode::OK);
        assert!(bob_logs.to_string().contains("bob private line"));
        server
            .app
            .db
            .with_conn(|conn| {
                let alice_scope = crate::db::scoped::resolve(conn, "alice")?.expect("alice");
                let bob_scope = crate::db::scoped::resolve(conn, "bob")?.expect("bob");
                assert_eq!(
                    crate::db::scoped::extension_storage_get(conn, alice_scope, id, "cursor")?
                        .as_deref(),
                    Some("alice-value")
                );
                assert_eq!(
                    crate::db::scoped::extension_storage_get(conn, bob_scope, id, "cursor")?
                        .as_deref(),
                    Some("bob-value")
                );
                Ok(())
            })
            .expect("storage kept");

        // A member who joins later gets the current code, disabled.
        let carol = claim_tenant(&server, "carol");
        let carol_row = listed(&server, "carol", id)
            .await
            .expect("late member copy");
        assert_eq!(carol_row["enabled"], serde_json::json!(false));
        assert_eq!(carol_row["version"], serde_json::json!("1.1.0"));
        assert_eq!(carol_row["ownerManaged"], serde_json::json!(true));
        assert_eq!(rows_for(&server, "extensions", id), vec![alice, bob, carol]);
        assert_eq!(rows_for(&server, "extension_logs", id), vec![bob]);

        // The owner's remove takes every copy, with its storage and logs.
        let remove = serde_json::json!({
            "command": "extension_remove",
            "args": { "extensionId": id }
        })
        .to_string();
        let (status, value) = invoke_json(&server, "alice", &remove).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {value}");
        for subject in ["alice", "bob", "carol"] {
            assert!(listed(&server, subject, id).await.is_none(), "{subject}");
        }
        for table in ["extensions", "extension_storage", "extension_logs"] {
            assert!(
                rows_for(&server, table, id).is_empty(),
                "{table} kept a row"
            );
        }
        // Built-ins are untouched by the shared paths.
        for subject in ["alice", "bob", "carol"] {
            assert!(
                listed(&server, subject, crate::ext::builtin::PUBLIC_DOMAIN_ID)
                    .await
                    .is_some()
            );
        }
    }

    #[tokio::test]
    async fn members_cannot_install_or_remove_shared_packs_with_a_smuggled_role() {
        let server = build_test_server("extension-instance-wide-member");
        let _alice = claim_tenant(&server, "alice");
        let _bob = claim_tenant(&server, "bob");
        let id = "test.shared.denied";
        let package = management_package(id, "Shared Denied", "1.0.0", "globalThis.marquee = {};");
        owner_install(&server, &package).await;

        // The member's own upload cannot be installed, with or without a
        // smuggled role or tenant in the body or headers.
        let other = management_package(
            "test.member.own",
            "Member Own",
            "1.0.0",
            "globalThis.marquee = {};",
        );
        let (status, inspection) =
            invoke_json(&server, "bob", &extension_inspect_payload(&other)).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {inspection}");
        let token = inspection["token"].as_str().expect("token").to_string();
        let smuggled_install = serde_json::json!({
            "command": "extension_install",
            "args": { "token": token, "consent": true, "role": "owner", "tenantId": 2 }
        })
        .to_string();
        let (status, value) = invoke_json(&server, "bob", &smuggled_install).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "unexpected body: {value}");
        let request = HttpRequest::builder()
            .method(Method::POST)
            .uri("/api/invoke")
            .header(header::CONTENT_TYPE, "application/json")
            .header(front_proxy::PROOF_HEADER, TEST_PROOF)
            .header(front_proxy::REMOTE_USER_HEADER, "bob")
            .header("x-marquee-role", "owner")
            .header("x-marquee-tenant", "2")
            .body(TestBody::from(extension_install_payload(&token, true)))
            .expect("request");
        let response = server
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let value: serde_json::Value =
            serde_json::from_str(&body_text(response).await).expect("json");
        assert_eq!(value["code"], serde_json::json!("EXT_DENIED"));
        assert!(rows_for(&server, "extensions", "test.member.own").is_empty());

        // The member cannot remove the shared pack from anyone.
        let remove = serde_json::json!({
            "command": "extension_remove",
            "args": { "extensionId": id }
        })
        .to_string();
        let (status, value) = invoke_json(&server, "bob", &remove).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "unexpected body: {value}");
        assert_eq!(value["code"], serde_json::json!("EXT_DENIED"));
        let smuggled_remove = serde_json::json!({
            "command": "extension_remove",
            "args": { "extensionId": id, "role": "owner", "tenantId": 2 }
        })
        .to_string();
        let (status, value) = invoke_json(&server, "bob", &smuggled_remove).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "unexpected body: {value}");
        assert_eq!(rows_for(&server, "extensions", id).len(), 2);
        let bob_row = listed(&server, "bob", id).await.expect("still shared");
        assert_eq!(bob_row["ownerManaged"], serde_json::json!(true));
    }

    #[tokio::test]
    async fn pending_token_from_one_subject_is_refused_for_another() {
        let server = build_test_server("extension-pending-subject");
        let _alice = claim_tenant(&server, "alice");
        let _bob = claim_tenant(&server, "bob");
        let package = management_package(
            "test.pending.pack",
            "Pending Pack",
            "1.0.0",
            "globalThis.marquee = {};",
        );
        let (status, inspection) =
            invoke_json(&server, "bob", &extension_inspect_payload(&package)).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {inspection}");
        let token = inspection["token"].as_str().expect("token").to_string();

        // Alice is the owner, so the owner gate passes; the token is still
        // bound to bob and must answer as expired.
        let (status, value) =
            invoke_json(&server, "alice", &extension_install_payload(&token, true)).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(value["code"], serde_json::json!("EXT_PENDING_EXPIRED"));

        // The refused attempt did not consume bob's token, and bob is still a
        // member who cannot install.
        let (status, value) =
            invoke_json(&server, "bob", &extension_install_payload(&token, true)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "unexpected body: {value}");
        assert_eq!(value["code"], serde_json::json!("EXT_DENIED"));
    }

    #[tokio::test]
    async fn cross_tenant_extension_targets_answer_not_found() {
        let server = build_test_server("extension-cross-tenant");
        let alice = claim_tenant(&server, "alice");
        let _bob = claim_tenant(&server, "bob");
        seed_extension(&server, alice, "test.alice.only", "Alice Only");

        for command in ["extension_toggle", "extension_health", "extension_logs"] {
            let args = if command == "extension_toggle" {
                r#""extensionId":"test.alice.only","enabled":false"#
            } else {
                r#""extensionId":"test.alice.only""#
            };
            let payload = format!(r#"{{"command":"{command}","args":{{{args}}}}}"#);
            let (status, value) = invoke_json(&server, "bob", &payload).await;
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "{command} must not reach another tenant: {value}"
            );
            assert_eq!(value["code"], serde_json::json!("NOT_FOUND"));
        }

        // A member cannot remove at all.
        let remove = r#"{"command":"extension_remove","args":{"extensionId":"test.alice.only"}}"#;
        let (status, value) = invoke_json(&server, "bob", remove).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "unexpected body: {value}");
        assert_eq!(value["code"], serde_json::json!("EXT_DENIED"));

        // Transfer the owner role so the remove gate passes, then prove the
        // target is still resolved per tenant.
        server
            .app
            .db
            .with_conn(|conn| crate::db::scoped::console_set_role(conn, "bob", "owner"))
            .expect("transfer owner");
        let (status, value) = invoke_json(&server, "bob", remove).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "unexpected body: {value}");
        assert_eq!(value["code"], serde_json::json!("NOT_FOUND"));

        // Alice is a member now but may still toggle her own row.
        let toggle = r#"{"command":"extension_toggle","args":{"extensionId":"test.alice.only","enabled":false}}"#;
        let (status, toggled) = invoke_json(&server, "alice", toggle).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {toggled}");
        assert_eq!(toggled["enabled"], serde_json::json!(false));
    }

    #[tokio::test]
    async fn extension_upload_over_each_cap_is_rejected() {
        let server = build_test_server("extension-upload-caps");
        let _alice = claim_tenant(&server, "alice");

        let over_mqx = vec![0u8; crate::ext::package::MAX_ARCHIVE_BYTES + 1];
        let (status, value) = upload(&server, "alice", "mqx", over_mqx).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "unexpected body: {value}");
        assert_eq!(value["code"], serde_json::json!("VALIDATION"));

        let over_aether = vec![0u8; crate::ext::aether::MAX_PACK_BYTES as usize + 1];
        let (status, value) = upload(&server, "alice", "aether", over_aether).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "unexpected body: {value}");
        assert_eq!(value["code"], serde_json::json!("VALIDATION"));

        // Under the Aether cap the bound passes and the real parser answers.
        // Extension error codes map to HTTP 500 with the typed code, the same
        // as the other extension errors, so the code is the contract.
        let (status, value) =
            upload(&server, "alice", "aether", br#"{"sources":[]}"#.to_vec()).await;
        assert_eq!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "unexpected body: {value}"
        );
        assert_eq!(value["code"], serde_json::json!("EXT_INVALID"));

        // A valid .mqx under the cap inspects through the raw route.
        let package = management_package(
            "test.upload.pack",
            "Upload Pack",
            "1.0.0",
            "globalThis.marquee = {};",
        );
        let (status, inspection) = upload(&server, "alice", "mqx", package).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {inspection}");
        assert_eq!(inspection["id"], serde_json::json!("test.upload.pack"));
        assert!(inspection["token"]
            .as_str()
            .is_some_and(|token| token.len() == 64));

        // The invoke body has its own bound, separate from the package caps.
        let huge = format!(
            r#"{{"command":"extension_inspect","args":{{"data":"{}"}}}}"#,
            "A".repeat(2 * 1024 * 1024)
        );
        let (status, value) = invoke_json(&server, "alice", &huge).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "unexpected body: {value}");
        assert_eq!(value["code"], serde_json::json!("VALIDATION"));
    }

    #[tokio::test]
    async fn inspect_parses_uploaded_bytes_without_running_package_code() {
        let server = build_test_server("extension-inspect-no-run");
        let _alice = claim_tenant(&server, "alice");
        // This code would throw if the host ever evaluated it.
        let package = management_package(
            "test.inspect.norun",
            "No Run Pack",
            "1.0.0",
            "throw new Error('INSPECT_RAN_CODE');",
        );
        let (status, inspection) =
            invoke_json(&server, "alice", &extension_inspect_payload(&package)).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {inspection}");
        assert_eq!(inspection["id"], serde_json::json!("test.inspect.norun"));

        // Inspect stores nothing: no extension row and no log line exists.
        let (status, list) = invoke_json(
            &server,
            "alice",
            r#"{"command":"extension_list","args":{}}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(!list
            .as_array()
            .expect("list")
            .iter()
            .any(|item| item["id"] == serde_json::json!("test.inspect.norun")));
        let logs: i64 = server
            .app
            .db
            .with_conn(|conn| {
                Ok(conn.query_row(
                    "SELECT COUNT(*) FROM extension_logs WHERE extension_id = ?1",
                    ["test.inspect.norun"],
                    |row| row.get(0),
                )?)
            })
            .expect("log count");
        assert_eq!(logs, 0);
    }

    #[tokio::test]
    async fn extension_inspect_refuses_a_local_path_from_the_web() {
        let server = build_test_server("extension-inspect-path");
        let _alice = claim_tenant(&server, "alice");
        let package = management_package(
            "test.path.pack",
            "Path Pack",
            "1.0.0",
            "globalThis.marquee = {};",
        );
        let path_only = r#"{"command":"extension_inspect","args":{"path":"C:\\packs\\test.mqx"}}"#;
        let (status, value) = invoke_json(&server, "alice", path_only).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "unexpected body: {value}");
        assert_eq!(value["code"], serde_json::json!("VALIDATION"));

        use base64::Engine as _;
        let data = base64::engine::general_purpose::STANDARD.encode(&package);
        let path_and_data = format!(
            r#"{{"command":"extension_inspect","args":{{"data":"{data}","path":"C:\\packs\\test.mqx"}}}}"#
        );
        let (status, value) = invoke_json(&server, "alice", &path_and_data).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "unexpected body: {value}");
        assert_eq!(value["code"], serde_json::json!("VALIDATION"));
    }

    const AETHER_IMPORT_ID: &str = "app.marquee.aether-import-test";
    const AETHER_CODE_SENTINEL: &str = "AETHER_CODE_SENTINEL";
    const AETHER_CREDENTIAL_SENTINEL: &str = "AETHER_CREDENTIAL_SENTINEL";
    /// A test-only Aether pack whose code would throw if the import ever ran
    /// it, and whose code and referer carry leak sentinels.
    const AETHER_IMPORT_TEST_PACK: &str = r#"{
  "version": "1.0.0",
  "sources": [{
    "id": "app.marquee.aether-import-test",
    "name": "Aether Import Test",
    "version": "1.0.0",
    "hosts": ["https://media.example.com"],
    "code": "const marker = \"AETHER_CODE_SENTINEL\"; throw new Error(\"AETHER_IMPORT_RAN_CODE\"); globalThis.marquee = { \"pstream.resolve\": function () { return { streams: [{ url: \"https://media.example.com/film.mp4\", kind: \"mp4\", headers: { referer: \"AETHER_CREDENTIAL_SENTINEL\" } }], embeds: [] }; } };"
  }]
}"#;

    #[tokio::test]
    async fn aether_pack_import_is_owner_only_and_installs_disabled_in_the_owner_tenant() {
        let server = build_test_server("aether-import-owner");
        let alice = claim_tenant(&server, "alice");
        let bob = claim_tenant(&server, "bob");

        // A member cannot import, even through the bounded upload route.
        let (status, value) = upload(
            &server,
            "bob",
            "aether",
            AETHER_IMPORT_TEST_PACK.as_bytes().to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "unexpected body: {value}");
        assert_eq!(value["code"], serde_json::json!("EXT_DENIED"));

        // The owner imports the uploaded pack. The throwing code proves the
        // import parses and stores without executing package code.
        let (status, result) = upload(
            &server,
            "alice",
            "aether",
            AETHER_IMPORT_TEST_PACK.as_bytes().to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {result}");
        assert_eq!(result["installed"], serde_json::json!([AETHER_IMPORT_ID]));
        assert_eq!(result["dropped"], serde_json::json!(0));
        assert_eq!(result["warnings"], serde_json::json!([]));

        let text = serde_json::to_string(&result).expect("import json");
        for forbidden in [
            AETHER_CODE_SENTINEL,
            AETHER_CREDENTIAL_SENTINEL,
            "AETHER_IMPORT_RAN_CODE",
        ] {
            assert!(
                !text.contains(forbidden),
                "the import result leaked {forbidden}: {text}"
            );
        }
        let lower = text.to_ascii_lowercase();
        for pattern in [
            "token",
            "secret",
            "authorization",
            "bearer ",
            "manifestjson",
            "storage",
        ] {
            assert!(
                !lower.contains(pattern),
                "the import result matched {pattern}: {text}"
            );
        }

        // The row is in the owner tenant, disabled, with server-assigned trust.
        let read = r#"{"command":"extension_list","args":{}}"#;
        let (status, list) = invoke_json(&server, "alice", read).await;
        assert_eq!(status, StatusCode::OK);
        let row = list
            .as_array()
            .expect("list")
            .iter()
            .find(|item| item["id"] == serde_json::json!(AETHER_IMPORT_ID))
            .expect("imported row")
            .clone();
        assert_eq!(row["enabled"], serde_json::json!(false));
        assert_eq!(row["trust"], serde_json::json!("community"));
        assert_eq!(row["apiVersion"], serde_json::json!("1.1"));
        assert!(row["capabilities"]
            .as_array()
            .expect("capabilities")
            .contains(&serde_json::json!("pstream")));

        // The owner's import reaches the member as their own disabled copy,
        // marked as owner managed. The owner's row carries no such mark.
        assert!(row.get("ownerManaged").is_none());
        let (status, bob_list) = invoke_json(&server, "bob", read).await;
        assert_eq!(status, StatusCode::OK);
        let bob_row = bob_list
            .as_array()
            .expect("list")
            .iter()
            .find(|item| item["id"] == serde_json::json!(AETHER_IMPORT_ID))
            .expect("member copy")
            .clone();
        assert_eq!(bob_row["enabled"], serde_json::json!(false));
        assert_eq!(bob_row["trust"], serde_json::json!("community"));
        assert_eq!(bob_row["ownerManaged"], serde_json::json!(true));
        assert_eq!(bob_row["codeSha256"], row["codeSha256"]);
        let logs_payload = serde_json::json!({
            "command": "extension_logs",
            "args": { "extensionId": AETHER_IMPORT_ID }
        })
        .to_string();
        let (status, logs) = invoke_json(&server, "alice", &logs_payload).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {logs}");
        assert!(logs
            .as_array()
            .expect("logs")
            .iter()
            .any(|entry| entry["message"]
                .as_str()
                .is_some_and(|message| message.contains("disabled by default"))));
        // The member's log view is their own and holds none of the owner's lines.
        let (status, bob_logs) = invoke_json(&server, "bob", &logs_payload).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {bob_logs}");
        assert_eq!(bob_logs, serde_json::json!([]));

        // Rows reach both tenants; logs bind the owner tenant only.
        let (row_tenants, log_tenants) = server
            .app
            .db
            .with_conn(|conn| {
                let mut rows = conn
                    .prepare("SELECT tenant_id FROM extensions WHERE id = ?1 ORDER BY tenant_id")?;
                let row_tenants = rows
                    .query_map([AETHER_IMPORT_ID], |row| row.get(0))?
                    .collect::<Result<Vec<i64>, _>>()?;
                let mut logs = conn.prepare(
                    "SELECT DISTINCT tenant_id FROM extension_logs
                      WHERE extension_id = ?1 ORDER BY tenant_id",
                )?;
                let log_tenants = logs
                    .query_map([AETHER_IMPORT_ID], |row| row.get(0))?
                    .collect::<Result<Vec<i64>, _>>()?;
                Ok::<_, AppError>((row_tenants, log_tenants))
            })
            .expect("tenant rows");
        assert_eq!(row_tenants, vec![alice, bob]);
        assert_eq!(log_tenants, vec![alice]);
        assert_ne!(alice, bob);
    }

    #[tokio::test]
    async fn aether_pack_import_url_refuses_a_local_path_and_bad_hosts() {
        let server = build_test_server("aether-import-url");
        let _alice = claim_tenant(&server, "alice");
        let _bob = claim_tenant(&server, "bob");

        let cases = [
            (
                serde_json::json!({ "source": r"C:\packs\pack.json" }),
                StatusCode::BAD_REQUEST,
                "VALIDATION",
            ),
            (
                serde_json::json!({ "source": "/tmp/pack.json" }),
                StatusCode::BAD_REQUEST,
                "VALIDATION",
            ),
            (
                serde_json::json!({ "source": "file:///tmp/pack.json" }),
                StatusCode::BAD_REQUEST,
                "VALIDATION",
            ),
            (
                serde_json::json!({ "source": "http://packs.example.com/list.json" }),
                StatusCode::BAD_REQUEST,
                "VALIDATION",
            ),
            (
                serde_json::json!({ "source": "https://user:secret@packs.example.com/list.json" }),
                StatusCode::FORBIDDEN,
                "EXT_DENIED",
            ),
            (
                serde_json::json!({ "source": "https://packs.example.com:8443/list.json" }),
                StatusCode::FORBIDDEN,
                "EXT_DENIED",
            ),
            (
                serde_json::json!({ "source": "https://localhost/list.json" }),
                StatusCode::FORBIDDEN,
                "EXT_DENIED",
            ),
            (
                serde_json::json!({ "source": "https://192.168.50.20/list.json" }),
                StatusCode::FORBIDDEN,
                "EXT_DENIED",
            ),
            (
                serde_json::json!({ "source": "https://netflix.com/list.json" }),
                StatusCode::FORBIDDEN,
                "EXT_DENIED",
            ),
            (
                serde_json::json!({ "path": r"C:\packs\pack.json" }),
                StatusCode::BAD_REQUEST,
                "VALIDATION",
            ),
            (
                serde_json::json!({
                    "source": "https://packs.example.com/list.json",
                    "path": r"C:\packs\pack.json"
                }),
                StatusCode::BAD_REQUEST,
                "VALIDATION",
            ),
        ];
        for (args, expected_status, expected_code) in cases {
            let payload =
                serde_json::json!({ "command": "aether_pack_import", "args": args }).to_string();
            let (status, value) = invoke_json(&server, "alice", &payload).await;
            assert_eq!(
                status, expected_status,
                "{payload} must be refused: {value}"
            );
            assert_eq!(value["code"], serde_json::json!(expected_code), "{payload}");
        }

        // A member is refused by the owner gate before any fetch starts.
        let member_payload = serde_json::json!({
            "command": "aether_pack_import",
            "args": { "source": "https://packs.example.com/list.json" }
        })
        .to_string();
        let (status, value) = invoke_json(&server, "bob", &member_payload).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "unexpected body: {value}");
        assert_eq!(value["code"], serde_json::json!("EXT_DENIED"));

        // Every refusal wrote no extension row.
        let count: i64 = server
            .app
            .db
            .with_conn(|conn| {
                Ok(conn.query_row(
                    "SELECT COUNT(*) FROM extensions WHERE id = ?1",
                    [AETHER_IMPORT_ID],
                    |row| row.get(0),
                )?)
            })
            .expect("row count");
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn aether_pack_import_refuses_a_missing_or_reserved_subject() {
        let server = build_test_server("aether-import-subject");
        let payload = serde_json::json!({
            "command": "aether_pack_import",
            "args": { "source": "https://packs.example.com/list.json" }
        })
        .to_string();

        // No front proxy proof at all.
        let request = HttpRequest::builder()
            .method(Method::POST)
            .uri("/api/invoke")
            .header(header::CONTENT_TYPE, "application/json")
            .body(TestBody::from(payload.clone()))
            .expect("request");
        let response = server
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        for subject in ["   ", crate::db::scoped::MAINTENANCE_SUBJECT] {
            let (status, value) = invoke_json(&server, subject, &payload).await;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "subject {subject:?} must be refused: {value}"
            );
            assert_eq!(value["code"], serde_json::json!("UNAUTHORIZED"));

            // The upload route refuses the same subjects.
            let (status, value) =
                upload(&server, subject, "aether", br#"{"sources":[]}"#.to_vec()).await;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "subject {subject:?} must be refused on upload: {value}"
            );
            assert_eq!(value["code"], serde_json::json!("UNAUTHORIZED"));
        }
    }

    #[tokio::test]
    async fn install_without_consent_answers_ext_consent_required() {
        let server = build_test_server("extension-consent");
        let _alice = claim_tenant(&server, "alice");
        let package = management_package(
            "test.consent.pack",
            "Consent Pack",
            "1.0.0",
            "globalThis.marquee = {};",
        );
        let (status, inspection) =
            invoke_json(&server, "alice", &extension_inspect_payload(&package)).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {inspection}");
        let token = inspection["token"].as_str().expect("token").to_string();

        let (status, value) =
            invoke_json(&server, "alice", &extension_install_payload(&token, false)).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(value["code"], serde_json::json!("EXT_CONSENT_REQUIRED"));

        // The failed consent click did not consume the token.
        let (status, installed) =
            invoke_json(&server, "alice", &extension_install_payload(&token, true)).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {installed}");
        assert_eq!(installed["id"], serde_json::json!("test.consent.pack"));
    }

    #[tokio::test]
    async fn extension_logs_never_leak_another_tenant_or_a_secret() {
        let server = build_test_server("extension-logs-safe");
        let alice = claim_tenant(&server, "alice");
        let _bob = claim_tenant(&server, "bob");
        seed_extension(&server, alice, "test.alice.logs", "Alice Logs");
        server
            .app
            .db
            .with_conn(|conn| {
                crate::db::extensions::insert_log(
                    conn,
                    alice,
                    "test.alice.logs",
                    "info",
                    "source answered token=LOG_SECRET_VALUE",
                )
            })
            .expect("seed log");

        let payload = r#"{"command":"extension_logs","args":{"extensionId":"test.alice.logs"}}"#;
        let (status, value) = invoke_json(&server, "bob", payload).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "unexpected body: {value}");
        assert_eq!(value["code"], serde_json::json!("NOT_FOUND"));

        let (status, logs) = invoke_json(&server, "alice", payload).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {logs}");
        let text = serde_json::to_string(&logs).expect("logs json");
        assert!(
            text.contains("[redacted]"),
            "the secret marker was not redacted: {text}"
        );
        for sentinel in [
            "LOG_SECRET_VALUE",
            EXTENSION_CODE_SENTINEL,
            EXTENSION_MANIFEST_SENTINEL,
            EXTENSION_STORAGE_SENTINEL,
        ] {
            assert!(
                !text.contains(sentinel),
                "the logs leaked {sentinel}: {text}"
            );
        }
    }

    // -----------------------------------------------------------------------
    // Stremio addons over the web surface, against a mock upstream.
    // -----------------------------------------------------------------------

    fn ensure_stremio_secret_store() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let dir = std::env::temp_dir().join(format!(
                "marquee-stremio-dispatch-tests-{}",
                std::process::id()
            ));
            let _ = std::fs::create_dir_all(&dir);
            crate::security::keyring::init_secret_store_path(dir.join("marquee-secret-store.json"));
        });
    }

    fn stremio_mock(id: &str, secret: &str) -> crate::stremio::mock::MockStremioUpstream {
        let manifest = serde_json::json!({
            "id": id,
            "name": "Example Streams",
            "version": "1.2.0",
            "resources": ["stream"],
            "types": ["movie", "series"],
            "idPrefixes": ["tt"]
        });
        let streams = serde_json::json!({
            "streams": [
                {
                    "name": "Sample 1080p",
                    "title": "Playable file",
                    "url": format!("https://cdn.example.com/clip.mp4?token={secret}"),
                    "subtitles": [
                        {"id": "en", "url": "https://cdn.example.com/en.vtt", "lang": "en"},
                        {"id": "de", "url": format!("https://cdn.example.com/de.vtt?token={secret}"), "lang": "de"}
                    ]
                },
                {
                    "name": "Watch page",
                    "externalUrl": "https://watch.example.com/title/tt0137523"
                },
                {
                    "name": "Token page",
                    "externalUrl": format!("https://watch.example.com/token?access_token={secret}")
                }
            ]
        });
        crate::stremio::mock::MockStremioUpstream::new(manifest, streams)
    }

    fn seed_stremio_movie(server: &TestServer) {
        server
            .app
            .db
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO titles
                        (kind, title, sort_title, year, runtime_min, status,
                         metadata_json, fetched_at, updated_at)
                      VALUES ('movie', 'Fight Club', 'fight club', 1999, 139,
                              'Released', '{}', 100, 100)",
                    [],
                )?;
                let id = conn.last_insert_rowid();
                for (source, external) in [("tmdb", "550"), ("imdb", "tt0137523")] {
                    conn.execute(
                        "INSERT INTO external_ids
                            (title_id, source, external_id, kind, is_primary, confidence,
                             season_offset, episode_offset, updated_at)
                          VALUES (?1, ?2, ?3, 'movie', 1, 1.0, 0, 0, 100)",
                        rusqlite::params![id, source, external],
                    )?;
                }
                Ok(())
            })
            .expect("seed movie");
    }

    fn stremio_command(command: &str, args: serde_json::Value) -> String {
        serde_json::json!({ "command": command, "args": args }).to_string()
    }

    #[tokio::test]
    async fn stremio_commands_refuse_a_missing_or_reserved_subject() {
        ensure_stremio_secret_store();
        let server = build_stremio_test_server(
            "stremio-subject",
            stremio_mock("com.example.web-subject", "subject-secret"),
        );
        let payloads = [
            stremio_command(
                "stremio_addon_add",
                serde_json::json!({ "manifestUrl": "https://addons.example.com/manifest.json" }),
            ),
            stremio_command("stremio_addon_list", serde_json::json!({})),
            stremio_command(
                "stremio_addon_remove",
                serde_json::json!({ "addonId": "com.example.web-subject" }),
            ),
            stremio_command(
                "stremio_addon_toggle",
                serde_json::json!({ "addonId": "com.example.web-subject", "enabled": false }),
            ),
            stremio_command(
                "stremio_addon_streams",
                serde_json::json!({ "input": { "titleId": "tmdb:movie:550" } }),
            ),
            stremio_command(
                "stremio_addon_health",
                serde_json::json!({ "addonId": "com.example.web-subject" }),
            ),
            stremio_command(
                "stremio_addon_open",
                serde_json::json!({
                    "addonId": "com.example.web-subject",
                    "externalUrl": "https://watch.example.com/title"
                }),
            ),
            stremio_command(
                "stremio_addon_plan",
                serde_json::json!({ "input": { "addonId": "com.example.web-subject", "videoId": "tt0137523" } }),
            ),
            stremio_command(
                "stremio_addon_progress_set",
                serde_json::json!({ "input": {
                    "titleId": "tmdb:movie:550", "videoId": "tt0137523",
                    "addonId": "com.example.web-subject", "event": "progress",
                    "positionSec": 1, "durationSec": 100
                } }),
            ),
        ];
        for subject in ["   ", crate::db::scoped::MAINTENANCE_SUBJECT] {
            for payload in &payloads {
                let (status, value) = invoke_json(&server, subject, payload).await;
                assert_eq!(
                    status,
                    StatusCode::UNAUTHORIZED,
                    "subject {subject:?} must be refused for {payload}: {value}"
                );
                assert_eq!(value["code"], serde_json::json!("UNAUTHORIZED"));
            }
        }

        // No front proxy proof at all is refused before dispatch too.
        let request = HttpRequest::builder()
            .method(Method::POST)
            .uri("/api/invoke")
            .header(header::CONTENT_TYPE, "application/json")
            .body(TestBody::from(
                r#"{"command":"stremio_addon_list","args":{}}"#,
            ))
            .expect("request");
        let response = server
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn stremio_arguments_refuse_smuggled_fields_at_both_levels() {
        ensure_stremio_secret_store();
        let server = build_stremio_test_server(
            "stremio-strict",
            stremio_mock("com.example.web-strict", "strict-secret"),
        );
        let payloads = [
            // Top level smuggles: a tenant, a token, a URL and a local path
            // have no documented field to ride in.
            stremio_command(
                "stremio_addon_add",
                serde_json::json!({ "manifestUrl": "https://addons.example.com/manifest.json", "tenantId": 9 }),
            ),
            stremio_command("stremio_addon_list", serde_json::json!({ "tenantId": 9 })),
            stremio_command(
                "stremio_addon_remove",
                serde_json::json!({ "addonId": "com.example.web-strict", "url": "https://evil.example.com/x.mp4" }),
            ),
            stremio_command(
                "stremio_addon_toggle",
                serde_json::json!({ "addonId": "com.example.web-strict", "enabled": true, "token": "abc" }),
            ),
            stremio_command(
                "stremio_addon_health",
                serde_json::json!({ "addonId": "com.example.web-strict", "header": "Authorization: Bearer x" }),
            ),
            stremio_command(
                "stremio_addon_open",
                serde_json::json!({ "addonId": "com.example.web-strict", "externalUrl": "https://watch.example.com/a", "path": "D:\\secret" }),
            ),
            // Nested input smuggles.
            stremio_command(
                "stremio_addon_streams",
                serde_json::json!({ "input": { "titleId": "tmdb:movie:550", "url": "https://evil.example.com/x.mp4" } }),
            ),
            stremio_command(
                "stremio_addon_plan",
                serde_json::json!({ "input": { "addonId": "com.example.web-strict", "videoId": "tt0137523", "url": "https://evil.example.com/x.mp4" } }),
            ),
            stremio_command(
                "stremio_addon_progress_set",
                serde_json::json!({ "input": {
                    "titleId": "tmdb:movie:550", "videoId": "tt0137523",
                    "addonId": "com.example.web-strict", "event": "progress",
                    "positionSec": 1, "durationSec": 100, "tenantId": 9
                } }),
            ),
        ];
        for payload in &payloads {
            let (status, value) = invoke_json(&server, "alice", payload).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "{payload} must be refused: {value}"
            );
            assert_eq!(value["code"], serde_json::json!("VALIDATION"));
        }

        // A refused add writes nothing.
        let (status, list) = invoke_json(
            &server,
            "alice",
            &stremio_command("stremio_addon_list", serde_json::json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(list, serde_json::json!([]));
    }

    #[tokio::test]
    async fn stremio_add_list_toggle_health_open_and_remove_flow() {
        ensure_stremio_secret_store();
        let secret = format!("web-flow-secret-{}", std::process::id());
        let addon_id = "com.example.web-flow";
        let server = build_stremio_test_server("stremio-flow", stremio_mock(addon_id, &secret));

        let empty_list = stremio_command("stremio_addon_list", serde_json::json!({}));
        let (status, list) = invoke_json(&server, "alice", &empty_list).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(list, serde_json::json!([]), "the nine must not stay 501");

        let add = stremio_command(
            "stremio_addon_add",
            serde_json::json!({ "manifestUrl": format!("https://addons.example.com/{secret}/manifest.json") }),
        );
        let (status, info) = invoke_json(&server, "alice", &add).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {info}");
        assert_eq!(info["id"], serde_json::json!(addon_id));
        assert_eq!(info["manifestUrl"], serde_json::json!(""));
        let wire = info.to_string();
        assert!(!wire.contains(&secret), "{wire}");
        assert!(!wire.contains("addons.example.com"), "{wire}");

        let (status, list) = invoke_json(&server, "alice", &empty_list).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(list.as_array().expect("list").len(), 1);
        let (status, bob_list) = invoke_json(&server, "bob", &empty_list).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bob_list, serde_json::json!([]));

        // Cross-tenant targets answer exactly like unknown ids.
        for payload in [
            stremio_command(
                "stremio_addon_toggle",
                serde_json::json!({ "addonId": addon_id, "enabled": false }),
            ),
            stremio_command(
                "stremio_addon_health",
                serde_json::json!({ "addonId": addon_id }),
            ),
            stremio_command(
                "stremio_addon_open",
                serde_json::json!({ "addonId": addon_id, "externalUrl": "https://watch.example.com/title" }),
            ),
            stremio_command(
                "stremio_addon_remove",
                serde_json::json!({ "addonId": addon_id }),
            ),
        ] {
            let (status, value) = invoke_json(&server, "bob", &payload).await;
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "bob must not reach alice addon: {payload}: {value}"
            );
            assert_eq!(value["code"], serde_json::json!("NOT_FOUND"));
        }

        let toggle = stremio_command(
            "stremio_addon_toggle",
            serde_json::json!({ "addonId": addon_id, "enabled": false }),
        );
        let (status, info) = invoke_json(&server, "alice", &toggle).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {info}");
        assert_eq!(info["enabled"], serde_json::json!(false));

        let health = stremio_command(
            "stremio_addon_health",
            serde_json::json!({ "addonId": addon_id }),
        );
        let (status, health) = invoke_json(&server, "alice", &health).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {health}");
        assert_eq!(health["ok"], serde_json::json!(true));
        assert!(!health.to_string().contains(&secret));

        // Re-enable before the open checks: a disabled addon refuses opens.
        let enable = stremio_command(
            "stremio_addon_toggle",
            serde_json::json!({ "addonId": addon_id, "enabled": true }),
        );
        let (status, info) = invoke_json(&server, "alice", &enable).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {info}");
        assert_eq!(info["enabled"], serde_json::json!(true));

        let open = stremio_command(
            "stremio_addon_open",
            serde_json::json!({ "addonId": addon_id, "externalUrl": "https://watch.example.com/title/tt0137523" }),
        );
        let (status, opened) = invoke_json(&server, "alice", &open).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {opened}");
        assert_eq!(
            opened["url"],
            serde_json::json!("https://watch.example.com/title/tt0137523")
        );
        assert_eq!(
            opened["displayHost"],
            serde_json::json!("watch.example.com")
        );

        // A token-bearing handoff is refused and the secret never echoes.
        let token_open = stremio_command(
            "stremio_addon_open",
            serde_json::json!({ "addonId": addon_id, "externalUrl": format!("https://watch.example.com/title?token={secret}") }),
        );
        let (status, value) = invoke_json(&server, "alice", &token_open).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "unexpected body: {value}");
        assert_eq!(value["code"], serde_json::json!("EXT_DENIED"));
        assert!(!value.to_string().contains(&secret));

        // A disabled addon refuses the open, exactly as on desktop.
        let (status, _) = invoke_json(&server, "alice", &toggle).await;
        assert_eq!(status, StatusCode::OK);
        let (status, value) = invoke_json(&server, "alice", &open).await;
        assert_eq!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "unexpected body: {value}"
        );
        assert_eq!(value["code"], serde_json::json!("EXT_DISABLED"));

        let remove = stremio_command(
            "stremio_addon_remove",
            serde_json::json!({ "addonId": addon_id }),
        );
        let (status, _) = invoke_json(&server, "alice", &remove).await;
        assert_eq!(status, StatusCode::OK);
        let (status, list) = invoke_json(&server, "alice", &empty_list).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(list, serde_json::json!([]));

        // The same addon id installs cleanly in the other tenant afterwards.
        let (status, info) = invoke_json(&server, "bob", &add).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {info}");
        assert_eq!(info["id"], serde_json::json!(addon_id));
    }

    #[tokio::test]
    async fn stremio_streams_plan_and_progress_are_tenant_bound_and_same_origin() {
        ensure_stremio_secret_store();
        let secret = format!("web-streams-secret-{}", std::process::id());
        let addon_id = "com.example.web-streams";
        let server = build_stremio_test_server("stremio-streams", stremio_mock(addon_id, &secret));
        seed_stremio_movie(&server);

        let add = stremio_command(
            "stremio_addon_add",
            serde_json::json!({ "manifestUrl": "https://addons.example.com/manifest.json" }),
        );
        let (status, _) = invoke_json(&server, "alice", &add).await;
        assert_eq!(status, StatusCode::OK);

        let streams = stremio_command(
            "stremio_addon_streams",
            serde_json::json!({ "input": { "titleId": "tmdb:movie:550", "season": null, "episode": null } }),
        );
        let (status, result) = invoke_json(&server, "alice", &streams).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {result}");
        let wire = result.to_string();
        assert!(!wire.contains(&secret), "{wire}");
        assert!(!wire.contains("cdn.example.com"), "{wire}");
        let items = result["streams"].as_array().expect("streams");
        assert_eq!(items.len(), 2, "token handoff dropped: {wire}");
        let playable = items
            .iter()
            .find(|item| item["playable"] == serde_json::json!(true))
            .expect("playable");
        let playable_url = playable["url"].as_str().expect("playable url");
        assert!(
            playable_url.starts_with("/extension-stream/"),
            "{playable_url}"
        );
        assert_eq!(playable["subtitles"].as_array().expect("subs").len(), 1);
        assert!(playable["subtitles"][0]["url"]
            .as_str()
            .expect("subtitle url")
            .starts_with("/extension-stream/"));

        let (status, bob_result) = invoke_json(&server, "bob", &streams).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {bob_result}");
        assert_eq!(bob_result["streams"], serde_json::json!([]));
        assert_eq!(bob_result["queriedAddons"], serde_json::json!([]));

        let plan_payload = stremio_command(
            "stremio_addon_plan",
            serde_json::json!({ "input": { "addonId": addon_id, "videoId": "tt0137523", "streamIndex": 0, "startPositionSec": null } }),
        );
        let (status, plan) = invoke_json(&server, "alice", &plan_payload).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {plan}");
        let wire = plan.to_string();
        assert!(!wire.contains(&secret), "{wire}");
        assert!(!wire.contains("cdn.example.com"), "{wire}");
        assert!(!wire.contains("addons.example.com"), "{wire}");
        let plan_url = plan["url"].as_str().expect("plan url");
        assert!(plan_url.starts_with("/extension-stream/"), "{plan_url}");
        assert_eq!(plan["variants"][0]["url"], plan["url"]);
        assert_eq!(plan["sourcePage"], serde_json::json!(""));
        assert_eq!(plan["subtitles"].as_array().expect("subs").len(), 1);

        // Bob cannot plan through alice addon, and the proxy entry behind
        // alice plan answers not found for him without any upstream fetch.
        let (status, value) = invoke_json(&server, "bob", &plan_payload).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "unexpected body: {value}");
        assert_eq!(value["code"], serde_json::json!("NOT_FOUND"));
        let response = server
            .router
            .clone()
            .oneshot(authed_as(
                "bob",
                HttpRequest::builder().method(Method::GET).uri(plan_url),
            ))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        let progress = stremio_command(
            "stremio_addon_progress_set",
            serde_json::json!({ "input": {
                "titleId": "tmdb:movie:550", "videoId": "tt0137523",
                "addonId": addon_id, "event": "progress",
                "positionSec": 90, "durationSec": 100, "paused": false
            } }),
        );
        let (status, summary) = invoke_json(&server, "alice", &progress).await;
        assert_eq!(status, StatusCode::OK, "unexpected body: {summary}");
        assert_eq!(summary["percent"], serde_json::json!(90));

        let (status, value) = invoke_json(&server, "bob", &progress).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "unexpected body: {value}");
        assert_eq!(value["code"], serde_json::json!("NOT_FOUND"));

        // A video id that does not belong to the title is refused.
        let wrong = stremio_command(
            "stremio_addon_progress_set",
            serde_json::json!({ "input": {
                "titleId": "tmdb:movie:550", "videoId": "tt9999999",
                "addonId": addon_id, "event": "progress",
                "positionSec": 1, "durationSec": 100, "paused": false
            } }),
        );
        let (status, value) = invoke_json(&server, "alice", &wrong).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "unexpected body: {value}");
        assert_eq!(value["code"], serde_json::json!("VALIDATION"));
    }

    fn profiled(server: &mut TestServer, server_timing: bool) -> Arc<Profiler> {
        let profiler = Arc::new(Profiler::new(crate::profiling::ProfilingConfig {
            server_timing,
            resource_log: None,
            metrics_bind: None,
        }));
        server.router = router_with_profiling(
            ServerState {
                app: Arc::clone(&server.app),
                dist_dir: server.root.join("dist"),
            },
            FrontProxyConfig::from_secret(Some(TEST_PROOF.to_string())),
            Some(Arc::clone(&profiler)),
        );
        profiler
    }

    async fn metrics_as(server: &TestServer, subject: &str) -> (StatusCode, String) {
        let response = server
            .router
            .clone()
            .oneshot(authed_as(
                subject,
                HttpRequest::builder().uri("/api/metrics"),
            ))
            .await
            .expect("response");
        let status = response.status();
        (status, body_text(response).await)
    }

    const SETTINGS_GET: &str = r#"{"command":"settings_get","args":{}}"#;

    #[tokio::test]
    async fn metrics_route_is_not_found_when_profiling_is_off() {
        let server = build_test_server("metrics-off");
        let (status, _) = invoke_json(&server, "alice", SETTINGS_GET).await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = metrics_as(&server, "alice").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(!body.contains("marquee_"), "unexpected body: {body}");
    }

    #[tokio::test]
    async fn metrics_route_answers_only_the_owner() {
        let mut server = build_test_server("metrics-owner");
        profiled(&mut server, false);
        let (status, _) = invoke_json(&server, "alice", SETTINGS_GET).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = invoke_json(&server, "bob", SETTINGS_GET).await;
        assert_eq!(status, StatusCode::OK);

        let (status, _) = metrics_as(&server, "bob").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = metrics_as(&server, "carol").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let carol_exists = server
            .app
            .db
            .with_conn(|conn| crate::db::scoped::resolve(conn, "carol"))
            .expect("resolve");
        assert!(
            carol_exists.is_none(),
            "a metrics read must not claim a user"
        );

        let response = server
            .router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/metrics")
                    .header(front_proxy::REMOTE_USER_HEADER, "alice")
                    .body(TestBody::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let (status, body) = metrics_as(&server, "alice").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains(
            "marquee_http_request_duration_seconds_count{route=\"/api/invoke\",method=\"POST\",status=\"2xx\"} 2"
        ));
        assert!(body.contains(
            "marquee_invoke_duration_seconds_count{command=\"settings_get\",outcome=\"ok\"} 2"
        ));
        assert!(body.contains("route=\"/api/metrics\""));
        assert!(!body.contains("alice") && !body.contains("bob") && !body.contains("carol"));
    }

    #[tokio::test]
    async fn profiling_labels_static_files_and_counts_their_bytes() {
        let mut server = build_test_server("metrics-static");
        profiled(&mut server, false);
        let (status, _) = invoke_json(&server, "alice", SETTINGS_GET).await;
        assert_eq!(status, StatusCode::OK);
        let response = server
            .router
            .clone()
            .oneshot(authed(HttpRequest::builder().uri("/assets/app.js")))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_LENGTH)
                .expect("length"),
            "15"
        );
        assert_eq!(body_text(response).await, "console.log(1);");
        let (_, body) = metrics_as(&server, "alice").await;
        assert!(
            body.contains("marquee_http_response_bytes_total{route=\"static\"} 15\n"),
            "unexpected metrics: {body}"
        );
    }

    #[tokio::test]
    async fn unknown_commands_fold_into_one_label() {
        let mut server = build_test_server("metrics-unknown");
        profiled(&mut server, false);
        for name in ["made_up_one", "made_up_two"] {
            let payload = format!(r#"{{"command":"{name}","args":{{}}}}"#);
            let (status, _) = invoke_json(&server, "alice", &payload).await;
            assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
        }
        let (_, body) = metrics_as(&server, "alice").await;
        assert!(body.contains(
            "marquee_invoke_duration_seconds_count{command=\"unknown\",outcome=\"NOT_IMPLEMENTED\"} 2"
        ));
        assert!(!body.contains("made_up"));
    }

    #[tokio::test]
    async fn server_timing_is_sent_only_when_asked_for() {
        let mut server = build_test_server("metrics-timing");
        let plain = server
            .router
            .clone()
            .oneshot(invoke_request(SETTINGS_GET))
            .await
            .expect("response");
        assert!(plain
            .headers()
            .get(profiling::http::SERVER_TIMING_HEADER)
            .is_none());

        profiled(&mut server, false);
        let metrics_only = server
            .router
            .clone()
            .oneshot(invoke_request(SETTINGS_GET))
            .await
            .expect("response");
        assert!(metrics_only
            .headers()
            .get(profiling::http::SERVER_TIMING_HEADER)
            .is_none());

        // Database timings come from the process-wide recorder, as in the
        // server binary. Installing it here only adds recording to other tests.
        crate::profiling::install(profiled(&mut server, true));
        let timed = server
            .router
            .clone()
            .oneshot(invoke_request(SETTINGS_GET))
            .await
            .expect("response");
        let value = timed
            .headers()
            .get(profiling::http::SERVER_TIMING_HEADER)
            .expect("server timing")
            .to_str()
            .expect("text")
            .to_string();
        assert!(value.starts_with("db;dur="), "unexpected header: {value}");
        assert!(value.contains("total;dur="), "unexpected header: {value}");
    }
}
