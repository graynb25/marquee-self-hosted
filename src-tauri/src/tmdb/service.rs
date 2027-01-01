use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures_util::future::{BoxFuture, FutureExt, Shared};
use rusqlite::Connection;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::time::MissedTickBehavior;

use crate::db::cache::{self, CacheRow};
use crate::db::{now_secs, Db};
use crate::error::{AppError, AppResult, ErrorCode};
use crate::profiling;
use crate::security::keyring::{Credential, KeyKind};
use crate::tmdb::client::TmdbClient;
use crate::tmdb::models::{
    EpisodeAirRaw, MediaItem, MovieDetailRaw, Paged, SeasonDetailRaw, TvDetailRaw,
};
use crate::tmdb::normalize::{
    normalize_media_items, normalize_movie_detail, normalize_season_detail, normalize_tv_detail,
    NormalizedDetail, NormalizedSeasonDetail, NormalizedTitle,
};

const HOUR: i64 = 60 * 60;
const DAY: i64 = 24 * HOUR;

struct CachePolicy {
    kind: &'static str,
    fresh_secs: i64,
    while_refreshing_secs: i64,
    if_unreachable_secs: i64,
}

const TRENDING: CachePolicy = CachePolicy {
    kind: "trending",
    fresh_secs: HOUR,
    while_refreshing_secs: 6 * HOUR,
    if_unreachable_secs: 7 * DAY,
};
const BROWSE: CachePolicy = CachePolicy {
    kind: "browse",
    fresh_secs: HOUR,
    while_refreshing_secs: 6 * HOUR,
    if_unreachable_secs: 7 * DAY,
};
const SEARCH: CachePolicy = CachePolicy {
    kind: "search",
    fresh_secs: HOUR,
    while_refreshing_secs: 6 * HOUR,
    if_unreachable_secs: DAY,
};
const CALENDAR: CachePolicy = CachePolicy {
    kind: "calendar",
    fresh_secs: 6 * HOUR,
    while_refreshing_secs: 12 * HOUR,
    if_unreachable_secs: 3 * DAY,
};
const DETAIL: CachePolicy = CachePolicy {
    kind: "detail",
    fresh_secs: 6 * HOUR,
    while_refreshing_secs: DAY,
    if_unreachable_secs: 14 * DAY,
};
const LONGEST_USE_SECS: i64 = DETAIL.if_unreachable_secs;

#[derive(Debug, Clone)]
pub struct Fetched<T> {
    pub value: T,
    pub stale: bool,
    pub fetched_at: i64,
}

#[derive(Debug, Clone)]
pub struct SearchBatch {
    pub items: Vec<NormalizedTitle>,
    pub total_pages: i64,
    pub total_results: i64,
}

#[derive(Debug, Clone)]
pub struct BrowseBatch {
    pub items: Vec<NormalizedTitle>,
    pub total_pages: i64,
    pub total_results: i64,
}

#[derive(Debug, Clone)]
pub struct AirEpisode {
    pub tmdb_episode_id: Option<i64>,
    pub season_number: i64,
    pub episode_number: i64,
    pub name: String,
    pub overview: String,
    pub still_path: Option<String>,
    pub air_date: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct AirDates {
    pub next: Option<AirEpisode>,
    pub last: Option<AirEpisode>,
}

type Answer = AppResult<Fetched<Value>>;
type SharedAnswer = Shared<BoxFuture<'static, Answer>>;
type RefreshId = (String, Option<Credential>);

#[derive(Clone, Default)]
struct Refreshes(Arc<Mutex<HashMap<RefreshId, SharedAnswer>>>);

impl Refreshes {
    fn running(&self) -> MutexGuard<'_, HashMap<RefreshId, SharedAnswer>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct RunningRefresh {
    refreshes: Refreshes,
    id: RefreshId,
}

impl Drop for RunningRefresh {
    fn drop(&mut self) {
        self.refreshes.running().remove(&self.id);
    }
}

#[derive(Clone)]
pub struct TmdbService {
    db: Db,
    client: TmdbClient,
    version: String,
    refreshes: Refreshes,
}

impl TmdbService {
    pub fn new(db: Db, version: &str, credential: Option<Credential>) -> AppResult<Self> {
        let client = TmdbClient::new(version)?;
        if let Some(credential) = credential {
            client.set_credential(credential);
        }
        Ok(Self {
            db,
            client,
            version: version.to_string(),
            refreshes: Refreshes::default(),
        })
    }

