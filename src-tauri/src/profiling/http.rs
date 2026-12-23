use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

use axum::body::{Body, Bytes};
use axum::extract::{MatchedPath, Request, State};
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use http_body::{Frame, SizeHint};

use super::registry::{HTTP_BODY_DURATION, HTTP_BYTES, HTTP_DURATION};
use super::{status_outcome, with_request_timings, Profiler, RequestTimings};

pub const SERVER_TIMING_HEADER: &str = "server-timing";
pub const METRICS_CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// Route label for a request that no route template matched: the static
/// frontend and the single page fallback.
pub const FALLBACK_ROUTE: &str = "static";

/// Request middleware, mounted inside the front proxy check only when
/// profiling is on. It times each request to its response headers, counts
/// the body bytes as they stream, and hands the profiler to handlers that
/// record finer detail.
pub async fn track(
    State(profiler): State<Arc<Profiler>>,
    mut request: Request,
    next: Next,
) -> Response {
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|path| path.as_str().to_string())
        .unwrap_or_else(|| FALLBACK_ROUTE.to_string());
    let method = method_label(request.method());
    request.extensions_mut().insert(Arc::clone(&profiler));
    let started = Instant::now();
    let (mut response, timings) = if profiler.config.server_timing {
        let (response, timings) = with_request_timings(next.run(request)).await;
        (response, Some(timings))
    } else {
        (next.run(request).await, None)
    };
    let elapsed = started.elapsed();
    profiler.registry.observe(
        &HTTP_DURATION,
        &[
            ("route", route.as_str()),
            ("method", method),
            ("status", status_outcome(response.status().as_u16())),
        ],
        elapsed.as_secs_f64(),
    );
    if let Some(timings) = timings {
        if let Ok(value) = HeaderValue::from_str(&server_timing_value(&timings, elapsed)) {
            response.headers_mut().append(SERVER_TIMING_HEADER, value);
        }
    }
    let (parts, body) = response.into_parts();
    let counted = CountingBody {
        inner: body,
        bytes: 0,
        started: Instant::now(),
        profiler,
        route,
    };
    Response::from_parts(parts, Body::new(counted))
}

fn method_label(method: &Method) -> &'static str {
    match *method {
        Method::GET => "GET",
        Method::HEAD => "HEAD",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::DELETE => "DELETE",
        Method::PATCH => "PATCH",
        Method::OPTIONS => "OPTIONS",
        _ => "other",
    }
}

/// Server-Timing metrics in milliseconds. `db`, `upstream` and `ext` sum the
/// awaited time in each phase, so overlapping calls can add up to more than
/// `total`.
pub fn server_timing_value(timings: &RequestTimings, total: std::time::Duration) -> String {
    let mut parts = Vec::new();
    let mut phase = |name: &str, elapsed: std::time::Duration, count: u32| {
        if count > 0 {
            parts.push(format!(
                "{name};dur={:.1};desc=\"{count}\"",
                elapsed.as_secs_f64() * 1000.0
            ));
        }
    };
    phase("db", timings.db, timings.db_count);
    phase("upstream", timings.upstream, timings.upstream_count);
    phase("ext", timings.extension, timings.extension_count);
    parts.push(format!("total;dur={:.1}", total.as_secs_f64() * 1000.0));
    parts.join(", ")
}

/// A response body that counts the bytes it yields and records them, with
/// the time the body stayed open, when it is dropped. Size hints pass
/// through, so a fixed-length body keeps its Content-Length.
struct CountingBody {
    inner: Body,
    bytes: u64,
    started: Instant,
    profiler: Arc<Profiler>,
    route: String,
}

impl http_body::Body for CountingBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let poll = Pin::new(&mut self.inner).poll_frame(cx);
        if let Poll::Ready(Some(Ok(frame))) = &poll {
            if let Some(data) = frame.data_ref() {
                self.bytes += data.len() as u64;
            }
        }
        poll
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

impl Drop for CountingBody {
    fn drop(&mut self) {
        let labels = [("route", self.route.as_str())];
        self.profiler.registry.add(&HTTP_BYTES, &labels, self.bytes);
        self.profiler.registry.observe(
            &HTTP_BODY_DURATION,
            &labels,
            self.started.elapsed().as_secs_f64(),
        );
    }
}

pub fn metrics_response(profiler: &Profiler) -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, METRICS_CONTENT_TYPE),
            (header::CACHE_CONTROL, "no-store"),
        ],
        profiler.render(),
    )
        .into_response()
}

/// The optional metrics-only listener. It has no front proxy check, so it
/// serves nothing but the aggregate metrics page and is bound only when a
/// host sets the address on purpose.
pub fn metrics_listener_router(profiler: Arc<Profiler>) -> Router {
    Router::new()
        .route(
            "/metrics",
            get(|State(profiler): State<Arc<Profiler>>| async move { metrics_response(&profiler) }),
        )
        .with_state(profiler)
}

pub async fn serve_metrics_listener(
    addr: SocketAddr,
    profiler: Arc<Profiler>,
) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    if !addr.ip().is_loopback() {
        tracing::warn!(
            bind = %addr,
            "metrics listener is not on loopback; keep it on a private network and never publish it"
        );
    }
    tracing::info!(bind = %addr, "profiling metrics listener");
    tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, metrics_listener_router(profiler)).await {
            tracing::warn!(%error, "metrics listener stopped");
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profiling::ProfilingConfig;
    use std::time::Duration;
    use tower::ServiceExt;

    fn profiler(server_timing: bool) -> Arc<Profiler> {
        Arc::new(Profiler::new(ProfilingConfig {
            server_timing,
            resource_log: None,
            metrics_bind: None,
        }))
    }

    #[test]
    fn server_timing_lists_only_phases_that_ran() {
        let timings = RequestTimings {
            db: Duration::from_micros(1500),
            db_count: 3,
            upstream: Duration::from_millis(40),
            upstream_count: 1,
            ..RequestTimings::default()
        };
        assert_eq!(
            server_timing_value(&timings, Duration::from_millis(45)),
            "db;dur=1.5;desc=\"3\", upstream;dur=40.0;desc=\"1\", total;dur=45.0"
        );
        assert_eq!(
            server_timing_value(&RequestTimings::default(), Duration::from_millis(2)),
            "total;dur=2.0"
        );
    }

    #[tokio::test]
    async fn the_metrics_listener_serves_only_the_metrics_page() {
        let profiler = profiler(false);
        profiler.registry.add(
            &crate::profiling::registry::CACHE_LOOKUPS,
            &[("cache", "tmdb"), ("kind", "detail"), ("result", "fresh")],
            1,
        );
        let app = metrics_listener_router(Arc::clone(&profiler));
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).expect("type"),
            METRICS_CONTENT_TYPE
        );
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("marquee_cache_lookups_total{"));
        assert!(text.contains("marquee_process_uptime_seconds "));

        for path in ["/", "/api/invoke", "/healthz", "/metrics/x"] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(path)
                        .body(Body::empty())
                        .expect("request"),
                )
                .await
                .expect("response");
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        }
    }
}
