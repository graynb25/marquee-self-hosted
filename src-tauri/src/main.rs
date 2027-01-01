use std::process::ExitCode;
use std::sync::Arc;

use marquee_self_hosted_lib::db::Db;
use marquee_self_hosted_lib::image_cache::ImageCache;
use marquee_self_hosted_lib::outbound::{self, OutboundPolicy};
use marquee_self_hosted_lib::profiling::{self, Profiler, ProfilingConfig};
use marquee_self_hosted_lib::security::keyring;
use marquee_self_hosted_lib::server::config::ServerConfig;
use marquee_self_hosted_lib::server::{console, router_with_profiling, ServerState};
use marquee_self_hosted_lib::state::AppState;
use tracing_subscriber::fmt::format::FmtSpan;
use tracing_subscriber::EnvFilter;

/// With profiling on, closed spans log their busy and idle time. The invoke
/// span is at debug level, so it shows only when RUST_LOG asks for debug.
fn init_tracing(span_timings: bool) {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("marquee_self_hosted_lib=info"));
    let span_events = if span_timings {
        FmtSpan::CLOSE
    } else {
        FmtSpan::NONE
    };
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_span_events(span_events)
        .try_init();
}

#[tokio::main]
async fn main() -> ExitCode {
    let profiling_config = ProfilingConfig::from_env();
    init_tracing(matches!(profiling_config, Ok(Some(_))));

    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(code) = console::run_if_requested(&args) {
        return code;
    }

    let config = match ServerConfig::from_env() {
        Ok(config) => config,
        Err(message) => {
            eprintln!("configuration error: {message}");
            return ExitCode::FAILURE;
        }
    };
    match OutboundPolicy::from_env() {
        Ok(policy) => outbound::init(policy),
        Err(message) => {
            eprintln!("configuration error: {message}");
            return ExitCode::FAILURE;
        }
    }
    let profiler = match profiling_config {
        Ok(Some(profiling_config)) => Some(Arc::new(Profiler::new(profiling_config))),
        Ok(None) => None,
        Err(message) => {
            eprintln!("configuration error: {message}");
            return ExitCode::FAILURE;
        }
    };

    if let Err(error) = std::fs::create_dir_all(&config.data_dir) {
        eprintln!("data directory could not be created: {error}");
        return ExitCode::FAILURE;
    }
    keyring::init_secret_store_path(config.secret_store_path.clone());

    let db = match Db::open(&config.database_path) {
        Ok(db) => db,
        Err(error) => {
            eprintln!("database could not be opened: {}", error.code.as_str());
            return ExitCode::FAILURE;
        }
    };
    let images = match ImageCache::new(
        config.data_dir.join("image-cache"),
        env!("CARGO_PKG_VERSION"),
    ) {
        Ok(images) => images,
        Err(error) => {
            eprintln!("image cache could not be opened: {}", error.code.as_str());
            return ExitCode::FAILURE;
        }
    };
    let state = match AppState::new(db, images, env!("CARGO_PKG_VERSION")) {
        Ok(state) => state.with_host_tmdb_key(config.host_tmdb_key.clone()),
        Err(error) => {
            eprintln!(
                "application state could not be built: {}",
                error.code.as_str()
            );
            return ExitCode::FAILURE;
        }
    };
    tokio::spawn(state.tmdb.clone().delete_old_answers_daily());
    if let Err(error) = state
        .native
        .configure(config.bind_addr, config.data_dir.join("native"))
    {
        eprintln!(
            "native playback could not be configured: {}",
            error.code.as_str()
        );
        return ExitCode::FAILURE;
    }
    state.native.spawn_reaper();

    if !config.app_secret_key_present {
        tracing::warn!("APP_SECRET_KEY is not set; encrypted secret writes will fail closed");
    }
    if config.front_proxy.is_unconfigured() {
        tracing::warn!("FRONT_PROXY_SHARED_SECRET is not set; every request will be rejected");
    }

    let server_state = ServerState {
        app: Arc::new(state),
        dist_dir: config.dist_dir.clone(),
    };
    if let Some(profiler) = &profiler {
        if let Err(message) = profiling::start(Arc::clone(profiler)).await {
            eprintln!("profiling could not start: {message}");
            return ExitCode::FAILURE;
        }
    }
    let app = router_with_profiling(server_state, config.front_proxy.clone(), profiler);

    let listener = match tokio::net::TcpListener::bind(config.bind_addr).await {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("listener could not bind {}: {error}", config.bind_addr);
            return ExitCode::FAILURE;
        }
    };
    tracing::info!(bind = %config.bind_addr, "headless server listening");
    if let Err(error) = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await
    {
        eprintln!("server stopped with an error: {error}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
