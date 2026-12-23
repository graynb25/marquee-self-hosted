use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::db::cache::{self, CacheRow};
use crate::db::{now_secs, Db};
use crate::error::{AppError, AppResult};
use crate::security::keyring::{Credential, KeyKind};
use crate::tmdb::client::TmdbClient;
use crate::tmdb::models::{
    EpisodeAirRaw, MediaItem, MovieDetailRaw, Paged, SeasonDetailRaw, TvDetailRaw, WatchProviders,
};
use crate::tmdb::normalize::{
    normalize_media_items, normalize_movie_detail, normalize_season_detail, normalize_tv_detail,
    normalize_watch_providers, NormalizedDetail, NormalizedOffer, NormalizedSeasonDetail,
    NormalizedTitle,
};

pub const TRENDING_TTL_SECS: i64 = 60 * 60;
pub const DETAIL_TTL_SECS: i64 = 24 * 60 * 60;
pub const PROVIDERS_TTL_SECS: i64 = 6 * 60 * 60;
pub const SEARCH_TTL_SECS: i64 = 10 * 60;
pub const BROWSE_TTL_SECS: i64 = 15 * 60;
pub const CALENDAR_TTL_SECS: i64 = 30 * 60;

const TRENDING_STALE_SECS: i64 = 7 * 24 * 60 * 60;
const DETAIL_STALE_SECS: i64 = 90 * 24 * 60 * 60;
const PROVIDERS_STALE_SECS: i64 = 14 * 24 * 60 * 60;
const SEARCH_STALE_SECS: i64 = 24 * 60 * 60;
const BROWSE_STALE_SECS: i64 = 7 * 24 * 60 * 60;
const CALENDAR_STALE_SECS: i64 = 3 * 24 * 60 * 60;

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

pub struct TmdbService {
    db: Db,
    client: TmdbClient,
    version: String,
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

    /// A view of this service with another credential. It shares the database
    /// handle, the HTTP client and the rate limiter.
    pub fn with_credential(&self, credential: Option<Credential>) -> Self {
        Self {
            db: self.db.clone(),
            client: self.client.with_credential(credential),
            version: self.version.clone(),
        }
    }