    pub fn set_credential(&self, credential: Credential) {
        self.client.set_credential(credential);
    }

    pub fn clear_credential(&self) {
        self.client.clear_credential();
    }

    /// The credential this service holds, if any. Used to build a per-caller
    /// view that keeps the deployment default when the caller has no key.
    pub fn credential(&self) -> Option<Credential> {
        self.client.credential()
    }

    pub fn with_credential(&self, credential: Option<Credential>) -> Self {
        Self {
            db: self.db.clone(),
            client: self.client.with_credential(credential),
            version: self.version.clone(),
            refreshes: self.refreshes.clone(),
        }
    }

    pub fn with_base_url(&self, base_url: &str) -> AppResult<Self> {
        Ok(Self {
            db: self.db.clone(),
            client: self.client.with_base_url(base_url)?,
            version: self.version.clone(),
            refreshes: self.refreshes.clone(),
        })
    }

    pub fn key_kind(&self) -> KeyKind {
        self.client.key_kind()
    }

    pub fn has_key(&self) -> bool {
        self.client.has_credential()
    }

    pub async fn trending(
        &self,
        media_type: &str,
        window: &str,
        page: i64,
        language: &str,
    ) -> AppResult<Fetched<Vec<NormalizedTitle>>> {
        let path = format!("trending/{media_type}/{window}");
        let params = vec![
            ("language".to_string(), language.to_string()),
            ("page".to_string(), page.to_string()),
        ];
        let fallback = match media_type {
            "movie" => Some("movie"),
            "tv" => Some("tv"),
            _ => None,
        };
        let fetched = self.get_json(&TRENDING, &path, &params).await?;
        let page: Paged<MediaItem> = parse(fetched.value)?;
        let items = normalize_media_items(&page.results, fallback, fetched.fetched_at);
        Ok(Fetched {
            value: items,
            stale: fetched.stale,
            fetched_at: fetched.fetched_at,
        })
    }

