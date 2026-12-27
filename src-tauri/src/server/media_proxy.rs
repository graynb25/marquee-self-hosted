// Authenticated same-origin media routes.
//
// One front proxy signs the user in. The middleware in front_proxy.rs has
// already checked the shared proof header and the Remote-User subject by
// the time a handler here runs, exactly as on POST /api/invoke. This module
// replaces the loopback trust boundary of the copied desktop proxy: the
// browser reaches a media server only through /media/{server_id}/... on the
// main server, after the subject's tenant is shown to own that server row.
// The upstream credential is read from the encrypted secret store on the
// server side, injected as a header by the copied forwarding core, and
// never appears in a response header, a rewritten playlist or a log line.
//
// Cross-tenant and unknown servers answer as not found. A subject learns
// nothing about another tenant's servers from a media URL, so the failure
// for a missing credential is the same not found.

use std::sync::Arc;

use axum::extract::{Extension, Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};

use crate::db::scoped;
use crate::jellyfin::client::ClientIdentity;
use crate::security::keyring;

use super::front_proxy::RemoteUser;
use super::{error_response, percent_decode, ServerState};

fn plain(status: StatusCode, message: &'static str) -> Response {
    (status, message).into_response()
}

/// Split `/media/{server_id}/{rest}` into the decoded server id and the
/// still percent-encoded rest path. The copied forwarding core expects the
/// encoded rest shape its allowlist checks were written against, so only
/// the server id segment is decoded here. A bare `/media/{server_id}`
/// yields an empty rest and answers not found in the handler.
fn parse_media_path(raw_path: &str) -> Option<(String, String)> {
    let segments: Vec<&str> = raw_path.split('/').collect();
    if segments.len() < 3 || !segments[0].is_empty() || segments[1] != "media" {
        return None;
    }
    let server_id = percent_decode(segments[2])?;
    if server_id.is_empty() {
        return None;
    }
    let prefix_len = 1 + "media".len() + 1 + segments[2].len() + 1;
    let rest = raw_path.get(prefix_len..).unwrap_or("").to_string();
    Some((server_id, rest))
}

