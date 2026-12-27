//! Public AniList GraphQL client. No token is read or sent: the data used here
//! is public. Requests are bounded and rate limited, and every failure is
//! returned as an error so the caller can keep today's arguments.

use std::time::{Duration, Instant};

use reqwest::{Client, StatusCode, Url};
use serde_json::{json, Value};

use crate::anilist::models::Media;
use crate::anilist::resolver::{
    build_mapping, normalize_title, pick_anchor, sequel_id, AnimeMapping, LocalAnime,
    MAX_CHAIN_ENTRIES,
};
use crate::error::{AppError, AppResult, ErrorCode};

pub const ANILIST_GRAPHQL_URL: &str = "https://graphql.anilist.co";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

const MEDIA_FIELDS: &str = r#"
  id
  title { romaji english native }
  synonyms
  format
  episodes
  seasonYear
  status
  isAdult
  nextAiringEpisode { episode }
  relations {
    edges {
      relationType
      node { id title { romaji english } format episodes seasonYear status }
    }
  }
"#;

fn search_query() -> String {
    format!(
        "query ($search: String) {{ Page(page: 1, perPage: 12) {{ media(type: ANIME, search: $search, isAdult: false, sort: SEARCH_MATCH) {{ {MEDIA_FIELDS} }} }} }}"
    )
}

fn media_query() -> String {
    format!("query ($id: Int) {{ Media(id: $id, type: ANIME) {{ {MEDIA_FIELDS} }} }}")
}

pub struct AniListClient {
    http: Client,
    endpoint: Url,
    limiter: RateLimiter,
}

impl AniListClient {
    pub fn new(version: &str) -> AppResult<Self> {
        let http = crate::outbound::public()
            .user_agent(format!("Marquee/{version}"))
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .gzip(true)
            .brotli(true)
            .build()
            .map_err(|_| AppError::internal("The AniList network client could not start."))?;
        let endpoint = Url::parse(ANILIST_GRAPHQL_URL)
            .map_err(|_| AppError::internal("The AniList URL is invalid."))?;
        Ok(Self {
            http,
            endpoint,
            limiter: RateLimiter::new(),
        })
    }

    /// Search public anime entries by title. The caller still has to filter
    /// by format, year and a title or synonym match.
    pub async fn search(&self, term: &str) -> AppResult<Vec<Media>> {
        let body = self
            .post(&search_query(), json!({ "search": term }))
            .await?;
        let rows = body
            .pointer("/data/Page/media")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(serde_json::from_value::<Media>(row).map_err(|_| {
                AppError::new(
                    ErrorCode::NetworkError,
                    "AniList returned an unexpected entry.",
                )
            })?);
        }
        Ok(out)
    }

    pub async fn media(&self, id: i64) -> AppResult<Option<Media>> {
        let body = self.post(&media_query(), json!({ "id": id })).await?;
        let value = body.pointer("/data/Media").cloned().unwrap_or(Value::Null);
        if value.is_null() {
            return Ok(None);
        }
        let media = serde_json::from_value::<Media>(value).map_err(|_| {
            AppError::new(
                ErrorCode::NetworkError,
                "AniList returned an unexpected entry.",
            )
        })?;
        Ok(Some(media))
    }

    /// Resolve a local title to its validated entry map, or None when the
    /// search, the chain or the validation does not prove it. The caller
    /// treats None as "omit the AniList fields".
    pub async fn resolve(&self, local: &LocalAnime) -> Option<AnimeMapping> {
        let total = local.total()?;
        let term = normalize_title(&local.title);
        if term.is_empty() {
            return None;
        }
        let candidates = self.search(&term).await.ok()?;
        let anchor = pick_anchor(&candidates, local)?;
        let mut chain = vec![anchor];
        let mut covered = chain.first()?.episode_count()?;
        while covered < total {
            if chain.len() >= MAX_CHAIN_ENTRIES {
                return None;
            }
            let next_id = sequel_id(chain.last()?)?;
            if chain.iter().any(|media| media.id == next_id) {
                return None;
            }
            let next = self.media(next_id).await.ok()??;
            covered = covered.checked_add(next.episode_count()?)?;
            chain.push(next);
        }
        build_mapping(&chain, local)
    }

    async fn post(&self, query: &str, variables: Value) -> AppResult<Value> {
        let waited = crate::profiling::timer();
        self.limiter.acquire().await;
        if let Some(waited) = waited {
            crate::profiling::observe(
                &crate::profiling::registry::UPSTREAM_RATE_WAIT,
                &[("service", "anilist")],
                waited.elapsed().as_secs_f64(),
            );
        }
        let started = crate::profiling::timer();
        let response = self
            .http
            .post(self.endpoint.clone())
            .json(&json!({ "query": query, "variables": variables }))
            .send()
            .await;
        if let Some(started) = started {
            let outcome = match &response {
                Ok(response) => crate::profiling::status_outcome(response.status().as_u16()),
                Err(_) => "network_error",
            };
            crate::profiling::observe_upstream("anilist", outcome, started);
        }
        let response = response.map_err(network_error)?;
        let status = response.status();
        if status == StatusCode::TOO_MANY_REQUESTS {
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<u64>().ok())
                .unwrap_or(60);
            return Err(AppError::new(
                ErrorCode::NetworkError,
                "AniList is rate limiting requests.",
            )
            .with_retry_after(retry_after));
        }
        if !status.is_success() {
            return Err(AppError::new(
                ErrorCode::NetworkError,
                format!("AniList returned status {}.", status.as_u16()),
            ));
        }
        let body = response.json::<Value>().await.map_err(|_| {
            AppError::new(ErrorCode::NetworkError, "AniList returned invalid JSON.")
        })?;
        if body.get("errors").is_some() && body.get("data").is_none_or(Value::is_null) {
            return Err(AppError::new(
                ErrorCode::NetworkError,
                "AniList rejected the request.",
            ));
        }
        Ok(body)
    }
}

