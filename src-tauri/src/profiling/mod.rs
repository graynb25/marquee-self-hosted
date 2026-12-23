// Opt-in profiling for hosts. With MARQUEE_PROFILING unset nothing here is
// installed: every call site checks `active()`, which is one atomic load, and
// skips its clock reads and bookkeeping. With it set, the server keeps small
// in-memory counters and histograms and renders them as Prometheus text for
// the owner. Labels are route templates, command names, extension ids, ops,
// services and error codes. They never carry a subject, tenant, URL, host or
// token.

pub mod http;
pub mod process;
pub mod registry;

use std::cell::RefCell;
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

pub use registry::{Family, Kind, Registry};

pub const PROFILING_ENV: &str = "MARQUEE_PROFILING";
pub const SERVER_TIMING_ENV: &str = "MARQUEE_PROFILING_SERVER_TIMING";
pub const RESOURCE_LOG_ENV: &str = "MARQUEE_PROFILING_LOG_SECS";
pub const METRICS_BIND_ENV: &str = "MARQUEE_METRICS_BIND_ADDR";
pub const DEFAULT_RESOURCE_LOG_SECS: u64 = 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfilingConfig {
    pub server_timing: bool,
    pub resource_log: Option<Duration>,
    pub metrics_bind: Option<SocketAddr>,
}

impl ProfilingConfig {
    /// Read the profiling switches. `Ok(None)` means profiling is off, which
    /// is the default. A malformed value is a configuration error rather than
    /// a silent fallback, so a host never believes it is measuring when it is
    /// not.
    pub fn from_env() -> Result<Option<Self>, String> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Option<Self>, String> {
        let read = |name: &str| {
            lookup(name)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        if !parse_flag(PROFILING_ENV, read(PROFILING_ENV))? {
            for name in [SERVER_TIMING_ENV, RESOURCE_LOG_ENV, METRICS_BIND_ENV] {
                if read(name).is_some() {
                    return Err(format!("{name} needs {PROFILING_ENV}=1"));
                }
            }
            return Ok(None);
        }
        let server_timing = parse_flag(SERVER_TIMING_ENV, read(SERVER_TIMING_ENV))?;
        let resource_log = match read(RESOURCE_LOG_ENV) {
            None => Some(Duration::from_secs(DEFAULT_RESOURCE_LOG_SECS)),
            Some(raw) => match raw.parse::<u64>() {
                Ok(0) => None,
                Ok(secs) => Some(Duration::from_secs(secs.max(5))),
                Err(_) => return Err(format!("{RESOURCE_LOG_ENV} must be a number of seconds")),
            },
        };
        let metrics_bind = match read(METRICS_BIND_ENV) {
            None => None,
            Some(raw) => Some(
                raw.parse::<SocketAddr>()
                    .map_err(|_| format!("{METRICS_BIND_ENV} is not a valid socket address"))?,
            ),
        };
        Ok(Some(Self {
            server_timing,
            resource_log,
            metrics_bind,
        }))
    }
}

fn parse_flag(name: &str, value: Option<String>) -> Result<bool, String> {
    match value.as_deref().map(str::to_ascii_lowercase).as_deref() {
        None | Some("0") | Some("false") | Some("off") | Some("no") => Ok(false),
        Some("1") | Some("true") | Some("on") | Some("yes") => Ok(true),
        Some(_) => Err(format!("{name} must be 1 or 0")),
    }
}

/// The profiler shared by the router, the database wrapper, the extension
/// host and the upstream clients.
pub struct Profiler {
    pub config: ProfilingConfig,
    pub registry: Registry,
    started: Instant,
}

impl Profiler {
    pub fn new(config: ProfilingConfig) -> Self {
        Self {
            config,
            registry: Registry::default(),
            started: Instant::now(),
        }
    }

    pub fn uptime(&self) -> Duration {
        self.started.elapsed()
    }