    /// Test only: the same service against a local stand-in server, so key
    /// validation runs without the network.
    #[cfg(test)]
    pub fn with_base_url(&self, base_url: &str) -> AppResult<Self> {
        Ok(Self {
            db: self.db.clone(),
            client: self.client.with_base_url(base_url)?,
            version: self.version.clone(),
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
        let fetched = self
            .get_json(
                "trending",
                TRENDING_TTL_SECS,
                TRENDING_STALE_SECS,
                &path,
                &params,
            )
            .await?;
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
        let fetched = self
            .get_json(
                "trending",
                TRENDING_TTL_SECS,
                TRENDING_STALE_SECS,
                path,
                &params,
            )
            .await?;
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

        let fetched = self
            .get_json("browse", BROWSE_TTL_SECS, BROWSE_STALE_SECS, path, &params)
            .await?;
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
        let fetched = self
            .get_json(
                "calendar",
                CALENDAR_TTL_SECS,
                CALENDAR_STALE_SECS,
                &path,
                &params,
            )
            .await?;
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
        let fetched = self
            .get_json(
                "search",
                SEARCH_TTL_SECS,
                SEARCH_STALE_SECS,
                "search/multi",
                &params,
            )
            .await?;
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
        let fetched = self
            .get_json("detail", DETAIL_TTL_SECS, DETAIL_STALE_SECS, &path, &params)
            .await?;
        let mut stale = fetched.stale;

        let mut detail = if tmdb_kind == "movie" {
            let raw: MovieDetailRaw = parse(fetched.value)?;
            normalize_movie_detail(&raw, region, fetched.fetched_at)
        } else if tmdb_kind == "tv" {
            let raw: TvDetailRaw = parse(fetched.value)?;
            normalize_tv_detail(&raw, region, fetched.fetched_at)
        } else {
            return Err(AppError::validation("Unknown TMDB media type."));
        };

        match self.watch_providers(tmdb_kind, tmdb_id, region).await {
            Ok(offers) => {
                detail.offers = offers.value;
                stale |= offers.stale;
            }
            Err(error) => {
                tracing::warn!(
                    code = error.code.as_str(),
                    diagnostics_id = %error.diagnostics_id,
                    "watch provider refresh failed; keeping detail offers"
                );
                stale = true;
            }
        }

        Ok(Fetched {
            value: detail,
            stale,
            fetched_at: fetched.fetched_at,
        })
    }

    pub async fn watch_providers(
        &self,
        tmdb_kind: &str,
        tmdb_id: i64,
        region: &str,
    ) -> AppResult<Fetched<Vec<NormalizedOffer>>> {
        let path = format!("{tmdb_kind}/{tmdb_id}/watch/providers");
        let fetched = self
            .get_json(
                "providers",
                PROVIDERS_TTL_SECS,
                PROVIDERS_STALE_SECS,
                &path,
                &[],
            )
            .await?;
        let raw: WatchProviders = parse(fetched.value)?;
        Ok(Fetched {
            value: normalize_watch_providers(&raw, region),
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
        let fetched = self
            .get_json("detail", DETAIL_TTL_SECS, DETAIL_STALE_SECS, &path, &params)
            .await?;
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
                crate::error::ErrorCode::TmdbError,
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
        kind: &str,
        ttl_secs: i64,
        stale_secs: i64,
        path: &str,
        params: &[(String, String)],
    ) -> AppResult<Fetched<Value>> {
        if !self.has_key() {
            return Err(AppError::no_tmdb_key());
        }

        let key = cache_key(path, params);
        let cached = self
            .db
            .run({
                let key = key.clone();
                move |conn| cache::get(conn, &key)
            })
            .await?;
        let now = now_secs();

        if let Some(row) = &cached {
            if row.is_fresh(now) {
                if let Ok(value) = serde_json::from_str::<Value>(&row.body) {
                    record_cache(kind, "fresh");
                    return Ok(Fetched {
                        value,
                        stale: false,
                        fetched_at: row.fetched_at,
                    });
                }
                tracing::warn!(cache_key = %row.key, "cached TMDB body is not valid JSON");
            }
        }

        let etag = cached.as_ref().and_then(|row| row.etag.as_deref());
        let borrowed = params
            .iter()
            .map(|(key, value)| (key.as_str(), value.clone()))
            .collect::<Vec<_>>();

        let response = match self.client.get(path, &borrowed, etag).await {
            Ok(response) => response,
            Err(error) if error.code == crate::error::ErrorCode::Tmdb429 => return Err(error),
            Err(error) => {
                if let Some(row) = cached {
                    if now <= row.fetched_at.saturating_add(stale_secs) {
                        if let Ok(value) = serde_json::from_str::<Value>(&row.body) {
                            record_cache(kind, "stale");
                            return Ok(Fetched {
                                value,
                                stale: true,
                                fetched_at: row.fetched_at,
                            });
                        }
                    }
                }
                return Err(error);
            }
        };

        if response.status == 304 {
            if let Some(row) = cached {
                self.db
                    .run({
                        let key = key.clone();
                        move |conn| cache::touch(conn, &key, now, now + ttl_secs)
                    })
                    .await?;
                let value = serde_json::from_str::<Value>(&row.body).map_err(|_| {
                    AppError::new(
                        crate::error::ErrorCode::TmdbError,
                        "TMDB returned a cached response that could not be read.",
                    )
                })?;
                record_cache(kind, "revalidated");
                return Ok(Fetched {
                    value,
                    stale: false,
                    fetched_at: now,
                });
            }
        }

        let Some(body) = response.body else {
            return Err(AppError::new(
                crate::error::ErrorCode::TmdbError,
                "TMDB returned an empty response.",
            ));
        };

        record_cache(kind, "miss");
        let row = CacheRow {
            key: key.clone(),
            kind: kind.to_string(),
            body: body.to_string(),
            etag: response.etag,
            last_modified: response.last_modified,
            status: Some(response.status as i64),
            fetched_at: now,
            expires_at: now + ttl_secs,
        };
        self.db
            .run({
                let row = row.clone();
                move |conn| cache::put(conn, &row)
            })
            .await?;

        Ok(Fetched {
            value: body,
            stale: false,
            fetched_at: now,
        })
    }
}

/// The cache kind is a fixed name chosen by each caller, never a key or path.
fn record_cache(kind: &str, result: &str) {
    crate::profiling::add(
        &crate::profiling::registry::CACHE_LOOKUPS,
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
            crate::error::ErrorCode::TmdbError,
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
    use super::*;
    use crate::db::Db;
    use crate::security::keyring::Credential;

    #[test]
    fn cache_keys_never_include_auth() {
        let key = cache_key(
            "search/multi",
            &[("query".to_string(), "fight club".to_string())],
        );
        assert_eq!(key, "tmdb:search/multi?query=fight club");
        assert!(!key.contains("api_key"));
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