fn network_error(error: reqwest::Error) -> AppError {
    if error.is_timeout() {
        AppError::new(ErrorCode::NetworkTimeout, "AniList did not answer in time.")
    } else if error.is_connect() {
        AppError::new(
            ErrorCode::NetworkOffline,
            "Marquee cannot reach AniList. Check the connection.",
        )
    } else {
        AppError::new(ErrorCode::NetworkError, "The AniList request failed.")
    }
}

/// The public API allows about 30 requests a minute in its degraded window.
/// A single title needs a search and at most a handful of chain entries, so a
/// small bucket keeps a burst from being the reason AniList says no.
struct Bucket {
    tokens: f64,
    last_refill: Instant,
}

struct RateLimiter {
    inner: tokio::sync::Mutex<Bucket>,
}

impl RateLimiter {
    const CAPACITY: f64 = 6.0;
    const REFILL_PER_SEC: f64 = 0.5;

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

    /// Live, read only AniList check against the local season counts. It is
    /// ignored by default:
    ///
    ///     cargo test --manifest-path src-tauri/Cargo.toml --lib \
    ///       anilist::client::tests::live_chain_matches_local_totals -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "live AniList check"]
    async fn live_chain_matches_local_totals() {
        let client = AniListClient::new("Marquee-test").expect("client");
        let cases: [(&str, i64, Vec<i64>, Vec<i64>); 5] = [
            (
                "Bleach",
                2004,
                vec![366, 50],
                vec![269, 116674, 159322, 169755, 185874],
            ),
            ("Hunter x Hunter", 2011, vec![62, 74, 12], vec![11061]),
            ("Naruto", 2002, vec![52, 52, 54, 62], vec![20]),
            (
                "Naruto Shippūden",
                2007,
                vec![
                    32, 21, 18, 17, 24, 31, 8, 24, 21, 25, 21, 33, 20, 25, 28, 13, 11, 21, 20, 87,
                ],
                vec![1735],
            ),
            (
                "One Piece",
                1999,
                vec![
                    61, 16, 14, 39, 13, 52, 33, 35, 73, 45, 26, 14, 101, 58, 62, 50, 56, 55, 74,
                    14, 197, 67, 25,
                ],
                vec![21],
            ),
        ];
        for (title, year, seasons, expected) in cases {
            let local = LocalAnime {
                title: title.to_string(),
                year,
                seasons,
            };
            let mapping = client.resolve(&local).await.expect(title);
            let ids: Vec<i64> = mapping
                .entries
                .iter()
                .map(|entry| entry.anilist_id)
                .collect();
            println!("{title} {year}: total={} ids={ids:?}", mapping.total());
            assert_eq!(ids, expected, "{title}");
        }
    }
}