    /// The full Prometheus text page: recorded series, then process and
    /// Tokio gauges sampled at scrape time.
    pub fn render(&self) -> String {
        let mut out = self.registry.render();
        process::render_gauges(&mut out, self.uptime());
        out
    }
}

static ACTIVE: OnceLock<Arc<Profiler>> = OnceLock::new();

/// Make a profiler the process-wide recorder. Only the server binary calls
/// this, once, at startup.
pub fn install(profiler: Arc<Profiler>) {
    let _ = ACTIVE.set(profiler);
}

/// Install the profiler and start what its configuration asks for: the
/// resource log and the metrics-only listener. The server binary calls this
/// once, before it serves requests.
pub async fn start(profiler: Arc<Profiler>) -> Result<(), String> {
    install(Arc::clone(&profiler));
    if let Some(every) = profiler.config.resource_log {
        process::spawn_resource_log(every);
    }
    if let Some(addr) = profiler.config.metrics_bind {
        http::serve_metrics_listener(addr, Arc::clone(&profiler))
            .await
            .map_err(|error| format!("metrics listener could not bind {addr}: {error}"))?;
    }
    tracing::info!(
        server_timing = profiler.config.server_timing,
        resource_log_secs = profiler.config.resource_log.map(|every| every.as_secs()),
        metrics_listener = profiler.config.metrics_bind.is_some(),
        "profiling is on"
    );
    Ok(())
}

/// The installed profiler, or `None` when profiling is off.
#[inline]
pub fn active() -> Option<&'static Profiler> {
    ACTIVE.get().map(Arc::as_ref)
}

/// Start a clock only when profiling is on.
#[inline]
pub fn timer() -> Option<Instant> {
    active().map(|_| Instant::now())
}

pub fn observe(family: &'static Family, labels: &[(&'static str, &str)], value: f64) {
    if let Some(profiler) = active() {
        profiler.registry.observe(family, labels, value);
    }
}

pub fn add(family: &'static Family, labels: &[(&'static str, &str)], amount: u64) {
    if let Some(profiler) = active() {
        profiler.registry.add(family, labels, amount);
    }
}

/// Record an upstream call and add it to the request's Server-Timing.
pub fn observe_upstream(service: &str, outcome: &str, started: Instant) {
    let elapsed = started.elapsed();
    observe(
        &registry::UPSTREAM_DURATION,
        &[("service", service), ("outcome", outcome)],
        elapsed.as_secs_f64(),
    );
    note(Phase::Upstream, elapsed);
}

