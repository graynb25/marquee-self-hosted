use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use reqwest::header::{ETAG, IF_NONE_MATCH, LAST_MODIFIED, RETRY_AFTER};
use reqwest::{Client, StatusCode, Url};
use serde_json::Value;

use crate::error::{AppError, AppResult};
use crate::profiling;
use crate::security::keyring::{Credential, KeyKind};

pub const TMDB_BASE_URL: &str = "https://api.themoviedb.org/3/";

#[derive(Debug, Clone)]
pub struct TmdbResponse {
    pub status: u16,
    pub body: Option<Value>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

pub struct TmdbClient {
    http: Client,
    base_url: Url,
    credential: Arc<RwLock<Option<Credential>>>,
    rate: Arc<RateLimiter>,
}

impl TmdbClient {
    pub fn new(version: &str) -> AppResult<Self> {
        let http = crate::outbound::public()
            .user_agent(format!("Marquee/{version}"))
            .timeout(Duration::from_secs(10))
            .connect_timeout(Duration::from_secs(5))
            .gzip(true)
            .brotli(true)
            .build()
            .map_err(|_| AppError::internal("The TMDB network client could not start."))?;

        Ok(Self {
            http,
            base_url: Url::parse(TMDB_BASE_URL)
                .map_err(|_| AppError::internal("The TMDB base URL is invalid."))?,
            credential: Arc::new(RwLock::new(None)),
            rate: Arc::new(RateLimiter::new()),
        })
    }

    /// A view of this client with another credential. It shares the HTTP
    /// client and the rate limiter, so a per-caller key does not multiply
    /// upstream limits or connections.
    pub fn with_credential(&self, credential: Option<Credential>) -> Self {
        Self {
            http: self.http.clone(),
            base_url: self.base_url.clone(),
            credential: Arc::new(RwLock::new(credential)),
            rate: Arc::clone(&self.rate),
        }
    }

    /// Test only: the same client against a local stand-in server, so key
    /// validation runs without the network.
    #[cfg(test)]
    pub fn with_base_url(&self, base_url: &str) -> AppResult<Self> {
        Ok(Self {
            http: self.http.clone(),
            base_url: Url::parse(base_url)
                .map_err(|_| AppError::internal("The TMDB base URL is invalid."))?,
            credential: Arc::new(RwLock::new(self.credential())),
            rate: Arc::clone(&self.rate),
        })
    }

    pub fn credential(&self) -> Option<Credential> {
        self.credential.read().ok().and_then(|guard| guard.clone())
    }

    pub fn set_credential(&self, credential: Credential) {
        if let Ok(mut guard) = self.credential.write() {
            *guard = Some(credential);
        }
    }

    pub fn clear_credential(&self) {
        if let Ok(mut guard) = self.credential.write() {
            *guard = None;
        }
    }

    pub fn key_kind(&self) -> KeyKind {
        self.credential
            .read()
            .ok()
            .and_then(|guard| guard.as_ref().map(Credential::kind))
            .unwrap_or(KeyKind::None)
    }

    pub fn has_credential(&self) -> bool {
        self.key_kind() != KeyKind::None
    }

    pub async fn get(
        &self,
        path: &str,
        params: &[(&str, String)],
        etag: Option<&str>,
    ) -> AppResult<TmdbResponse> {
        if !self.has_credential() {
            return Err(AppError::no_tmdb_key());
        }

        let waited = profiling::timer();
        self.rate.acquire().await;
        if let Some(waited) = waited {
            profiling::observe(
                &profiling::registry::UPSTREAM_RATE_WAIT,
                &[("service", "tmdb")],
                waited.elapsed().as_secs_f64(),
            );
        }

        let credential = self.credential.read().ok().and_then(|guard| guard.clone());
        let url = build_url(&self.base_url, path, params, credential.as_ref())?;

        let mut request = self.http.get(url);
        if let Some(etag) = etag {
            request = request.header(IF_NONE_MATCH, etag);
        }
        if let Some(Credential::Bearer(token)) = credential.as_ref() {
            request = request.bearer_auth(token);
        }

        let started = profiling::timer();
        let response = request.send().await;
        if let Some(started) = started {
            let outcome = match &response {
                Ok(response) => profiling::status_outcome(response.status().as_u16()),
                Err(_) => "network_error",
            };
            profiling::observe_upstream("tmdb", outcome, started);
        }
        let response = response.map_err(network_error)?;
        let status = response.status();
        let etag = response
            .headers()
            .get(ETAG)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let last_modified = response
            .headers()
            .get(LAST_MODIFIED)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);

        if status == StatusCode::NOT_MODIFIED {
            return Ok(TmdbResponse {
                status: status.as_u16(),
                body: None,
                etag,
                last_modified,
            });
        }

        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Err(AppError::tmdb_unauthorized());
        }