    pub async fn discover(
        &self,
        media_type: &str,
        page: i64,
        language: &str,
        sort_by: &str,
    ) -> AppResult<Fetched<Vec<NormalizedTitle>>> {
        let path = match media_type {
            "movie" => "discover/movie",
            "tv" => "discover/tv",
            _ => return Err(AppError::validation("Unknown TMDB media type.")),
        };
        let params = vec![
            ("language".to_string(), language.to_string()),
            ("page".to_string(), page.to_string()),
            ("sort_by".to_string(), sort_by.to_string()),
            ("include_adult".to_string(), "false".to_string()),
            ("vote_count.gte".to_string(), "50".to_string()),
        ];
        let fetched = self.get_json(&TRENDING, path, &params).await?;
        let page: Paged<MediaItem> = parse(fetched.value)?;
        let items = normalize_media_items(&page.results, Some(media_type), fetched.fetched_at);
        Ok(Fetched {
            value: items,
            stale: fetched.stale,
            fetched_at: fetched.fetched_at,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn discover_filtered(
        &self,
        media_type: &str,
        page: i64,
        language: &str,
        region: &str,
        provider_id: Option<i64>,
        genre: Option<&str>,
        year: Option<i64>,
        sort_by: &str,
        origin_country: Option<&str>,
    ) -> AppResult<Fetched<BrowseBatch>> {
        let path = match media_type {
            "movie" => "discover/movie",
            "tv" => "discover/tv",
            _ => return Err(AppError::validation("Unknown TMDB media type.")),
        };

        let mut params = vec![
            ("language".to_string(), language.to_string()),
            ("page".to_string(), page.to_string()),
            ("sort_by".to_string(), sort_by.to_string()),
            ("include_adult".to_string(), "false".to_string()),
            (
                "vote_count.gte".to_string(),
                if sort_by == "vote_average.desc" {
                    "200".to_string()
                } else {
                    "50".to_string()
                },
            ),
        ];
        if let Some(provider_id) = provider_id {
            params.push(("watch_region".to_string(), region.to_string()));
            params.push(("with_watch_providers".to_string(), provider_id.to_string()));
        }
        if let Some(genre) = genre.filter(|value| !value.is_empty()) {
            params.push(("with_genres".to_string(), genre.to_string()));
        }
        if let Some(year) = year {
            params.push((
                if media_type == "movie" {
                    "primary_release_year".to_string()
                } else {
                    "first_air_date_year".to_string()
                },
                year.to_string(),
            ));
        }
        if let Some(origin_country) = origin_country {
            params.push((
                "with_origin_country".to_string(),
                origin_country.to_string(),
            ));
        }

        let fetched = self.get_json(&BROWSE, path, &params).await?;
        let page: Paged<MediaItem> = parse(fetched.value)?;
        let items = normalize_media_items(&page.results, Some(media_type), fetched.fetched_at);
        Ok(Fetched {
            value: BrowseBatch {
                items,
                total_pages: page.total_pages.max(1),
                total_results: page.total_results,
            },
            stale: fetched.stale,
            fetched_at: fetched.fetched_at,
        })
    }

    pub async fn air_dates(&self, tmdb_tv_id: i64, language: &str) -> AppResult<Fetched<AirDates>> {
        let path = format!("tv/{tmdb_tv_id}");
        let params = vec![("language".to_string(), language.to_string())];
        let fetched = self.get_json(&CALENDAR, &path, &params).await?;
        let raw: TvDetailRaw = parse(fetched.value)?;
        Ok(Fetched {
            value: AirDates {
                next: raw.next_episode_to_air.as_ref().map(normalize_air_episode),
                last: raw.last_episode_to_air.as_ref().map(normalize_air_episode),
            },
            stale: fetched.stale,
            fetched_at: fetched.fetched_at,
        })
    }

    pub async fn search(
        &self,
        query: &str,
        page: i64,
        language: &str,
    ) -> AppResult<Fetched<SearchBatch>> {
        let params = vec![
            ("query".to_string(), query.to_string()),
            ("language".to_string(), language.to_string()),
            ("page".to_string(), page.to_string()),
            ("include_adult".to_string(), "false".to_string()),
        ];
        let fetched = self.get_json(&SEARCH, "search/multi", &params).await?;
        let page: Paged<MediaItem> = parse(fetched.value)?;
        let items = normalize_media_items(&page.results, None, fetched.fetched_at);
        Ok(Fetched {
            value: SearchBatch {
                items,
                total_pages: page.total_pages.max(1),
                total_results: page.total_results,
            },
            stale: fetched.stale,
            fetched_at: fetched.fetched_at,
        })
    }

    pub async fn detail(
        &self,
        tmdb_kind: &str,
        tmdb_id: i64,
        language: &str,
        region: &str,
    ) -> AppResult<Fetched<NormalizedDetail>> {
        let path = format!("{tmdb_kind}/{tmdb_id}");
        let params = vec![
            ("language".to_string(), language.to_string()),
            (
                "append_to_response".to_string(),
                "credits,videos,external_ids,watch/providers,recommendations,images".to_string(),
            ),
            ("include_image_language".to_string(), "en,null".to_string()),
        ];
        let fetched = self.get_json(&DETAIL, &path, &params).await?;

        let detail = if tmdb_kind == "movie" {
            let raw: MovieDetailRaw = parse(fetched.value)?;
            normalize_movie_detail(&raw, region, fetched.fetched_at)
        } else if tmdb_kind == "tv" {
            let raw: TvDetailRaw = parse(fetched.value)?;
            normalize_tv_detail(&raw, region, fetched.fetched_at)
        } else {
            return Err(AppError::validation("Unknown TMDB media type."));
        };

        Ok(Fetched {
            value: detail,
            stale: fetched.stale,
            fetched_at: fetched.fetched_at,
        })
    }

    pub async fn season(
        &self,
        tmdb_tv_id: i64,
        season_number: i64,
        language: &str,
    ) -> AppResult<Fetched<NormalizedSeasonDetail>> {
        let path = format!("tv/{tmdb_tv_id}/season/{season_number}");
        let params = vec![("language".to_string(), language.to_string())];
        let fetched = self.get_json(&DETAIL, &path, &params).await?;
        let raw: SeasonDetailRaw = parse(fetched.value)?;
        Ok(Fetched {
            value: normalize_season_detail(&raw),
            stale: fetched.stale,
            fetched_at: fetched.fetched_at,
        })
    }

    pub async fn test_key(&self, provided: Option<&str>) -> AppResult<Fetched<()>> {
        let temporary: TmdbClient;
        let client = match provided {
            Some(value) => {
                let credential = Credential::from_key(value)?;
                temporary = TmdbClient::new(&self.version)?;
                temporary.set_credential(credential);
                &temporary
            }
            None => &self.client,
        };
        let response = client.get("configuration", &[], None).await?;
        if response.status != 200 {
            return Err(AppError::new(
                ErrorCode::TmdbError,
                "TMDB did not accept the key.",
            ));
        }
        Ok(Fetched {
            value: (),
            stale: false,
            fetched_at: now_secs(),
        })
    }

    async fn get_json(
        &self,
        policy: &'static CachePolicy,
        path: &str,
        params: &[(String, String)],
    ) -> AppResult<Fetched<Value>> {
        if !self.has_key() {
            return Err(AppError::no_tmdb_key());
        }

        let key = cache_key(path, params);
        let saved = self.saved_answer(&key).await?;
        let usable = |limit_secs| saved.as_ref().filter(|saved| saved.age_secs() < limit_secs);

        if let Some(saved) = usable(policy.fresh_secs) {
            record_cache(policy.kind, "fresh");
            return Ok(saved.answer(false));
        }
        if let Some(saved) = usable(policy.while_refreshing_secs) {
            record_cache(policy.kind, "refreshing");
            drop(self.start_or_join_refresh(policy, key, path, params));
            return Ok(saved.answer(false));
        }

        let started = profiling::timer();
        let refreshed = self.start_or_join_refresh(policy, key, path, params).await;
        if let Some(started) = started {
            profiling::note(profiling::Phase::Upstream, started.elapsed());
        }

        let fallback = match &refreshed {
            Err(error) if tmdb_is_unavailable(error) => usable(policy.if_unreachable_secs),
            _ => None,
        };
        match fallback {
            Some(saved) => {
                record_cache(policy.kind, "stale");
                Ok(saved.answer(true))
            }
            None => {
                record_cache(policy.kind, "miss");
                refreshed
            }
        }
    }

    fn start_or_join_refresh(
        &self,
        policy: &'static CachePolicy,
        key: String,
        path: &str,
        params: &[(String, String)],
    ) -> SharedAnswer {
        let id = (key.clone(), self.client.credential());
        let mut running = self.refreshes.running();
        if let Some(refresh) = running.get(&id) {
            return refresh.clone();
        }

        let registration = RunningRefresh {
            refreshes: self.refreshes.clone(),
            id: id.clone(),
        };
        let (service, path, params) = (self.clone(), path.to_string(), params.to_vec());
        let task = tokio::spawn(async move {
            let _registration = registration;
            let answer = service.fetch(policy, key, &path, &params).await;
            if let Err(error) = &answer {
                tracing::warn!(
                    code = error.code.as_str(),
                    kind = policy.kind,
                    "TMDB refresh failed"
                );
            }
            answer
        });
        let refresh = async move {
            task.await
                .unwrap_or_else(|_| Err(AppError::internal("The TMDB request stopped.")))
        }
        .boxed()
        .shared();
        running.insert(id, refresh.clone());
        refresh
    }

    async fn fetch(
        &self,
        policy: &CachePolicy,
        key: String,
        path: &str,
        params: &[(String, String)],
    ) -> AppResult<Fetched<Value>> {
        let saved = self.saved_answer(&key).await?;
        if let Some(saved) = &saved {
            if saved.age_secs() < policy.fresh_secs {
                return Ok(saved.answer(false));
            }
        }

        let params = params
            .iter()
            .map(|(name, value)| (name.as_str(), value.clone()))
            .collect::<Vec<_>>();
        let etag = saved.as_ref().and_then(|saved| saved.etag.as_deref());
        let response = self.client.get(path, &params, etag).await?;
        let now = now_secs();
        let expires_at = now + policy.fresh_secs;

        if let (304, Some(saved)) = (response.status, saved) {
            self.save(move |conn| cache::touch(conn, &key, now, expires_at))
                .await;
            return Ok(Fetched {
                fetched_at: now,
                ..saved.answer(false)
            });
        }

        let Some(value) = response.body else {
            return Err(AppError::new(
                ErrorCode::TmdbError,
                "TMDB returned an empty response.",
            ));
        };
        let row = CacheRow {
            key,
            kind: policy.kind.to_string(),
            body: value.to_string(),
            etag: response.etag,
            last_modified: response.last_modified,
            status: Some(i64::from(response.status)),
            fetched_at: now,
            expires_at,
        };
        self.save(move |conn| cache::put(conn, &row)).await;
        Ok(Fetched {
            value,
            stale: false,
            fetched_at: now,
        })
    }

    async fn save(&self, write: impl FnOnce(&Connection) -> AppResult<()> + Send + 'static) {
        if let Err(error) = self.db.run(move |conn| write(conn)).await {
            tracing::warn!(code = error.code.as_str(), "a TMDB answer was not saved");
        }
    }

    async fn saved_answer(&self, key: &str) -> AppResult<Option<SavedAnswer>> {
        let key = key.to_string();
        let row = self.db.run(move |conn| cache::get(conn, &key)).await?;
        Ok(row.and_then(|row| {
            Some(SavedAnswer {
                value: serde_json::from_str(&row.body).ok()?,
                etag: row.etag,
                fetched_at: row.fetched_at,
            })
        }))
    }

    pub async fn delete_old_answers_daily(self) {
        let mut daily = tokio::time::interval(Duration::from_secs(DAY as u64));
        daily.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            daily.tick().await;
            let oldest = now_secs() - LONGEST_USE_SECS;
            let deleted = self
                .db
                .run(move |conn| cache::delete_fetched_before(conn, oldest))
                .await;
            if let Err(error) = deleted {
                tracing::warn!(
                    code = error.code.as_str(),
                    "old TMDB answers were not deleted"
                );
            }
        }
    }
}

struct SavedAnswer {
    value: Value,
    etag: Option<String>,
    fetched_at: i64,
}

impl SavedAnswer {
    fn age_secs(&self) -> i64 {
        now_secs().saturating_sub(self.fetched_at)
    }

    fn answer(&self, stale: bool) -> Fetched<Value> {
        Fetched {
            value: self.value.clone(),
            stale,
            fetched_at: self.fetched_at,
        }
    }
}

fn tmdb_is_unavailable(error: &AppError) -> bool {
    matches!(
        error.code,
        ErrorCode::NetworkOffline
            | ErrorCode::NetworkTimeout
            | ErrorCode::NetworkError
            | ErrorCode::Tmdb429
            | ErrorCode::TmdbError
    )
}

/// The cache kind is a fixed name chosen by each caller, never a key or path.
fn record_cache(kind: &str, result: &str) {
    profiling::add(
        &profiling::registry::CACHE_LOOKUPS,
        &[("cache", "tmdb"), ("kind", kind), ("result", result)],
        1,
    );
}

fn normalize_air_episode(raw: &EpisodeAirRaw) -> AirEpisode {
    AirEpisode {
        tmdb_episode_id: raw.id,
        season_number: raw.season_number,
        episode_number: raw.episode_number,
        name: raw.name.clone().unwrap_or_default(),
        overview: raw.overview.clone().unwrap_or_default(),
        still_path: raw.still_path.clone(),
        air_date: raw.air_date.clone(),
    }
}

fn parse<T: DeserializeOwned>(value: Value) -> AppResult<T> {
    serde_json::from_value(value).map_err(|error| {
        tracing::warn!(%error, "TMDB response shape was not recognized");
        AppError::new(
            ErrorCode::TmdbError,
            "TMDB returned an unexpected response shape.",
        )
    })
}

fn cache_key(path: &str, params: &[(String, String)]) -> String {
    let mut key = format!("tmdb:{path}");
    if !params.is_empty() {
        key.push('?');
        key.push_str(
            &params
                .iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect::<Vec<_>>()
                .join("&"),
        );
    }
    key
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};

    use tokio::sync::Semaphore;

    use super::*;

    #[test]
    fn cache_keys_never_include_auth() {
        let key = cache_key(
            "search/multi",
            &[("query".to_string(), "fight club".to_string())],
        );
        assert_eq!(key, "tmdb:search/multi?query=fight club");
        assert!(!key.contains("api_key"));
    }

    const PATH: &str = "trending/all/day";

    struct Upstream {
        base_url: String,
        requests: Arc<AtomicUsize>,
        status: Arc<AtomicU16>,
        gate: Arc<Semaphore>,
    }

    async fn upstream() -> Upstream {
        let requests = Arc::new(AtomicUsize::new(0));
        let status = Arc::new(AtomicU16::new(200));
        let gate = Arc::new(Semaphore::new(Semaphore::MAX_PERMITS));
        let (count, answer) = (Arc::clone(&requests), Arc::clone(&status));
        let held = Arc::clone(&gate);
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri| async move {
            let number = count.fetch_add(1, Ordering::SeqCst) + 1;
            held.acquire().await.expect("gate").forget();
            let status = match uri.query() {
                Some(query) if query.contains("rejectedkey") => 401,
                _ => answer.load(Ordering::SeqCst),
            };
            (
                axum::http::StatusCode::from_u16(status).expect("status"),
                axum::Json(serde_json::json!({
                    "number": number,
                    "id": 550,
                    "title": "Fight Club",
                    "watch/providers": { "results": { "US": {
                        "link": "https://www.themoviedb.org/movie/550/watch",
                        "flatrate": [{ "provider_id": 8, "provider_name": "Netflix" }]
                    } } }
                })),
            )
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let base_url = format!("http://{}/3/", listener.local_addr().expect("address"));
        tokio::spawn(async move { axum::serve(listener, app).await });
        Upstream {
            base_url,
            requests,
            status,
            gate,
        }
    }

    impl Upstream {
        fn service(&self) -> TmdbService {
            let key = Credential::from_key("acceptedkey").expect("key");
            TmdbService::new(Db::open_in_memory().expect("db"), "0.1.0", Some(key))
                .and_then(|service| service.with_base_url(&self.base_url))
                .expect("service")
        }

        fn requests(&self) -> usize {
            self.requests.load(Ordering::SeqCst)
        }

        fn hold_answers(&self) {
            self.gate.forget_permits(Semaphore::MAX_PERMITS);
        }

        fn release_answers(&self) {
            self.gate.add_permits(Semaphore::MAX_PERMITS);
        }

        async fn received(&self, requests: usize) {
            let arrived = async {
                while self.requests() < requests {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(5), arrived)
                .await
                .expect("the requests reach TMDB");
        }
    }

    fn save_answer(service: &TmdbService, age: i64) {
        let fetched_at = now_secs() - age;
        service
            .db
            .with_conn(|conn| {
                cache::put(
                    conn,
                    &CacheRow {
                        key: cache_key(PATH, &[]),
                        kind: TRENDING.kind.to_string(),
                        body: r#"{"number":"saved"}"#.to_string(),
                        etag: None,
                        last_modified: None,
                        status: Some(200),
                        fetched_at,
                        expires_at: fetched_at + TRENDING.fresh_secs,
                    },
                )
            })
            .expect("save");
    }

    async fn ask(service: &TmdbService) -> AppResult<(Value, bool)> {
        let answer = service.get_json(&TRENDING, PATH, &[]).await?;
        Ok((answer.value["number"].clone(), answer.stale))
    }

    #[tokio::test]
    async fn requests_for_the_same_answer_share_one_call() {
        let upstream = upstream().await;
        let service = upstream.service();
        let answers = futures_util::future::join_all((0..5).map(|_| ask(&service))).await;
        for answer in answers {
            assert_eq!(answer.expect("answer"), (1.into(), false));
        }
        assert_eq!(ask(&service).await.expect("fresh"), (1.into(), false));
        assert_eq!(upstream.requests(), 1);
    }

    #[tokio::test]
    async fn a_rejected_key_does_not_fail_someone_elses_request() {
        let upstream = upstream().await;
        let service = upstream.service();
        let rejected =
            service.with_credential(Some(Credential::from_key("rejectedkey").expect("key")));
        upstream.hold_answers();
        let both_sent = async {
            upstream.received(2).await;
            upstream.release_answers();
        };
        let (refused, answered, ()) = tokio::join!(ask(&rejected), ask(&service), both_sent);
        assert_eq!(refused.expect_err("refused").code, ErrorCode::Tmdb401);
        assert!(answered.is_ok());
    }

    #[tokio::test]
    async fn an_older_answer_is_served_while_it_refreshes() {
        let upstream = upstream().await;
        let service = upstream.service();
        save_answer(&service, TRENDING.fresh_secs);
        assert_eq!(ask(&service).await.expect("saved"), ("saved".into(), false));

        let refreshed = async {
            while ask(&service).await.expect("answer").0 != 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), refreshed)
            .await
            .expect("the refresh replaces the saved answer");
        assert_eq!(upstream.requests(), 1);
    }

    #[tokio::test]
    async fn an_answer_past_its_limit_waits_for_tmdb() {
        let upstream = upstream().await;
        let service = upstream.service();
        save_answer(&service, TRENDING.while_refreshing_secs);
        assert_eq!(ask(&service).await.expect("new"), (1.into(), false));
    }

    #[tokio::test]
    async fn a_saved_answer_covers_for_a_failing_tmdb() {
        for (status, code) in [(429, ErrorCode::Tmdb429), (503, ErrorCode::TmdbError)] {
            let upstream = upstream().await;
            upstream.status.store(status, Ordering::SeqCst);
            let service = upstream.service();
            assert_eq!(ask(&service).await.expect_err("nothing saved").code, code);

            save_answer(&service, TRENDING.while_refreshing_secs);
            assert_eq!(ask(&service).await.expect("saved"), ("saved".into(), true));

            save_answer(&service, TRENDING.if_unreachable_secs);
            assert_eq!(ask(&service).await.expect_err("too old").code, code);
        }
    }

    #[tokio::test]
    async fn a_saved_answer_does_not_hide_a_rejected_key_or_a_missing_title() {
        for (status, code) in [(401, ErrorCode::Tmdb401), (404, ErrorCode::NotFound)] {
            let upstream = upstream().await;
            upstream.status.store(status, Ordering::SeqCst);
            let service = upstream.service();
            save_answer(&service, TRENDING.while_refreshing_secs);
            assert_eq!(ask(&service).await.expect_err("refused").code, code);
        }
    }

    #[tokio::test]
    async fn an_unchanged_answer_is_fresh_again() {
        let upstream = upstream().await;
        upstream.status.store(304, Ordering::SeqCst);
        let service = upstream.service();
        save_answer(&service, TRENDING.while_refreshing_secs);
        for _ in 0..2 {
            assert_eq!(ask(&service).await.expect("saved"), ("saved".into(), false));
        }
        assert_eq!(upstream.requests(), 1);
    }

    #[tokio::test]
    async fn a_finished_refresh_keeps_no_key_in_memory() {
        let upstream = upstream().await;
        let service = upstream.service();
        ask(&service).await.expect("answer");
        assert!(service.refreshes.running().is_empty());
    }

    #[tokio::test]
    async fn a_caller_that_leaves_does_not_fail_the_others() {
        let upstream = upstream().await;
        let service = upstream.service();
        upstream.hold_answers();
        let first = tokio::spawn({
            let service = service.clone();
            async move { ask(&service).await }
        });
        upstream.received(1).await;
        first.abort();
        assert!(first.await.expect_err("left").is_cancelled());

        let release = async { upstream.release_answers() };
        let (stayed, ()) = tokio::join!(ask(&service), release);
        assert_eq!(stayed.expect("answer"), (1.into(), false));
        assert_eq!(upstream.requests(), 1);
    }

    #[tokio::test]
    async fn a_title_and_where_to_watch_it_take_one_request() {
        let upstream = upstream().await;
        let title = upstream.service().detail("movie", 550, "en-US", "US").await;
        let offers = title.expect("title").value.offers;
        assert_eq!(offers.len(), 1);
        assert_eq!(upstream.requests(), 1);
    }

    #[tokio::test]
    #[ignore = "requires TMDB_API_KEY in the environment"]
    async fn tmdb_live_smoke() {
        let Ok(key) = std::env::var("TMDB_API_KEY") else {
            return;
        };
        let db = Db::open_in_memory().expect("db");
        let service = TmdbService::new(
            db,
            "0.1.0",
            Some(Credential::from_key(&key).expect("valid key")),
        )
        .expect("service");
        let fetched = service
            .trending("movie", "day", 1, "en-US")
            .await
            .expect("live trending");
        assert!(!fetched.value.is_empty());
    }
}