/// A status code as a bounded outcome label.
pub fn status_outcome(status: u16) -> &'static str {
    match status {
        200..=299 => "2xx",
        300..=399 => "3xx",
        400..=499 => "4xx",
        500..=599 => "5xx",
        _ => "other",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Db,
    Upstream,
    Extension,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct RequestTimings {
    pub db: Duration,
    pub db_count: u32,
    pub upstream: Duration,
    pub upstream_count: u32,
    pub extension: Duration,
    pub extension_count: u32,
}

impl RequestTimings {
    fn add(&mut self, phase: Phase, elapsed: Duration) {
        let (total, count) = match phase {
            Phase::Db => (&mut self.db, &mut self.db_count),
            Phase::Upstream => (&mut self.upstream, &mut self.upstream_count),
            Phase::Extension => (&mut self.extension, &mut self.extension_count),
        };
        *total += elapsed;
        *count = count.saturating_add(1);
    }
}

tokio::task_local! {
    static REQUEST_TIMINGS: RefCell<RequestTimings>;
}

/// Add time spent in one phase to the current request, when the request is
/// being timed for Server-Timing. Work on another task is not seen here, so
/// callers note the time from the awaiting side.
pub fn note(phase: Phase, elapsed: Duration) {
    let _ = REQUEST_TIMINGS.try_with(|timings| timings.borrow_mut().add(phase, elapsed));
}

/// Run a request future with a fresh Server-Timing accumulator and return
/// what it collected.
pub async fn with_request_timings<F: std::future::Future>(
    future: F,
) -> (F::Output, RequestTimings) {
    REQUEST_TIMINGS
        .scope(RefCell::new(RequestTimings::default()), async move {
            let output = future.await;
            let timings = REQUEST_TIMINGS
                .try_with(|timings| *timings.borrow())
                .unwrap_or_default();
            (output, timings)
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn config_from(pairs: &[(&str, &str)]) -> Result<Option<ProfilingConfig>, String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        ProfilingConfig::from_lookup(|name| map.get(name).cloned())
    }

    #[test]
    fn profiling_is_off_by_default() {
        assert_eq!(config_from(&[]), Ok(None));
        assert_eq!(config_from(&[(PROFILING_ENV, "0")]), Ok(None));
        assert_eq!(config_from(&[(PROFILING_ENV, "  ")]), Ok(None));
    }

    #[test]
    fn profiling_on_uses_the_documented_defaults() {
        let config = config_from(&[(PROFILING_ENV, "1")])
            .expect("valid")
            .expect("on");
        assert!(!config.server_timing);
        assert_eq!(
            config.resource_log,
            Some(Duration::from_secs(DEFAULT_RESOURCE_LOG_SECS))
        );
        assert_eq!(config.metrics_bind, None);
    }

    #[test]
    fn profiling_options_are_parsed() {
        let config = config_from(&[
            (PROFILING_ENV, "true"),
            (SERVER_TIMING_ENV, "1"),
            (RESOURCE_LOG_ENV, "0"),
            (METRICS_BIND_ENV, "127.0.0.1:9787"),
        ])
        .expect("valid")
        .expect("on");
        assert!(config.server_timing);
        assert_eq!(config.resource_log, None);
        assert_eq!(
            config.metrics_bind,
            Some("127.0.0.1:9787".parse().expect("addr"))
        );
        let short = config_from(&[(PROFILING_ENV, "1"), (RESOURCE_LOG_ENV, "1")])
            .expect("valid")
            .expect("on");
        assert_eq!(short.resource_log, Some(Duration::from_secs(5)));
    }

    #[test]
    fn malformed_or_orphaned_profiling_options_are_rejected() {
        assert!(config_from(&[(PROFILING_ENV, "maybe")]).is_err());
        assert!(config_from(&[(PROFILING_ENV, "1"), (RESOURCE_LOG_ENV, "soon")]).is_err());
        assert!(config_from(&[(PROFILING_ENV, "1"), (METRICS_BIND_ENV, "everywhere")]).is_err());
        let orphan = config_from(&[(METRICS_BIND_ENV, "0.0.0.0:9787")]);
        assert!(orphan.expect_err("orphan").contains(PROFILING_ENV));
    }

    #[test]
    fn status_outcomes_are_bounded() {
        assert_eq!(status_outcome(204), "2xx");
        assert_eq!(status_outcome(304), "3xx");
        assert_eq!(status_outcome(429), "4xx");
        assert_eq!(status_outcome(503), "5xx");
        assert_eq!(status_outcome(42), "other");
    }

    #[tokio::test]
    async fn request_timings_collect_notes_from_the_same_task_only() {
        note(Phase::Db, Duration::from_millis(5));
        let ((), timings) = with_request_timings(async {
            note(Phase::Db, Duration::from_millis(2));
            note(Phase::Db, Duration::from_millis(3));
            note(Phase::Upstream, Duration::from_millis(7));
            tokio::spawn(async { note(Phase::Extension, Duration::from_millis(9)) })
                .await
                .expect("spawned");
        })
        .await;
        assert_eq!(timings.db, Duration::from_millis(5));
        assert_eq!(timings.db_count, 2);
        assert_eq!(timings.upstream, Duration::from_millis(7));
        assert_eq!(timings.upstream_count, 1);
        assert_eq!(timings.extension_count, 0);
    }
}