        if status == StatusCode::TOO_MANY_REQUESTS {
            let retry_after_sec = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<u64>().ok())
                .unwrap_or(30);
            return Err(AppError::tmdb_rate_limited(retry_after_sec));
        }

        if status == StatusCode::NOT_FOUND {
            return Err(AppError::not_found("TMDB has no record for that title."));
        }

        if !status.is_success() {
            return Err(AppError::new(
                crate::error::ErrorCode::TmdbError,
                format!("TMDB returned status {}.", status.as_u16()),
            ));
        }

        let body = response.json::<Value>().await.map_err(|_| {
            AppError::new(
                crate::error::ErrorCode::TmdbError,
                "TMDB returned invalid JSON.",
            )
        })?;

        Ok(TmdbResponse {
            status: status.as_u16(),
            body: Some(body),
            etag,
            last_modified,
        })
    }
}

pub(crate) fn build_url(
    base_url: &Url,
    path: &str,
    params: &[(&str, String)],
    credential: Option<&Credential>,
) -> AppResult<Url> {
    let mut url = base_url
        .join(path.trim_start_matches('/'))
        .map_err(|_| AppError::internal("The TMDB request URL is invalid."))?;

    {
        let mut query = url.query_pairs_mut();
        for (key, value) in params {
            query.append_pair(key, value);
        }
        if let Some(Credential::ApiKey(key)) = credential {
            query.append_pair("api_key", key);
        }
    }

    Ok(url)
}

fn network_error(error: reqwest::Error) -> AppError {
    if error.is_timeout() {
        AppError::new(
            crate::error::ErrorCode::NetworkTimeout,
            "TMDB did not answer in time.",
        )
    } else if error.is_connect() {
        AppError::new(
            crate::error::ErrorCode::NetworkOffline,
            "Marquee cannot reach TMDB. Check the connection.",
        )
    } else {
        AppError::new(
            crate::error::ErrorCode::NetworkError,
            "The TMDB request failed.",
        )
    }
}

struct Bucket {
    tokens: f64,
    last_refill: Instant,
}

struct RateLimiter {
    inner: tokio::sync::Mutex<Bucket>,
}

impl RateLimiter {
    const CAPACITY: f64 = 40.0;
    const REFILL_PER_SEC: f64 = 20.0;

    fn new() -> Self {
        Self {
            inner: tokio::sync::Mutex::new(Bucket {
                tokens: Self::CAPACITY,
                last_refill: Instant::now(),
            }),
        }
    }

    async fn acquire(&self) {
        loop {
            let wait = {
                let mut bucket = self.inner.lock().await;
                let now = Instant::now();
                let elapsed = now.duration_since(bucket.last_refill).as_secs_f64();
                bucket.tokens =
                    (bucket.tokens + elapsed * Self::REFILL_PER_SEC).min(Self::CAPACITY);
                bucket.last_refill = now;
                if bucket.tokens >= 1.0 {
                    bucket.tokens -= 1.0;
                    None
                } else {
                    Some(Duration::from_secs_f64(
                        (1.0 - bucket.tokens) / Self::REFILL_PER_SEC,
                    ))
                }
            };

            match wait {
                Some(duration) => tokio::time::sleep(duration).await,
                None => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::keyring::detect_key_kind;

    fn base() -> Url {
        Url::parse(TMDB_BASE_URL).expect("base url")
    }

    #[test]
    fn v3_key_is_added_to_the_query() {
        let credential = Credential::from_key("0123456789abcdef0123456789abcdef").expect("key");
        let url = build_url(
            &base(),
            "trending/movie/day",
            &[("language", "en-US".to_string()), ("page", "1".to_string())],
            Some(&credential),
        )
        .expect("url");

        assert_eq!(url.path(), "/3/trending/movie/day");
        let query = url.query_pairs().collect::<Vec<_>>();
        assert!(query.contains(&("api_key".into(), "0123456789abcdef0123456789abcdef".into())));
        assert!(query.contains(&("language".into(), "en-US".into())));
        assert!(query.contains(&("page".into(), "1".into())));
    }

    #[test]
    fn bearer_token_is_not_in_the_url() {
        let credential =
            Credential::from_key("eyJhbGciOiJIUzI1NiJ9.eyJhdWQiOiJhYmMifQ.c2lnbmF0dXJl")
                .expect("token");
        let url = build_url(&base(), "search/multi", &[], Some(&credential)).expect("url");
        assert!(!url.as_str().contains("api_key"));
        assert!(!url.as_str().contains("eyJ"));
    }

    #[test]
    fn unknown_key_kind_is_not_treated_as_a_token() {
        assert_eq!(detect_key_kind("abc.def"), KeyKind::ApiKey);
    }
}