pub(super) async fn media_handler(
    State(state): State<Arc<ServerState>>,
    Extension(subject): Extension<RemoteUser>,
    request: Request,
) -> Response {
    if request.method() != Method::GET && request.method() != Method::HEAD {
        return plain(
            StatusCode::METHOD_NOT_ALLOWED,
            "Only GET and HEAD are proxied.",
        );
    }
    let raw_path = request.uri().path().to_string();
    let Some((server_id, rest)) = parse_media_path(&raw_path) else {
        return plain(StatusCode::NOT_FOUND, "That media server was not found.");
    };
    if rest.is_empty() {
        return plain(StatusCode::NOT_FOUND, "That media server was not found.");
    }

    let subject_subject = subject.0.clone();
    let scope = match state
        .app
        .db
        .run(move |conn| scoped::resolve_or_claim(conn, &subject_subject))
        .await
    {
        Ok(scope) => scope,
        Err(error) => return error_response(error),
    };
    let lookup_subject = server_id.clone();
    let server = match state
        .app
        .db
        .run(move |conn| scoped::media_server(conn, scope, &lookup_subject))
        .await
    {
        Ok(Some(server)) => server,
        Ok(None) => {
            return plain(StatusCode::NOT_FOUND, "That media server was not found.");
        }
        Err(error) => return error_response(error),
    };

    if crate::proxy::query_has_token(request.uri().query()) {
        return plain(
            StatusCode::BAD_REQUEST,
            "The proxy does not accept a token query.",
        );
    }

    // The credential is read only after scoped ownership succeeds, and a
    // missing or unreadable credential fails closed as not found, the same
    // answer an unknown or cross-tenant server gets.
    let token =
        match keyring::read_media_server_token_scoped(scope.tenant_id, &server.kind, &server.id) {
            Ok(Some(token)) if !token.trim().is_empty() => token,
            _ => {
                return plain(StatusCode::NOT_FOUND, "That media server was not found.");
            }
        };

    let identity =
        match ClientIdentity::derive(state.app.version, scope.tenant_id, &server.base_url) {
            Ok(identity) => identity,
            Err(error) => return error_response(error),
        };
    let (proxy_base, proxy_state) = match state
        .app
        .proxy
        .ensure_state(
            &server.id,
            &server.base_url,
            &token,
            &server.kind,
            &identity,
        )
        .await
    {
        Ok(ensured) => ensured,
        Err(error) => return error_response(error),
    };
    crate::proxy::forward_media_request(proxy_state, request, &rest, &proxy_base).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jellyfin::mock::{MockJellyfin, Reply};
    use crate::server::front_proxy::{FrontProxyConfig, PROOF_HEADER, REMOTE_USER_HEADER};
    use axum::body::Body as TestBody;
    use axum::http::header;
    use axum::http::Request as HttpRequest;
    use axum::Router;
    use std::path::PathBuf;
    use std::sync::Once;
    use tower::ServiceExt;

    const TEST_PROOF: &str = "test-proxy-proof-value";
    const UPSTREAM_TOKEN: &str = "upstream-token-for-media-tests";

    static SECRET_STORE: Once = Once::new();

    fn ensure_secret_store() {
        SECRET_STORE.call_once(|| {
            let dir = std::env::temp_dir()
                .join(format!("marquee-media-proxy-tests-{}", std::process::id()));
            let _ = std::fs::create_dir_all(&dir);
            keyring::init_secret_store_path(dir.join("marquee-secret-store.json"));
        });
    }

    struct MediaTestServer {
        router: Router,
        root: PathBuf,
        server_id: String,
    }

    impl Drop for MediaTestServer {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn build_test_server(
        name: &str,
        upstream_base_url: &str,
        write_token: bool,
    ) -> MediaTestServer {
        ensure_secret_store();
        let root = std::env::temp_dir().join(format!(
            "marquee-media-proxy-test-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let dist = root.join("dist");
        std::fs::create_dir_all(&dist).expect("dist dir");
        std::fs::write(dist.join("index.html"), "<html>shell</html>").expect("index");

        let db = crate::db::Db::open_in_memory().expect("memory db");
        let images =
            crate::image_cache::ImageCache::new(root.join("images"), "0.1.0").expect("images");
        let app_state = crate::state::AppState::new(db, images, "0.1.0").expect("app state");
        assert!(
            !app_state.proxy.loopback_enabled(),
            "the sibling app state must bind no loopback proxy listener"
        );

        let server_id = format!("jf_media_{name}_{}", std::process::id());
        let base_url = upstream_base_url.trim_end_matches('/').to_string();
        app_state
            .db
            .with_conn(|conn| {
                let alice = scoped::resolve_or_claim(conn, "alice")?;
                let _bob = scoped::resolve_or_claim(conn, "bob")?;
                conn.execute(
                    "INSERT INTO media_servers
                       (tenant_id, id, kind, name, base_url, user_id, created_at)
                     VALUES (?1, ?2, 'jellyfin', 'Media Test Server', ?3, 'user-1', 100)",
                    rusqlite::params![alice.tenant_id, server_id, base_url],
                )?;
                Ok(())
            })
            .expect("seed media server");

        if write_token {
            let alice = app_state
                .db
                .with_conn(|conn| scoped::resolve_or_claim(conn, "alice"))
                .expect("alice scope");
            keyring::write_media_server_token_scoped(
                alice.tenant_id,
                "jellyfin",
                &server_id,
                UPSTREAM_TOKEN,
            )
            .expect("write media token");
        }

        let state = ServerState {
            app: Arc::new(app_state),
            dist_dir: dist,
        };
        let router = crate::server::router(
            state,
            FrontProxyConfig::from_secret(Some(TEST_PROOF.to_string())),
        );
        MediaTestServer {
            router,
            root,
            server_id,
        }
    }

    fn image_upstream() -> MockJellyfin {
        MockJellyfin::start(|request| {
            if request.path == "/Items/movie-1/Images/Primary" {
                Reply::bytes(200, "image/png", b"PNGDATA".to_vec())
            } else {
                Reply::status(404)
            }
        })
    }

    fn media_request(
        method: Method,
        uri: &str,
        proof: Option<&str>,
        subject: Option<&str>,
    ) -> HttpRequest<TestBody> {
        let mut builder = HttpRequest::builder().method(method).uri(uri);
        if let Some(value) = proof {
            builder = builder.header(PROOF_HEADER, value);
        }
        if let Some(value) = subject {
            builder = builder.header(REMOTE_USER_HEADER, value);
        }
        builder.body(TestBody::empty()).expect("request")
    }

    fn authed(method: Method, uri: &str, subject: &str) -> HttpRequest<TestBody> {
        media_request(method, uri, Some(TEST_PROOF), Some(subject))
    }

    async fn body_text(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        String::from_utf8_lossy(bytes.as_ref()).to_string()
    }

    #[tokio::test]
    async fn media_without_proof_is_unauthorized() {
        let upstream = image_upstream();
        let server = build_test_server("no_proof", upstream.base_url().as_str(), true);
        let uri = format!("/media/{}/Items/movie-1/Images/Primary", server.server_id);
        let response = server
            .router
            .clone()
            .oneshot(media_request(Method::GET, &uri, None, Some("alice")))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(upstream.requests().is_empty());
    }

    #[tokio::test]
    async fn media_with_wrong_proof_is_unauthorized() {
        let upstream = image_upstream();
        let server = build_test_server("wrong_proof", upstream.base_url().as_str(), true);
        let uri = format!("/media/{}/Items/movie-1/Images/Primary", server.server_id);
        let response = server
            .router
            .clone()
            .oneshot(media_request(
                Method::GET,
                &uri,
                Some("wrong proof"),
                Some("alice"),
            ))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(upstream.requests().is_empty());
    }

    #[tokio::test]
    async fn media_without_a_subject_is_unauthorized() {
        let upstream = image_upstream();
        let server = build_test_server("no_subject", upstream.base_url().as_str(), true);
        let uri = format!("/media/{}/Items/movie-1/Images/Primary", server.server_id);
        let response = server
            .router
            .clone()
            .oneshot(media_request(Method::GET, &uri, Some(TEST_PROOF), None))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(upstream.requests().is_empty());
    }

    #[tokio::test]
    async fn cross_tenant_server_access_answers_not_found() {
        let upstream = image_upstream();
        let server = build_test_server("cross_tenant", upstream.base_url().as_str(), true);
        let uri = format!("/media/{}/Items/movie-1/Images/Primary", server.server_id);
        let response = server
            .router
            .clone()
            .oneshot(authed(Method::GET, &uri, "bob"))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(
            upstream.requests().is_empty(),
            "a cross-tenant request must never reach the upstream server"
        );

        let unknown_uri = format!(
            "/media/jf_unknown_{}/Items/movie-1/Images/Primary",
            std::process::id()
        );
        let response = server
            .router
            .clone()
            .oneshot(authed(Method::GET, &unknown_uri, "alice"))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn media_server_without_a_credential_answers_not_found() {
        let upstream = image_upstream();
        let server = build_test_server("no_credential", upstream.base_url().as_str(), false);
        let uri = format!("/media/{}/Items/movie-1/Images/Primary", server.server_id);
        let response = server
            .router
            .clone()
            .oneshot(authed(Method::GET, &uri, "alice"))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(upstream.requests().is_empty());
    }

    #[tokio::test]
    async fn token_query_names_are_rejected() {
        let upstream = image_upstream();
        let server = build_test_server("token_query", upstream.base_url().as_str(), true);
        for query in ["token=abc", "api_key=abc", "X-Plex-Token=abc"] {
            let uri = format!(
                "/media/{}/Items/movie-1/Images/Primary?{query}",
                server.server_id
            );
            let response = server
                .router
                .clone()
                .oneshot(authed(Method::GET, &uri, "alice"))
                .await
                .expect("response");
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "query {query} must be rejected"
            );
        }
        assert!(upstream.requests().is_empty());
    }

    #[tokio::test]
    async fn only_get_and_head_are_proxied() {
        let upstream = image_upstream();
        let server = build_test_server("methods", upstream.base_url().as_str(), true);
        let uri = format!("/media/{}/Items/movie-1/Images/Primary", server.server_id);
        for method in [Method::POST, Method::PUT, Method::DELETE] {
            let response = server
                .router
                .clone()
                .oneshot(authed(method.clone(), &uri, "alice"))
                .await
                .expect("response");
            assert_eq!(
                response.status(),
                StatusCode::METHOD_NOT_ALLOWED,
                "{method} must be refused"
            );
        }
        assert!(upstream.requests().is_empty());

        let response = server
            .router
            .clone()
            .oneshot(authed(Method::HEAD, &uri, "alice"))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("image/png")
        );
        assert_eq!(body_text(response).await, "");
    }

    #[tokio::test]
    async fn upstream_token_is_sent_upstream_and_never_echoed() {
        let upstream = image_upstream();
        let server = build_test_server("token_echo", upstream.base_url().as_str(), true);
        let uri = format!("/media/{}/Items/movie-1/Images/Primary", server.server_id);
        let response = server
            .router
            .clone()
            .oneshot(authed(Method::GET, &uri, "alice"))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("image/png")
        );
        for (name, value) in response.headers().iter() {
            let text = value.to_str().unwrap_or("");
            assert!(
                !text.contains(UPSTREAM_TOKEN),
                "header {name} echoed the upstream token"
            );
        }
        let text = body_text(response).await;
        assert_eq!(text, "PNGDATA");
        assert!(!text.contains(UPSTREAM_TOKEN));

        let requests = upstream.requests();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(
            request.jellyfin_token(),
            Some(UPSTREAM_TOKEN),
            "the token belongs in the upstream header only"
        );
        assert_eq!(request.path, "/Items/movie-1/Images/Primary");
        assert!(!request.path.contains(UPSTREAM_TOKEN));
    }
}
