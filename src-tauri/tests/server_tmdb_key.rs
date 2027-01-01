//! Runs in its own process because the secret store is shared by a whole process.

use std::sync::{Arc, Mutex};

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode, Uri};
use axum::Json;
use marquee_self_hosted_lib::db::Db;
use marquee_self_hosted_lib::image_cache::ImageCache;
use marquee_self_hosted_lib::security::keyring::{
    init_secret_store_path, write_tmdb_key_for_subject, Credential,
};
use marquee_self_hosted_lib::server::front_proxy::FrontProxyConfig;
use marquee_self_hosted_lib::server::{router, ServerState};
use marquee_self_hosted_lib::state::AppState;
use serde_json::{json, Value};
use tower::ServiceExt;

const PROOF: &str = "0123456789abcdef0123456789abcdef";

#[tokio::test]
async fn an_own_key_comes_before_the_owners_and_the_owners_before_the_hosts() {
    let dir = std::env::temp_dir().join(format!("marquee-server-key-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    init_secret_store_path(dir.join("store.json"));
    std::env::set_var("APP_SECRET_KEY", PROOF);
    let marquee = Marquee::start(&dir, "host-key-1").await;

    assert_eq!(
        marquee.key_used_by("owner").await,
        ("host".into(), "host-key-1".into())
    );
    assert_eq!(
        marquee.key_used_by("member").await,
        ("host".into(), "host-key-1".into())
    );

    let saved = marquee.ask(
        "owner",
        "tmdb_set_key",
        json!({ "key": "owner-key-1", "forEveryone": true }),
    );
    assert_eq!(saved.await.0, StatusCode::OK);
    assert_eq!(
        marquee.key_used_by("member").await,
        ("server".into(), "owner-key-1".into())
    );

    let saved = marquee.ask("member", "tmdb_set_key", json!({ "key": "member-key-1" }));
    assert_eq!(saved.await.0, StatusCode::OK);
    assert_eq!(
        marquee.key_used_by("member").await,
        ("own".into(), "member-key-1".into())
    );
    assert_eq!(
        marquee.key_used_by("owner").await,
        ("server".into(), "owner-key-1".into())
    );

    let rejected = json!({ "key": "rejected-key", "forEveryone": true });
    assert_ne!(
        marquee.ask("owner", "tmdb_set_key", rejected).await.0,
        StatusCode::OK
    );
    assert_eq!(
        marquee.key_used_by("owner").await,
        ("server".into(), "owner-key-1".into())
    );

    let cleared = marquee.ask("owner", "tmdb_clear_key", json!({ "forEveryone": true }));
    assert_eq!(cleared.await.1["serverSaved"], json!(false));
    assert_eq!(
        marquee.key_used_by("owner").await,
        ("host".into(), "host-key-1".into())
    );
    assert_eq!(
        marquee.key_used_by("member").await,
        ("own".into(), "member-key-1".into())
    );

    write_tmdb_key_for_subject("member", "short").expect("save");
    let (_, broken) = marquee.ask("member", "bootstrap", json!({})).await;
    assert_eq!(broken["tmdbKey"]["source"], json!(null));
    assert_eq!(broken["tmdbKey"]["ownSaved"], json!(true));

    let cleared = marquee.ask("member", "tmdb_clear_key", json!({}));
    assert_eq!(cleared.await.0, StatusCode::OK);
    assert_eq!(
        marquee.key_used_by("member").await,
        ("host".into(), "host-key-1".into())
    );

    let _ = std::fs::remove_dir_all(dir);
}

struct Marquee {
    router: axum::Router,
    last_tmdb_key: Arc<Mutex<String>>,
}

impl Marquee {
    async fn start(dir: &std::path::Path, host_key: &str) -> Self {
        let last_tmdb_key = Arc::new(Mutex::new(String::new()));
        let seen = Arc::clone(&last_tmdb_key);
        let tmdb = axum::Router::new().fallback(move |uri: Uri| async move {
            let query = uri.query().unwrap_or_default();
            let key = query.split("api_key=").nth(1).unwrap_or_default();
            let key = key.split('&').next().unwrap_or_default().to_string();
            let status = match key.as_str() {
                "rejected-key" => StatusCode::UNAUTHORIZED,
                _ => StatusCode::OK,
            };
            *seen.lock().expect("key") = key;
            (status, Json(json!({})))
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let tmdb_url = format!("http://{}/3/", listener.local_addr().expect("address"));
        tokio::spawn(async move { axum::serve(listener, tmdb).await });

        let db = Db::open(&dir.join("marquee.db")).expect("db");
        let images = ImageCache::new(dir.join("images"), "0.1.0").expect("images");
        let host_key = Credential::from_key(host_key).expect("host key");
        let mut app = AppState::new(db, images, "0.1.0")
            .expect("state")
            .with_host_tmdb_key(Some(host_key));
        app.tmdb = app.tmdb.with_base_url(&tmdb_url).expect("url");
        let state = ServerState {
            app: Arc::new(app),
            dist_dir: dir.to_path_buf(),
        };
        let front_proxy = FrontProxyConfig::from_secret(Some(PROOF.to_string()));
        Self {
            router: router(state, front_proxy),
            last_tmdb_key,
        }
    }

    async fn ask(&self, user: &str, command: &str, args: Value) -> (StatusCode, Value) {
        let request = Request::post("/api/invoke")
            .header("content-type", "application/json")
            .header("remote-user", user)
            .header("x-marquee-proxy-proof", PROOF)
            .body(Body::from(
                json!({ "command": command, "args": args }).to_string(),
            ))
            .expect("request");
        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("response");
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (status, serde_json::from_slice(&body).expect("json"))
    }

    async fn key_used_by(&self, user: &str) -> (String, String) {
        let (_, bootstrap) = self.ask(user, "bootstrap", json!({})).await;
        let source = bootstrap["tmdbKey"]["source"].as_str().expect("source");
        self.last_tmdb_key.lock().expect("key").clear();
        let (status, _) = self.ask(user, "tmdb_test_key", json!({})).await;
        assert_eq!(status, StatusCode::OK);
        (
            source.to_string(),
            self.last_tmdb_key.lock().expect("key").clone(),
        )
    }
}
