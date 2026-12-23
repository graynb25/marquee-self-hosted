use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

use rusqlite::OptionalExtension;

use crate::db::catalog;
use crate::db::now_secs;
use crate::db::scoped::{self, Scope};
use crate::db::stremio::{self, StremioAddonRecord};
use crate::db::Db;
use crate::domain::ProgressSummary;
use crate::error::{AppError, AppResult};
use crate::ext::net::HostRule;
use crate::ext::pstream_proxy::{ProxyOwner, PstreamProxy};
use crate::player::{PlaybackKind, PlaybackPlan, PlaybackSubtitle, PlaybackVariant};
use crate::security::keyring;
use crate::stremio::client::{self, ValidatedManifest};
use crate::stremio::resolve::{self, StremioStreamItem, MAX_PARALLEL_ADDONS, STREAMS_TIMEOUT_SECS};

/// One installed addon as seen over IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StremioAddonInfo {
    pub id: String,
    pub name: String,
    pub version: String,
    pub manifest_url: String,
    pub resources: Vec<String>,
    pub types: Vec<String>,
    pub prefixes: Vec<String>,
    pub enabled: bool,
    pub installed_at: i64,
    pub updated_at: i64,
}

/// Stream query input. The WebView supplies a title id only, never a URL.
/// Unknown fields are refused so a URL, header, token or tenant id cannot be
/// smuggled beside the title id.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StremioStreamsInput {
    pub title_id: String,
    #[serde(default)]
    pub season: Option<i64>,
    #[serde(default)]
    pub episode: Option<i64>,
}

/// Combined stream entries across every enabled addon. Playable entries come
/// first. Handoff entries carry only an external URL for the browser.
/// Queried addons are stream capable addons that were asked. Catalog only
/// addons were skipped and never return streams.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StremioStreamsResult {
    pub video_id: String,
    pub stremio_type: String,
    pub streams: Vec<StremioStreamItem>,
    #[serde(default)]
    pub queried_addons: Vec<String>,
    #[serde(default)]
    pub catalog_only_addons: Vec<String>,
}

/// Plan input from the WebView. The addon id and the video id from a prior
/// streams call select the stream. The index picks one playable entry.
/// No URL crosses the bridge. Unknown fields are refused.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StremioPlanInput {
    pub addon_id: String,
    pub video_id: String,
    #[serde(default)]
    pub stream_index: Option<i64>,
    #[serde(default)]
    pub start_position_sec: Option<i64>,
}

/// Progress input from the player. The title id is the catalogue boundary id
/// and the video id carries the IMDb shape for episode lookup. The addon id
/// becomes the history source id. Unknown fields are refused.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StremioProgressInput {
    pub title_id: String,
    pub video_id: String,
    pub addon_id: String,
    pub event: String,
    pub position_sec: i64,
    pub duration_sec: i64,
    #[serde(default)]
    pub paused: bool,
}

/// A browser handoff resolved in Rust. The URL is validated before it opens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StremioOpenResult {
    pub url: String,
    pub display_host: String,
}

/// Fresh manifest check for one addon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StremioAddonHealth {
    pub addon_id: String,
    pub ok: bool,
    pub checked_at: i64,
    pub duration_ms: i64,
    pub message: String,
}

/// The addon network seam. The real implementation fetches through the
/// copied client and resolve modules with the manifest URL policy intact.
/// Tests substitute a mock so add, streams, health and plan run without any
/// network and never claim a real addon answer.
pub trait StremioUpstream: Send + Sync {
    fn fetch_manifest(
        &self,
        url: &str,
        version: &str,
    ) -> Pin<Box<dyn Future<Output = AppResult<ValidatedManifest>> + Send + '_>>;
    fn fetch_streams(
        &self,
        base: &str,
        stremio_type: &str,
        video_id: &str,
        version: &str,
    ) -> Pin<Box<dyn Future<Output = AppResult<Value>> + Send + '_>>;
    fn fetch_meta(
        &self,
        base: &str,
        stremio_type: &str,
        item_id: &str,
        version: &str,
    ) -> Pin<Box<dyn Future<Output = AppResult<Value>> + Send + '_>>;
}

/// The production upstream: the copied manifest and stream fetchers, with
/// every redirect hop and origin rechecked exactly as on desktop.
pub struct RealStremioUpstream;

impl StremioUpstream for RealStremioUpstream {
    fn fetch_manifest(
        &self,
        url: &str,
        version: &str,
    ) -> Pin<Box<dyn Future<Output = AppResult<ValidatedManifest>> + Send + '_>> {
        let url = url.to_string();
        let version = version.to_string();
        Box::pin(async move {
            let parsed = client::validate_manifest_url(&url)?;
            timed_upstream(
                "stremio_manifest",
                client::fetch_manifest(&parsed, &version),
            )
            .await
        })
    }

    fn fetch_streams(
        &self,
        base: &str,
        stremio_type: &str,
        video_id: &str,
        version: &str,
    ) -> Pin<Box<dyn Future<Output = AppResult<Value>> + Send + '_>> {
        let base = base.to_string();
        let stremio_type = stremio_type.to_string();
        let video_id = video_id.to_string();
        let version = version.to_string();
        Box::pin(async move {
            let http = resolve::streams_client(&version)?;
            timed_upstream(
                "stremio_streams",
                resolve::fetch_addon_streams(&http, &base, &stremio_type, &video_id),
            )
            .await
        })
    }

    fn fetch_meta(
        &self,
        base: &str,
        stremio_type: &str,
        item_id: &str,
        version: &str,
    ) -> Pin<Box<dyn Future<Output = AppResult<Value>> + Send + '_>> {
        let base = base.to_string();
        let stremio_type = stremio_type.to_string();
        let item_id = item_id.to_string();
        let version = version.to_string();
        Box::pin(async move {
            let http = client::meta_client(&version)?;
            timed_upstream(
                "stremio_meta",
                client::fetch_meta_json(&http, &base, &stremio_type, &item_id),
            )
            .await
        })
    }
}

/// Time a whole addon fetch, redirects and body included, when profiling is
/// on. The outcome is the error code, never the addon URL.
async fn timed_upstream<T>(
    service: &str,
    call: impl Future<Output = AppResult<T>>,
) -> AppResult<T> {
    let Some(started) = crate::profiling::timer() else {
        return call.await;
    };
    let result = call.await;
    let outcome = match &result {
        Ok(_) => "ok",
        Err(error) => error.code.as_str(),
    };
    crate::profiling::observe_upstream(service, outcome, started);
    result
}

#[derive(Clone)]
pub struct StremioService {
    db: Db,
    version: String,
    upstream: Arc<dyn StremioUpstream>,
}

impl StremioService {
    pub fn new(db: Db, version: &'static str) -> Self {
        Self {
            db,
            version: version.to_string(),
            upstream: Arc::new(RealStremioUpstream),
        }
    }

    /// Test construction with a mock upstream. Compiled only into the test
    /// build, so the server binary always carries the real fetchers.
    #[cfg(test)]
    pub fn new_for_tests(
        db: Db,
        version: &'static str,
        upstream: Arc<dyn StremioUpstream>,
    ) -> Self {
        Self {
            db,
            version: version.to_string(),
            upstream,
        }
    }

    /// Add a user supplied addon. The manifest URL is validated, fetched and
    /// rechecked before anything is stored. No URL from the WebView is trusted.
    pub async fn add(&self, manifest_url: String) -> AppResult<StremioAddonInfo> {
        let url = client::validate_manifest_url(&manifest_url)?;
        let canonical = url.to_string();
        let manifest = self
            .upstream
            .fetch_manifest(url.as_str(), &self.version)
            .await?;
        let now = now_secs();
        let record = record_for(&manifest, &canonical, now);
        let info = info_for(&record)?;
        self.db
            .run(move |conn| {
                if stremio::list_addons(conn)?
                    .into_iter()
                    .any(|row| row.manifest_url == canonical && row.id != record.id)
                {
                    return Err(AppError::validation("That manifest URL is already added."));
                }
                let mut stored = record.clone();
                if let Some(existing) = stremio::get_addon(conn, &stored.id)? {
                    stored.enabled = existing.enabled;
                    stored.installed_at = existing.installed_at;
                }
                stremio::upsert_addon(conn, &stored)?;
                stremio::insert_log(conn, &stored.id, "info", "The addon manifest was added.")?;
                Ok(())
            })
            .await?;
        Ok(info)
    }

    pub async fn list(&self) -> AppResult<Vec<StremioAddonInfo>> {
        let rows = self.db.run(|conn| stremio::list_addons(conn)).await?;
        rows.iter().map(info_for).collect()
    }

    pub async fn remove(&self, addon_id: String) -> AppResult<()> {
        let id = check_addon_id(&addon_id)?;
        self.db
            .run(move |conn| stremio::remove_addon(conn, &id))
            .await
    }

    pub async fn toggle(&self, addon_id: String, enabled: bool) -> AppResult<StremioAddonInfo> {
        let id = check_addon_id(&addon_id)?;
        let db = self.db.clone();
        db.run(move |conn| {
            stremio::set_enabled(conn, &id, enabled)?;
            let row = stremio::get_addon(conn, &id)?
                .ok_or_else(|| AppError::not_found("That Stremio addon is not installed."))?;
            stremio::insert_log(
                conn,
                &id,
                "info",
                if enabled {
                    "The addon was enabled."
                } else {
                    "The addon was disabled."
                },
            )?;
            info_for(&row)
        })
        .await
    }

    /// Resolve streams for a local title across every enabled addon. The title
    /// id maps to a stored IMDb id; episodes append season and episode. When
    /// no IMDb id is stored, enabled meta addons are asked for one and the
    /// result is cached. Only stream addons are queried. Catalog only addons
    /// are skipped with an info log. At most four addons run at once inside
    /// one 8 second budget. Playable entries sort first. Playable addons
    /// also upsert one addon offer each.
    pub async fn streams(&self, input: StremioStreamsInput) -> AppResult<StremioStreamsResult> {
        let title_id = input.title_id.trim().to_string();
        if title_id.is_empty() || title_id.len() > 256 {
            return Err(AppError::validation("That title id is not valid."));
        }
        let season = input.season;
        let episode = input.episode;
        let (internal_id, kind, mut imdb_id, tmdb_id) = self
            .db
            .run(move |conn| {
                let internal = catalog::resolve_title_id(conn, &title_id)?;
                let kind = stremio::title_kind(conn, internal)?;
                let imdb = stremio::imdb_id_for_title(conn, internal)?;
                let tmdb = stremio::tmdb_id_for_title(conn, internal)?;
                Ok::<_, AppError>((internal, kind, imdb, tmdb))
            })
            .await?;
        let stremio_type = resolve::stremio_type_for_title_kind(&kind)?;

        let addons: Vec<StremioAddonRecord> = self
            .db
            .run(|conn| {
                Ok(stremio::list_addons(conn)?
                    .into_iter()
                    .filter(|row| row.enabled)
                    .collect())
            })
            .await?;

        if imdb_id.is_none() {
            let found = self
                .lookup_meta_imdb(&addons, stremio_type, tmdb_id.as_deref())
                .await?;
            if let Some(imdb) = found {
                let imdb_clone = imdb.clone();
                self.db
                    .run(move |conn| stremio::cache_imdb_id(conn, internal_id, &imdb_clone))
                    .await?;
                imdb_id = Some(imdb);
            }
        }
        let Some(imdb) = imdb_id else {
            return Err(AppError::validation(
                "That title has no IMDb id yet, so no addon stream can be matched.",
            ));
        };
        let video_id = resolve::video_id_for(&imdb, stremio_type, season, episode)?;

        let (stream_addons, catalog_only_names) = split_stream_addons(&addons);
        if !catalog_only_names.is_empty() {
            let db = self.db.clone();
            let names = catalog_only_names.clone();
            let ids: Vec<String> = addons
                .iter()
                .filter(|row| !client::has_stream_resource(&resources_for(row)))
                .map(|row| row.id.clone())
                .collect();
            db.run(move |conn| {
                for (addon_id, name) in ids.iter().zip(names.iter()) {
                    let message = format!("{name} is catalog only, so it never returns streams.");
                    let _ = stremio::insert_log(conn, addon_id, "info", &message);
                }
                Ok(())
            })
            .await?;
        }
        if stream_addons.is_empty() {
            return Ok(StremioStreamsResult {
                video_id,
                stremio_type: stremio_type.to_string(),
                streams: Vec::new(),
                queried_addons: Vec::new(),
                catalog_only_addons: catalog_only_names,
            });
        }

        let semaphore = Arc::new(Semaphore::new(MAX_PARALLEL_ADDONS));
        let jobs = stream_addons.iter().map(|addon| {
            let upstream = Arc::clone(&self.upstream);
            let version = self.version.clone();
            let permit_source = Arc::clone(&semaphore);
            let base = client::addon_base_url(
                &reqwest::Url::parse(&addon.manifest_url).expect("stored manifest URL parses"),
            );
            let addon_id = addon.id.clone();
            let addon_name = addon.name.clone();
            let stremio_type = stremio_type.to_string();
            let video_id = video_id.clone();
            async move {
                let _permit = permit_source.acquire_owned().await.ok();
                let result = upstream
                    .fetch_streams(&base, &stremio_type, &video_id, &version)
                    .await;
                (addon_id, addon_name, result)
            }
        });
        let gathered = tokio::time::timeout(
            Duration::from_secs(STREAMS_TIMEOUT_SECS),
            futures_util::future::join_all(jobs),
        )
        .await
        .map_err(|_| {
            AppError::new(
                crate::error::ErrorCode::NetworkTimeout,
                "The addons did not answer in time.",
            )
        })?;

        let mut streams = Vec::new();
        let mut failures = Vec::new();
        for (addon_id, addon_name, result) in gathered {
            match result {
                Ok(body) => {
                    streams.extend(resolve::map_stream_response(&addon_id, &addon_name, &body));
                }
                Err(error) => failures.push((addon_id, error.message.clone())),
            }
        }
        resolve::sort_streams(&mut streams);

        if !failures.is_empty() {
            let db = self.db.clone();
            db.run(move |conn| {
                for (addon_id, reason) in &failures {
                    let _ = stremio::insert_log(conn, addon_id, "warn", reason);
                }
                Ok(())
            })
            .await?;
        }

        // One offer row per addon with at least one playable stream. The
        // provider slug is the addon id and the monetization is addon.
        let playable_addons: Vec<(String, String)> = {
            use std::collections::{HashMap, HashSet};
            let mut names: HashMap<String, String> = HashMap::new();
            for addon in &stream_addons {
                names.insert(addon.id.clone(), addon.name.clone());
            }
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for item in streams.iter().filter(|item| item.playable) {
                if seen.insert(item.addon_id.clone()) {
                    let name = names
                        .get(&item.addon_id)
                        .cloned()
                        .unwrap_or_else(|| item.addon_id.clone());
                    out.push((item.addon_id.clone(), name));
                }
            }
            out
        };
        if !playable_addons.is_empty() {
            let db = self.db.clone();
            db.run(move |conn| {
                let region = crate::db::settings::load(conn)?.region;
                let episode_row = if season.is_some() || episode.is_some() {
                    match (season, episode) {
                        (Some(s), Some(e)) => {
                            stremio::episode_row_for(conn, internal_id, s, e)?.map(|(id, _)| id)
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                let episode_id = episode_row.unwrap_or(0);
                let now = now_secs();
                for (addon_id, addon_name) in &playable_addons {
                    let provider_id =
                        stremio::upsert_addon_provider(conn, addon_id, addon_name, now)?;
                    stremio::upsert_addon_offer(
                        conn,
                        internal_id,
                        episode_id,
                        &region,
                        provider_id,
                        addon_id,
                        now,
                    )?;
                }
                Ok(())
            })
            .await?;
        }

        Ok(StremioStreamsResult {
            video_id,
            stremio_type: stremio_type.to_string(),
            streams,
            queried_addons: stream_addons.iter().map(|row| row.id.clone()).collect(),
            catalog_only_addons: catalog_only_names,
        })
    }

    async fn lookup_meta_imdb(
        &self,
        addons: &[StremioAddonRecord],
        stremio_type: &str,
        tmdb_id: Option<&str>,
    ) -> AppResult<Option<String>> {
        let mut meta_addons = Vec::new();
        for addon in addons {
            if client::has_meta_resource(&resources_for(addon)) {
                meta_addons.push(addon.clone());
            }
        }
        if meta_addons.is_empty() {
            return Ok(None);
        }
        let mut candidates = Vec::new();
        if let Some(tmdb) = tmdb_id.map(str::trim).filter(|value| !value.is_empty()) {
            candidates.push(format!("tmdb:{tmdb}"));
        }
        if candidates.is_empty() {
            return Ok(None);
        }
        for addon in meta_addons {
            let Ok(base_url) =
                reqwest::Url::parse(&addon.manifest_url).map(|url| client::addon_base_url(&url))
            else {
                continue;
            };
            for candidate in &candidates {
                if let Ok(body) = self
                    .upstream
                    .fetch_meta(&base_url, stremio_type, candidate, &self.version)
                    .await
                {
                    if let Some(imdb) = client::parse_meta_imdb_id(&body) {
                        return Ok(Some(imdb));
                    }
                }
            }
        }
        Ok(None)
    }

    /// Re-fetch the stored manifest and report whether the addon answers.
    /// A failure returns ok false, never an error, unless the id is unknown.
    pub async fn health(&self, addon_id: String) -> AppResult<StremioAddonHealth> {
        let id = check_addon_id(&addon_id)?;
        let row = self
            .db
            .run(move |conn| stremio::get_addon(conn, &id))
            .await?
            .ok_or_else(|| AppError::not_found("That Stremio addon is not installed."))?;
        let url = client::validate_manifest_url(&row.manifest_url)
            .map_err(|_| AppError::extension_invalid("The stored manifest URL is not usable."))?;
        let started = Instant::now();
        let outcome = self
            .upstream
            .fetch_manifest(url.as_str(), &self.version)
            .await;
        let duration_ms = started.elapsed().as_millis().min(i64::MAX as u128) as i64;
        let checked_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|value| value.as_secs() as i64)
            .unwrap_or_default();
        let (ok, message) = match outcome {
            Ok(_) => (
                true,
                "The addon answered with a valid manifest.".to_string(),
            ),
            Err(error) => (false, error.message.clone()),
        };
        let level = if ok { "info" } else { "error" };
        let logged = message.clone();
        let addon = row.id.clone();
        self.db
            .run(move |conn| stremio::insert_log(conn, &addon, level, &logged))
            .await?;
        Ok(StremioAddonHealth {
            addon_id: row.id,
            ok,
            checked_at,
            duration_ms,
            message,
        })
    }

    /// Validate one handoff URL for an installed addon. The caller opens the
    /// returned URL in the browser. Playable media never passes through here.
    pub async fn open_handoff(
        &self,
        addon_id: String,
        external_url: String,
    ) -> AppResult<StremioOpenResult> {
        let id = check_addon_id(&addon_id)?;
        let row = self
            .db
            .run(move |conn| stremio::get_addon(conn, &id))
            .await?
            .ok_or_else(|| AppError::not_found("That Stremio addon is not installed."))?;
        if !row.enabled {
            return Err(AppError::extension_disabled());
        }
        let url = resolve::validate_handoff_url(&external_url).map_err(|_| {
            AppError::extension_denied("That addon link is not a public https link.")
        })?;
        let display = url.host_str().unwrap_or_default().to_string();
        if display.is_empty() {
            return Err(AppError::extension_invalid("That addon link has no host."));
        }
        Ok(StremioOpenResult {
            url: url.to_string(),
            display_host: display,
        })
    }

    /// Build a playback plan from an addon id and a stream index. The streams
    /// are reloaded for the video id, the index is picked, and the playable
    /// URL is validated again. No URL from the WebView is trusted.
    pub async fn plan(&self, input: StremioPlanInput) -> AppResult<PlaybackPlan> {
        let addon_id = check_addon_id(&input.addon_id)?;
        let (imdb, season_opt, episode_opt) = resolve::parse_video_id(&input.video_id)?;
        let video_id = input.video_id.trim().to_string();
        let index = input.stream_index.unwrap_or(0).clamp(0, 200);
        let start_position = input
            .start_position_sec
            .map(|value| value.clamp(0, 100 * 60 * 60));

        let row = self
            .db
            .run({
                let addon_id = addon_id.clone();
                move |conn| stremio::get_addon(conn, &addon_id)
            })
            .await?
            .ok_or_else(|| AppError::not_found("That Stremio addon is not installed."))?;
        if !row.enabled {
            return Err(AppError::extension_disabled());
        }
        let manifest_url = row.manifest_url.clone();
        let addon_name = row.name.clone();

        let imdb_lookup = imdb.clone();
        let (internal_id, kind, boundary, title, year, runtime_sec, episode_row) = self
            .db
            .run(move |conn| {
                let internal =
                    stremio::title_id_for_imdb(conn, &imdb_lookup)?.ok_or_else(|| {
                        AppError::not_found("That title is not in the local catalogue yet.")
                    })?;
                let kind = stremio::title_kind(conn, internal)?;
                let boundary = stremio::boundary_id_for_title(conn, internal)?;
                let (title, year, runtime_min, _) = stremio::title_meta(conn, internal)?;
                let episode_row = match (season_opt, episode_opt) {
                    (Some(s), Some(e)) => stremio::episode_row_for(conn, internal, s, e)?,
                    _ => None,
                };
                Ok::<_, AppError>((
                    internal,
                    kind,
                    boundary,
                    title,
                    year,
                    runtime_min * 60,
                    episode_row,
                ))
            })
            .await?;
        let stremio_type = resolve::stremio_type_for_title_kind(&kind)?;
        // The stored video id must match the title kind. Films use a bare id.
        // Series use the season and episode shape.
        let expected = resolve::video_id_for(&imdb, stremio_type, season_opt, episode_opt)?;
        if expected != video_id {
            return Err(AppError::validation("That Stremio video id is not valid."));
        }

        let base =
            client::addon_base_url(&reqwest::Url::parse(&manifest_url).map_err(|_| {
                AppError::extension_invalid("The stored manifest URL is not usable.")
            })?);
        let body = self
            .upstream
            .fetch_streams(&base, stremio_type, &video_id, &self.version)
            .await?;
        let mut items = resolve::map_stream_response(&addon_id, &addon_name, &body);
        items.retain(|item| item.playable);
        resolve::sort_streams(&mut items);
        if items.is_empty() {
            return Err(AppError::playback_rejected(
                "That addon has no playable file for this title.",
            ));
        }
        let picked = items
            .get(index as usize)
            .ok_or_else(|| AppError::validation("That addon stream index is not valid."))?;
        let raw_url = picked.url.clone().ok_or_else(|| {
            AppError::playback_rejected("That addon stream has no playable file.")
        })?;
        let (parsed, stream_kind) = resolve::validate_playable_url(&raw_url)?;
        if parsed.to_string().len() > 2048 {
            return Err(AppError::playback_rejected(
                "That addon stream link is too long.",
            ));
        }
        let playback_kind = match stream_kind {
            resolve::StremioStreamKind::Mp4 => PlaybackKind::Mp4,
            resolve::StremioStreamKind::Webm => PlaybackKind::Webm,
            resolve::StremioStreamKind::Hls => PlaybackKind::Hls,
        };
        let manifest_host = reqwest::Url::parse(&manifest_url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_string))
            .unwrap_or_default();
        let source_page = if manifest_host.is_empty() {
            manifest_url.clone()
        } else {
            format!("https://{manifest_host}/")
        };
        let variant_label = {
            let name = picked.name.trim();
            if !name.is_empty() {
                name.chars().take(64).collect::<String>()
            } else {
                format!("{:?}", stream_kind).to_uppercase()
            }
        };
        let variant_id = format!("stremio-{index}");
        let variant = PlaybackVariant {
            id: variant_id.clone(),
            label: variant_label,
            url: parsed.to_string(),
            kind: playback_kind,
            decoder: crate::player::PlaybackDecoder::Web,
            format: None,
            native_session_id: None,
            height: None,
            bitrate: None,
        };
        let subtitles: Vec<PlaybackSubtitle> = picked
            .subtitles
            .iter()
            .filter_map(|subtitle| {
                if resolve::validate_handoff_url(&subtitle.url).is_err() {
                    return None;
                }
                let language = if subtitle.lang.trim().is_empty() {
                    "und".to_string()
                } else {
                    subtitle.lang.trim().to_ascii_lowercase()
                };
                Some(PlaybackSubtitle {
                    id: subtitle.id.clone(),
                    language,
                    label: subtitle.label.clone(),
                    url: subtitle.url.clone(),
                    burn_in: false,
                })
            })
            .take(8)
            .collect();
        let duration_sec = episode_row.map(|(_, secs)| secs).unwrap_or(runtime_sec);
        let resume =
            self.db
                .run(move |conn| {
                    let episode_id = episode_row.map(|(id, _)| id).unwrap_or(0);
                    let stored: Option<(i64, i64, i64)> = conn
                        .query_row(
                            "SELECT position_sec, duration_sec, completed FROM playback_state
                          WHERE title_id = ?1 AND episode_id = ?2",
                            rusqlite::params![internal_id, episode_id],
                            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                        )
                        .optional()?;
                    Ok::<_, AppError>(stored.map(|(position, duration, completed)| {
                        (position, duration, completed == 1)
                    }))
                })
                .await?;
        let resume_position_sec = match start_position {
            Some(value) => {
                let duration = if duration_sec > 0 {
                    duration_sec
                } else {
                    value.max(1)
                };
                if value > 4 && (duration <= 0 || (value as f64) < (duration as f64) * 0.95) {
                    Some(value)
                } else if value == 0 {
                    Some(0)
                } else {
                    None
                }
            }
            None => resume.and_then(|(position, duration, completed)| {
                if completed {
                    return None;
                }
                let total = if duration > 0 { duration } else { duration_sec };
                if position > 4 && (total <= 0 || (position as f64) < (total as f64) * 0.95) {
                    Some(position)
                } else {
                    None
                }
            }),
        };
        let resume_position_sec = resume_position_sec
            .filter(|value| *value >= 0)
            .filter(|value| *value != 0);

        Ok(PlaybackPlan {
            title_id: boundary,
            title,
            year,
            url: parsed.to_string(),
            kind: playback_kind,
            variants: vec![variant],
            default_variant_id: variant_id,
            duration_sec,
            poster: String::new(),
            subtitles,
            headers: Vec::new(),
            license_label: format!("{addon_name} · Addon stream"),
            license_url: String::new(),
            source_page,
            source_name: addon_id,
            play_session_id: None,
            media_source_id: None,
            item_id: Some(video_id),
            server_id: None,
            resume_position_sec,
        })
    }

    /// Save Stremio progress with origin player. Films complete at 90 percent
    /// and episodes at 80 percent. The history row keeps the addon id.
    pub async fn progress(&self, input: StremioProgressInput) -> AppResult<ProgressSummary> {
        let event = input.event.trim().to_string();
        if event != "playing" && event != "progress" && event != "stopped" {
            return Err(AppError::media_playback_rejected(
                "The playback event must be playing, progress or stopped.",
            ));
        }
        let _ = input.paused;
        let title_boundary = input.title_id.trim().to_string();
        if title_boundary.is_empty() || title_boundary.len() > 256 {
            return Err(AppError::validation("That title id is not valid."));
        }
        let addon_id = check_addon_id(&input.addon_id)?;
        let (imdb, season_opt, episode_opt) = resolve::parse_video_id(&input.video_id)?;
        let position = input.position_sec.clamp(0, 100 * 60 * 60);
        let duration = input.duration_sec.clamp(0, 100 * 60 * 60);
        let played_hint =
            duration > 0 && position.saturating_mul(100) >= duration.saturating_mul(90);

        let db = self.db.clone();
        db.run(move |conn| {
            let internal = catalog::resolve_title_id(conn, &title_boundary)?;
            let stored_imdb = stremio::imdb_id_for_title(conn, internal)?;
            if stored_imdb.as_deref() != Some(imdb.as_str()) {
                return Err(AppError::validation(
                    "That video does not belong to this title.",
                ));
            }
            let addon = stremio::get_addon(conn, &addon_id)?
                .ok_or_else(|| AppError::not_found("That Stremio addon is not installed."))?;
            let _ = addon;
            let episode_id = match (season_opt, episode_opt) {
                (Some(s), Some(e)) => stremio::episode_row_for(conn, internal, s, e)?
                    .map(|(id, _)| id)
                    .unwrap_or(0),
                _ => 0,
            };
            // Newest wins. The row is replaced on conflict.
            let completed = if event == "stopped" && played_hint {
                Some(true)
            } else {
                None
            };
            stremio::stremio_progress_set(
                conn, internal, episode_id, position, duration, completed, &addon_id,
            )
        })
        .await
    }

    // -----------------------------------------------------------------------
    // Web surface. Every method takes the Scope resolved from the verified
    // subject and binds the tenant in the same statement as each read or
    // write. The manifest URL and manifest document live only in the
    // encrypted secret store under that tenant; the addon row keeps a digest
    // placeholder, and no upstream URL, token or header reaches a response.
    // A cross-tenant addon id answers exactly like an unknown one.
    // -----------------------------------------------------------------------

    /// Add a user supplied addon for one tenant. The manifest URL is
    /// validated, fetched and rechecked before anything is stored, then the
    /// address and document are written to the tenant secret store first and
    /// rolled back there if the row insert fails.
    pub async fn add_scoped(
        &self,
        scope: Scope,
        manifest_url: String,
    ) -> AppResult<StremioAddonInfo> {
        let url = client::validate_manifest_url(&manifest_url)?;
        let canonical = url.to_string();
        let manifest = self
            .upstream
            .fetch_manifest(url.as_str(), &self.version)
            .await?;
        let placeholder = manifest_placeholder(&canonical);
        let now = now_secs();
        let mut record = record_for(&manifest, &placeholder, now);
        // The document itself stays in the encrypted store beside the URL.
        record.manifest_json = "{}".to_string();
        let addon_id = record.id.clone();
        write_stremio_secrets_scoped(scope, &addon_id, &canonical, &manifest.raw_json).await?;
        let stored = self
            .db
            .run(move |conn| {
                if scoped::stremio_addons_list(conn, scope)?
                    .into_iter()
                    .any(|row| row.manifest_url == placeholder && row.id != record.id)
                {
                    return Err(AppError::validation("That manifest URL is already added."));
                }
                let mut stored = record.clone();
                if let Some(existing) = scoped::stremio_addon_get(conn, scope, &stored.id)? {
                    stored.enabled = existing.enabled;
                    stored.installed_at = existing.installed_at;
                }
                scoped::stremio_addon_upsert(conn, scope, &stored)?;
                scoped::stremio_addon_insert_log(
                    conn,
                    scope,
                    &stored.id,
                    "info",
                    "The addon manifest was added.",
                )?;
                Ok(stored)
            })
            .await;
        let stored = match stored {
            Ok(stored) => stored,
            Err(error) => {
                delete_stremio_secrets_scoped(scope, &addon_id).await;
                return Err(error);
            }
        };
        web_info_for(&stored)
    }

    pub async fn list_scoped(&self, scope: Scope) -> AppResult<Vec<StremioAddonInfo>> {
        let rows = self
            .db
            .run(move |conn| scoped::stremio_addons_list(conn, scope))
            .await?;
        rows.iter().map(web_info_for).collect()
    }

    pub async fn remove_scoped(&self, scope: Scope, addon_id: String) -> AppResult<()> {
        let id = check_addon_id(&addon_id)?;
        let for_remove = id.clone();
        self.db
            .run(move |conn| scoped::stremio_addon_remove(conn, scope, &for_remove))
            .await?;
        delete_stremio_secrets_scoped(scope, &id).await;
        Ok(())
    }

    pub async fn toggle_scoped(
        &self,
        scope: Scope,
        addon_id: String,
        enabled: bool,
    ) -> AppResult<StremioAddonInfo> {
        let id = check_addon_id(&addon_id)?;
        let db = self.db.clone();
        db.run(move |conn| {
            scoped::stremio_addon_set_enabled(conn, scope, &id, enabled)?;
            let row = scoped::stremio_addon_get(conn, scope, &id)?
                .ok_or_else(|| AppError::not_found("That Stremio addon is not installed."))?;
            scoped::stremio_addon_insert_log(
                conn,
                scope,
                &id,
                "info",
                if enabled {
                    "The addon was enabled."
                } else {
                    "The addon was disabled."
                },
            )?;
            web_info_for(&row)
        })
        .await
    }

    /// Resolve streams for a local title across the caller's enabled addons.
    /// Playable and subtitle URLs are registered with the same-origin stream
    /// proxy under the caller's tenant, so no upstream address reaches the
    /// browser. Handoff entries survive only as validated token-free links.
    /// The global desktop offer rows are not written from the web surface:
    /// offers carry no tenant, so another tenant's streams must not become
    /// visible in this caller's title offers.
    pub async fn streams_scoped(
        &self,
        scope: Scope,
        proxy: &PstreamProxy,
        input: StremioStreamsInput,
    ) -> AppResult<StremioStreamsResult> {
        let title_id = input.title_id.trim().to_string();
        if title_id.is_empty() || title_id.len() > 256 {
            return Err(AppError::validation("That title id is not valid."));
        }
        let season = input.season;
        let episode = input.episode;
        let (internal_id, kind, mut imdb_id, tmdb_id) = self
            .db
            .run(move |conn| {
                let internal = catalog::resolve_title_id(conn, &title_id)?;
                let kind = stremio::title_kind(conn, internal)?;
                let imdb = stremio::imdb_id_for_title(conn, internal)?;
                let tmdb = stremio::tmdb_id_for_title(conn, internal)?;
                Ok::<_, AppError>((internal, kind, imdb, tmdb))
            })
            .await?;
        let stremio_type = resolve::stremio_type_for_title_kind(&kind)?;

        let addons: Vec<StremioAddonRecord> = self
            .db
            .run(move |conn| {
                Ok(scoped::stremio_addons_list(conn, scope)?
                    .into_iter()
                    .filter(|row| row.enabled)
                    .collect())
            })
            .await?;

        // The manifest address comes from the tenant secret store, never
        // from the row. An addon whose address is unavailable is skipped
        // with a generic log line and never queried.
        let mut with_bases: Vec<(StremioAddonRecord, String)> = Vec::new();
        for addon in addons {
            match read_manifest_url_scoped(scope, &addon.id).await {
                Ok(manifest_url) => {
                    let base = client::addon_base_url(
                        &reqwest::Url::parse(&manifest_url).map_err(|_| {
                            AppError::extension_invalid("The stored manifest URL is not usable.")
                        })?,
                    );
                    with_bases.push((addon, base));
                }
                Err(_) => {
                    let log_id = addon.id.clone();
                    let _ = self
                        .db
                        .run(move |conn| {
                            scoped::stremio_addon_insert_log(
                                conn,
                                scope,
                                &log_id,
                                "warn",
                                "The stored manifest address is unavailable.",
                            )
                        })
                        .await;
                }
            }
        }

        if imdb_id.is_none() {
            let found = self
                .lookup_meta_imdb_scoped(&with_bases, stremio_type, tmdb_id.as_deref())
                .await?;
            if let Some(imdb) = found {
                let imdb_clone = imdb.clone();
                self.db
                    .run(move |conn| stremio::cache_imdb_id(conn, internal_id, &imdb_clone))
                    .await?;
                imdb_id = Some(imdb);
            }
        }
        let Some(imdb) = imdb_id else {
            return Err(AppError::validation(
                "That title has no IMDb id yet, so no addon stream can be matched.",
            ));
        };
        let video_id = resolve::video_id_for(&imdb, stremio_type, season, episode)?;

        let records: Vec<StremioAddonRecord> =
            with_bases.iter().map(|(row, _)| row.clone()).collect();
        let (stream_pairs, catalog_only_names) = {
            let (stream_records, catalog_only) = split_stream_addons(&records);
            let stream_ids: std::collections::HashSet<String> =
                stream_records.iter().map(|row| row.id.clone()).collect();
            let pairs: Vec<(StremioAddonRecord, String)> = with_bases
                .iter()
                .filter(|(row, _)| stream_ids.contains(&row.id))
                .cloned()
                .collect();
            (pairs, catalog_only)
        };
        if !catalog_only_names.is_empty() {
            let db = self.db.clone();
            let names = catalog_only_names.clone();
            let ids: Vec<String> = records
                .iter()
                .filter(|row| !client::has_stream_resource(&resources_for(row)))
                .map(|row| row.id.clone())
                .collect();
            db.run(move |conn| {
                for (addon_id, name) in ids.iter().zip(names.iter()) {
                    let message = format!("{name} is catalog only, so it never returns streams.");
                    let _ =
                        scoped::stremio_addon_insert_log(conn, scope, addon_id, "info", &message);
                }
                Ok(())
            })
            .await?;
        }
        if stream_pairs.is_empty() {
            return Ok(StremioStreamsResult {
                video_id,
                stremio_type: stremio_type.to_string(),
                streams: Vec::new(),
                queried_addons: Vec::new(),
                catalog_only_addons: catalog_only_names,
            });
        }

        let semaphore = Arc::new(Semaphore::new(MAX_PARALLEL_ADDONS));
        let jobs = stream_pairs.iter().map(|(addon, base)| {
            let upstream = Arc::clone(&self.upstream);
            let version = self.version.clone();
            let permit_source = Arc::clone(&semaphore);
            let base = base.clone();
            let addon_id = addon.id.clone();
            let addon_name = addon.name.clone();
            let stremio_type = stremio_type.to_string();
            let video_id = video_id.clone();
            async move {
                let _permit = permit_source.acquire_owned().await.ok();
                let result = upstream
                    .fetch_streams(&base, &stremio_type, &video_id, &version)
                    .await;
                (addon_id, addon_name, result)
            }
        });
        let gathered = tokio::time::timeout(
            Duration::from_secs(STREAMS_TIMEOUT_SECS),
            futures_util::future::join_all(jobs),
        )
        .await
        .map_err(|_| {
            AppError::new(
                crate::error::ErrorCode::NetworkTimeout,
                "The addons did not answer in time.",
            )
        })?;

        let mut raw_streams = Vec::new();
        let mut failures = Vec::new();
        for (addon_id, addon_name, result) in gathered {
            match result {
                Ok(body) => {
                    raw_streams.extend(resolve::map_stream_response(&addon_id, &addon_name, &body));
                }
                Err(error) => failures.push((addon_id, error.message.clone())),
            }
        }
        resolve::sort_streams(&mut raw_streams);

        if !failures.is_empty() {
            let db = self.db.clone();
            db.run(move |conn| {
                for (addon_id, reason) in &failures {
                    let _ = scoped::stremio_addon_insert_log(conn, scope, addon_id, "warn", reason);
                }
                Ok(())
            })
            .await?;
        }

        // Rewrite every media and subtitle address to the authenticated
        // same-origin proxy route. A handoff link carrying a token parameter
        // is dropped whole rather than returned.
        let mut streams = Vec::new();
        for mut item in raw_streams {
            if item.playable {
                let Some(raw_url) = item.url.clone() else {
                    continue;
                };
                let Ok(path) = register_stream_url(proxy, scope, &item.addon_id, &raw_url).await
                else {
                    continue;
                };
                item.url = Some(path);
                item.subtitles =
                    register_subtitles(proxy, scope, &item.addon_id, &item.subtitles).await;
                streams.push(item);
            } else if let Some(raw_external) = item.external_url.clone() {
                if validate_web_handoff_url(&raw_external).is_err() {
                    continue;
                }
                item.subtitles =
                    register_subtitles(proxy, scope, &item.addon_id, &item.subtitles).await;
                streams.push(item);
            }
        }

        Ok(StremioStreamsResult {
            video_id,
            stremio_type: stremio_type.to_string(),
            streams,
            queried_addons: stream_pairs.iter().map(|(row, _)| row.id.clone()).collect(),
            catalog_only_addons: catalog_only_names,
        })
    }

    async fn lookup_meta_imdb_scoped(
        &self,
        addons: &[(StremioAddonRecord, String)],
        stremio_type: &str,
        tmdb_id: Option<&str>,
    ) -> AppResult<Option<String>> {
        let meta_addons: Vec<(StremioAddonRecord, String)> = addons
            .iter()
            .filter(|(addon, _)| client::has_meta_resource(&resources_for(addon)))
            .cloned()
            .collect();
        if meta_addons.is_empty() {
            return Ok(None);
        }
        let mut candidates = Vec::new();
        if let Some(tmdb) = tmdb_id.map(str::trim).filter(|value| !value.is_empty()) {
            candidates.push(format!("tmdb:{tmdb}"));
        }
        if candidates.is_empty() {
            return Ok(None);
        }
        for (_, base_url) in &meta_addons {
            for candidate in &candidates {
                if let Ok(body) = self
                    .upstream
                    .fetch_meta(base_url, stremio_type, candidate, &self.version)
                    .await
                {
                    if let Some(imdb) = client::parse_meta_imdb_id(&body) {
                        return Ok(Some(imdb));
                    }
                }
            }
        }
        Ok(None)
    }

    /// Re-fetch the stored manifest and report whether the addon answers.
    /// A failure returns ok false, never an error, unless the id is unknown
    /// in the caller's tenant.
    pub async fn health_scoped(
        &self,
        scope: Scope,
        addon_id: String,
    ) -> AppResult<StremioAddonHealth> {
        let id = check_addon_id(&addon_id)?;
        let row = self
            .db
            .run(move |conn| scoped::stremio_addon_get(conn, scope, &id))
            .await?
            .ok_or_else(|| AppError::not_found("That Stremio addon is not installed."))?;
        let stored_url = read_manifest_url_scoped(scope, &row.id)
            .await
            .ok()
            .unwrap_or_default();
        let url = client::validate_manifest_url(&stored_url)
            .map_err(|_| AppError::extension_invalid("The stored manifest URL is not usable."))?;
        let started = Instant::now();
        let outcome = self
            .upstream
            .fetch_manifest(url.as_str(), &self.version)
            .await;
        let duration_ms = started.elapsed().as_millis().min(i64::MAX as u128) as i64;
        let checked_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|value| value.as_secs() as i64)
            .unwrap_or_default();
        let (ok, message) = match outcome {
            Ok(_) => (
                true,
                "The addon answered with a valid manifest.".to_string(),
            ),
            Err(error) => (false, error.message.clone()),
        };
        let level = if ok { "info" } else { "error" };
        let logged = message.clone();
        let addon = row.id.clone();
        self.db
            .run(move |conn| scoped::stremio_addon_insert_log(conn, scope, &addon, level, &logged))
            .await?;
        Ok(StremioAddonHealth {
            addon_id: row.id,
            ok,
            checked_at,
            duration_ms,
            message,
        })
    }

    /// Validate one handoff URL for an installed addon in the caller's
    /// tenant. The returned token-free URL is opened by the frontend in web
    /// mode; the server opens nothing itself.
    pub async fn open_scoped(
        &self,
        scope: Scope,
        addon_id: String,
        external_url: String,
    ) -> AppResult<StremioOpenResult> {
        let id = check_addon_id(&addon_id)?;
        let row = self
            .db
            .run(move |conn| scoped::stremio_addon_get(conn, scope, &id))
            .await?
            .ok_or_else(|| AppError::not_found("That Stremio addon is not installed."))?;
        if !row.enabled {
            return Err(AppError::extension_disabled());
        }
        let url = validate_web_handoff_url(&external_url).map_err(|_| {
            AppError::extension_denied("That addon link is not a public https link.")
        })?;
        let display = url.host_str().unwrap_or_default().to_string();
        if display.is_empty() {
            return Err(AppError::extension_invalid("That addon link has no host."));
        }
        Ok(StremioOpenResult {
            url: url.to_string(),
            display_host: display,
        })
    }

    /// Build a playback plan from an addon id and a stream index for one
    /// tenant. The streams are reloaded in Rust, the playable URL is
    /// validated again, and the plan carries only same-origin proxy URLs:
    /// the upstream address, any signed query and the source page stay on
    /// the server.
    pub async fn plan_scoped(
        &self,
        scope: Scope,
        proxy: &PstreamProxy,
        input: StremioPlanInput,
    ) -> AppResult<PlaybackPlan> {
        let addon_id = check_addon_id(&input.addon_id)?;
        let (imdb, season_opt, episode_opt) = resolve::parse_video_id(&input.video_id)?;
        let video_id = input.video_id.trim().to_string();
        let index = input.stream_index.unwrap_or(0).clamp(0, 200);
        let start_position = input
            .start_position_sec
            .map(|value| value.clamp(0, 100 * 60 * 60));

        let addon_lookup = addon_id.clone();
        let row = self
            .db
            .run(move |conn| scoped::stremio_addon_get(conn, scope, &addon_lookup))
            .await?
            .ok_or_else(|| AppError::not_found("That Stremio addon is not installed."))?;
        if !row.enabled {
            return Err(AppError::extension_disabled());
        }
        let manifest_url = read_manifest_url_scoped(scope, &row.id).await?;
        let addon_name = row.name.clone();

        let imdb_lookup = imdb.clone();
        let (internal_id, kind, boundary, title, year, runtime_sec, episode_row) = self
            .db
            .run(move |conn| {
                let internal =
                    stremio::title_id_for_imdb(conn, &imdb_lookup)?.ok_or_else(|| {
                        AppError::not_found("That title is not in the local catalogue yet.")
                    })?;
                let kind = stremio::title_kind(conn, internal)?;
                let boundary = stremio::boundary_id_for_title(conn, internal)?;
                let (title, year, runtime_min, _) = stremio::title_meta(conn, internal)?;
                let episode_row = match (season_opt, episode_opt) {
                    (Some(s), Some(e)) => stremio::episode_row_for(conn, internal, s, e)?,
                    _ => None,
                };
                Ok::<_, AppError>((
                    internal,
                    kind,
                    boundary,
                    title,
                    year,
                    runtime_min * 60,
                    episode_row,
                ))
            })
            .await?;
        let stremio_type = resolve::stremio_type_for_title_kind(&kind)?;
        let expected = resolve::video_id_for(&imdb, stremio_type, season_opt, episode_opt)?;
        if expected != video_id {
            return Err(AppError::validation("That Stremio video id is not valid."));
        }

        let base =
            client::addon_base_url(&reqwest::Url::parse(&manifest_url).map_err(|_| {
                AppError::extension_invalid("The stored manifest URL is not usable.")
            })?);
        let body = self
            .upstream
            .fetch_streams(&base, stremio_type, &video_id, &self.version)
            .await?;
        let mut items = resolve::map_stream_response(&addon_id, &addon_name, &body);
        items.retain(|item| item.playable);
        resolve::sort_streams(&mut items);
        if items.is_empty() {
            return Err(AppError::playback_rejected(
                "That addon has no playable file for this title.",
            ));
        }
        let picked = items
            .get(index as usize)
            .ok_or_else(|| AppError::validation("That addon stream index is not valid."))?;
        let raw_url = picked.url.clone().ok_or_else(|| {
            AppError::playback_rejected("That addon stream has no playable file.")
        })?;
        let (parsed, stream_kind) = resolve::validate_playable_url(&raw_url)?;
        if parsed.to_string().len() > 2048 {
            return Err(AppError::playback_rejected(
                "That addon stream link is too long.",
            ));
        }
        let playback_kind = match stream_kind {
            resolve::StremioStreamKind::Mp4 => PlaybackKind::Mp4,
            resolve::StremioStreamKind::Webm => PlaybackKind::Webm,
            resolve::StremioStreamKind::Hls => PlaybackKind::Hls,
        };
        let proxied_url = register_stream_url(proxy, scope, &addon_id, parsed.as_str()).await?;
        let variant_label = {
            let name = picked.name.trim();
            if !name.is_empty() {
                name.chars().take(64).collect::<String>()
            } else {
                format!("{:?}", stream_kind).to_uppercase()
            }
        };
        let variant_id = format!("stremio-{index}");
        let variant = PlaybackVariant {
            id: variant_id.clone(),
            label: variant_label,
            url: proxied_url.clone(),
            kind: playback_kind,
            decoder: crate::player::PlaybackDecoder::Web,
            format: None,
            native_session_id: None,
            height: None,
            bitrate: None,
        };
        let mut subtitles: Vec<PlaybackSubtitle> = Vec::new();
        for subtitle in &picked.subtitles {
            if validate_web_handoff_url(&subtitle.url).is_err() {
                continue;
            }
            let Ok(path) = register_stream_url(proxy, scope, &addon_id, &subtitle.url).await else {
                continue;
            };
            let language = if subtitle.lang.trim().is_empty() {
                "und".to_string()
            } else {
                subtitle.lang.trim().to_ascii_lowercase()
            };
            subtitles.push(PlaybackSubtitle {
                id: subtitle.id.clone(),
                language,
                label: subtitle.label.clone(),
                url: path,
                burn_in: false,
            });
            if subtitles.len() >= 8 {
                break;
            }
        }
        let duration_sec = episode_row.map(|(_, secs)| secs).unwrap_or(runtime_sec);
        let tenant_id = scope.tenant_id;
        let resume =
            self.db
                .run(move |conn| {
                    let episode_id = episode_row.map(|(id, _)| id).unwrap_or(0);
                    let stored: Option<(i64, i64, i64)> = conn
                        .query_row(
                            "SELECT position_sec, duration_sec, completed FROM playback_state
                          WHERE tenant_id = ?1 AND title_id = ?2 AND episode_id = ?3",
                            rusqlite::params![tenant_id, internal_id, episode_id],
                            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                        )
                        .optional()?;
                    Ok::<_, AppError>(stored.map(|(position, duration, completed)| {
                        (position, duration, completed == 1)
                    }))
                })
                .await?;
        let resume_position_sec = match start_position {
            Some(value) => {
                let duration = if duration_sec > 0 {
                    duration_sec
                } else {
                    value.max(1)
                };
                if value > 4 && (duration <= 0 || (value as f64) < (duration as f64) * 0.95) {
                    Some(value)
                } else if value == 0 {
                    Some(0)
                } else {
                    None
                }
            }
            None => resume.and_then(|(position, duration, completed)| {
                if completed {
                    return None;
                }
                let total = if duration > 0 { duration } else { duration_sec };
                if position > 4 && (total <= 0 || (position as f64) < (total as f64) * 0.95) {
                    Some(position)
                } else {
                    None
                }
            }),
        };
        let resume_position_sec = resume_position_sec
            .filter(|value| *value >= 0)
            .filter(|value| *value != 0);

        Ok(PlaybackPlan {
            title_id: boundary,
            title,
            year,
            url: proxied_url,
            kind: playback_kind,
            variants: vec![variant],
            default_variant_id: variant_id,
            duration_sec,
            poster: String::new(),
            subtitles,
            headers: Vec::new(),
            license_label: format!("{addon_name} · Addon stream"),
            license_url: String::new(),
            // The desktop plan names the addon host page here. On the web the
            // upstream address never reaches the browser.
            source_page: String::new(),
            source_name: addon_id,
            play_session_id: None,
            media_source_id: None,
            item_id: Some(video_id),
            server_id: None,
            resume_position_sec,
        })
    }

    /// Save Stremio progress for one tenant with origin player. Films
    /// complete at 90 percent and episodes at 80 percent. The history row
    /// keeps the addon id, and every written row binds the caller's tenant.
    pub async fn progress_scoped(
        &self,
        scope: Scope,
        input: StremioProgressInput,
    ) -> AppResult<ProgressSummary> {
        let event = input.event.trim().to_string();
        if event != "playing" && event != "progress" && event != "stopped" {
            return Err(AppError::media_playback_rejected(
                "The playback event must be playing, progress or stopped.",
            ));
        }
        let _ = input.paused;
        let title_boundary = input.title_id.trim().to_string();
        if title_boundary.is_empty() || title_boundary.len() > 256 {
            return Err(AppError::validation("That title id is not valid."));
        }
        let addon_id = check_addon_id(&input.addon_id)?;
        let (imdb, season_opt, episode_opt) = resolve::parse_video_id(&input.video_id)?;
        let position = input.position_sec.clamp(0, 100 * 60 * 60);
        let duration = input.duration_sec.clamp(0, 100 * 60 * 60);
        let played_hint =
            duration > 0 && position.saturating_mul(100) >= duration.saturating_mul(90);

        let db = self.db.clone();
        db.run(move |conn| {
            let internal = catalog::resolve_title_id(conn, &title_boundary)?;
            let stored_imdb = stremio::imdb_id_for_title(conn, internal)?;
            if stored_imdb.as_deref() != Some(imdb.as_str()) {
                return Err(AppError::validation(
                    "That video does not belong to this title.",
                ));
            }
            let addon = scoped::stremio_addon_get(conn, scope, &addon_id)?
                .ok_or_else(|| AppError::not_found("That Stremio addon is not installed."))?;
            let _ = addon;
            let episode_id = match (season_opt, episode_opt) {
                (Some(s), Some(e)) => stremio::episode_row_for(conn, internal, s, e)?
                    .map(|(id, _)| id)
                    .unwrap_or(0),
                _ => 0,
            };
            let completed = if event == "stopped" && played_hint {
                Some(true)
            } else {
                None
            };
            scoped::extension_progress_set(
                conn,
                scope,
                stremio::ProgressWrite {
                    title_id: internal,
                    episode_id,
                    position_sec: position,
                    duration_sec: duration,
                    completed,
                    source_id: &addon_id,
                },
            )
        })
        .await
    }
}

fn check_addon_id(value: &str) -> AppResult<String> {
    let trimmed = value.trim().to_string();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return Err(AppError::validation("That addon id is not valid."));
    }
    Ok(trimmed)
}

fn resources_for(row: &StremioAddonRecord) -> Vec<String> {
    serde_json::from_str(&row.resources_json).unwrap_or_else(|_| Vec::new())
}

fn split_stream_addons(addons: &[StremioAddonRecord]) -> (Vec<StremioAddonRecord>, Vec<String>) {
    let mut stream = Vec::new();
    let mut catalog_only = Vec::new();
    for addon in addons {
        if client::has_stream_resource(&resources_for(addon)) {
            stream.push(addon.clone());
        } else {
            catalog_only.push(addon.name.clone());
        }
    }
    (stream, catalog_only)
}

/// The non-secret placeholder stored in the addon row on the web surface.
/// It keeps the per-tenant manifest URL uniqueness rule (two different
/// addresses never collide, the same address always does) without putting
/// the address itself in SQLite or in any response.
fn manifest_placeholder(canonical_url: &str) -> String {
    let digest = Sha256::digest(canonical_url.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("manifest-sha256:{hex}")
}

/// The web form of one addon row. The manifest address is never returned,
/// so the field the desktop shell fills stays empty here.
fn web_info_for(row: &StremioAddonRecord) -> AppResult<StremioAddonInfo> {
    let resources: Vec<String> = serde_json::from_str(&row.resources_json)
        .map_err(|_| AppError::internal("A stored addon row could not be read."))?;
    let types: Vec<String> = serde_json::from_str(&row.types_json)
        .map_err(|_| AppError::internal("A stored addon row could not be read."))?;
    let prefixes: Vec<String> = serde_json::from_str(&row.prefixes_json)
        .map_err(|_| AppError::internal("A stored addon row could not be read."))?;
    Ok(StremioAddonInfo {
        id: row.id.clone(),
        name: row.name.clone(),
        version: row.version.clone(),
        manifest_url: String::new(),
        resources,
        types,
        prefixes,
        enabled: row.enabled,
        installed_at: row.installed_at,
        updated_at: row.updated_at,
    })
}

async fn read_manifest_url_scoped(scope: Scope, addon_id: &str) -> AppResult<String> {
    let tenant_id = scope.tenant_id;
    let id = addon_id.to_string();
    let stored = tokio::task::spawn_blocking(move || {
        keyring::read_stremio_manifest_url_scoped(tenant_id, &id)
    })
    .await
    .map_err(|_| AppError::keyring_unavailable())??;
    stored
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| AppError::extension_invalid("The stored manifest URL is not usable."))
}

async fn write_stremio_secrets_scoped(
    scope: Scope,
    addon_id: &str,
    manifest_url: &str,
    manifest_json: &str,
) -> AppResult<()> {
    let tenant_id = scope.tenant_id;
    let id = addon_id.to_string();
    let url = manifest_url.to_string();
    let json = manifest_json.to_string();
    tokio::task::spawn_blocking(move || {
        keyring::write_stremio_manifest_url_scoped(tenant_id, &id, &url)?;
        keyring::write_stremio_manifest_json_scoped(tenant_id, &id, &json)
    })
    .await
    .map_err(|_| AppError::keyring_unavailable())??;
    Ok(())
}

async fn delete_stremio_secrets_scoped(scope: Scope, addon_id: &str) {
    let tenant_id = scope.tenant_id;
    let id = addon_id.to_string();
    let _ = tokio::task::spawn_blocking(move || {
        let _ = keyring::delete_stremio_manifest_url_scoped(tenant_id, &id);
        let _ = keyring::delete_stremio_manifest_json_scoped(tenant_id, &id);
    })
    .await;
}

/// True when a URL query or fragment carries a token-shaped parameter name.
/// The scan covers the fragment after '#' as well as the query, because web
/// app links keep their parameters there.
fn url_has_token_param(url: &reqwest::Url) -> bool {
    let mut segments: Vec<&str> = Vec::new();
    if let Some(query) = url.query() {
        segments.push(query);
    }
    if let Some(fragment) = url.fragment() {
        segments.push(fragment.rsplit('?').next().unwrap_or(fragment));
        segments.push(fragment);
    }
    for segment in &segments {
        for (name, value) in url::form_urlencoded::parse(segment.as_bytes()) {
            let name = name.to_ascii_lowercase();
            if matches!(
                name.as_str(),
                "api_key" | "apikey" | "token" | "access_token" | "x-plex-token" | "x-emby-token"
            ) {
                return true;
            }
            // A percent-encoded equals sign (%3D) decodes into the name, so
            // the pair parses with no separator and the name check above
            // misses it. Rebuild the decoded pair and needle-scan that too.
            let reconstructed = format!("{name}={value}").to_ascii_lowercase();
            for needle in [
                "api_key=",
                "apikey=",
                "access_token=",
                "x-plex-token=",
                "x-emby-token=",
                "token=",
            ] {
                if reconstructed.contains(needle) {
                    return true;
                }
            }
        }
        let lowered = segment.to_ascii_lowercase();
        for needle in [
            "api_key=",
            "apikey=",
            "access_token=",
            "x-plex-token=",
            "x-emby-token=",
            "token=",
        ] {
            if lowered.contains(needle) {
                return true;
            }
        }
    }
    false
}

/// A handoff URL the web surface may return or register: the desktop public
/// https policy plus a token-free query and fragment.
fn validate_web_handoff_url(raw: &str) -> AppResult<reqwest::Url> {
    let url = resolve::validate_handoff_url(raw)?;
    if url_has_token_param(&url) {
        return Err(AppError::extension_denied(
            "That addon link is not a public https link.",
        ));
    }
    Ok(url)
}

/// Register one validated media address with the tenant's same-origin stream
/// proxy and return the browser-facing path. The upstream address and any
/// signed query stay in the server-side entry.
async fn register_stream_url(
    proxy: &PstreamProxy,
    scope: Scope,
    addon_id: &str,
    raw_url: &str,
) -> AppResult<String> {
    let url = reqwest::Url::parse(raw_url)
        .map_err(|_| AppError::extension_invalid("That addon link is not valid."))?;
    let owner = ProxyOwner {
        tenant_id: scope.tenant_id,
        extension_id: addon_id.to_string(),
    };
    // Playlist children and same-host redirects may stay on the stream host;
    // every other cross-origin hop fails closed in the forwarding core.
    let origins = url
        .host_str()
        .and_then(|host| HostRule::parse(&format!("https://{host}")))
        .into_iter()
        .collect();
    let id = proxy.register_owned(owner.clone(), url, Vec::new(), origins)?;
    proxy.scoped_url_for(&owner, &id).await
}

async fn register_subtitles(
    proxy: &PstreamProxy,
    scope: Scope,
    addon_id: &str,
    subtitles: &[resolve::StremioSubtitle],
) -> Vec<resolve::StremioSubtitle> {
    let mut out = Vec::new();
    for subtitle in subtitles {
        if validate_web_handoff_url(&subtitle.url).is_err() {
            continue;
        }
        let Ok(path) = register_stream_url(proxy, scope, addon_id, &subtitle.url).await else {
            continue;
        };
        out.push(resolve::StremioSubtitle {
            id: subtitle.id.clone(),
            url: path,
            lang: subtitle.lang.clone(),
            label: subtitle.label.clone(),
        });
    }
    out
}

fn record_for(manifest: &ValidatedManifest, manifest_url: &str, now: i64) -> StremioAddonRecord {
    StremioAddonRecord {
        id: manifest.id.clone(),
        manifest_url: manifest_url.to_string(),
        name: manifest.name.clone(),
        version: manifest.version.clone(),
        manifest_json: manifest.raw_json.clone(),
        resources_json: serde_json::to_string(&manifest.resources)
            .unwrap_or_else(|_| "[]".to_string()),
        types_json: serde_json::to_string(&manifest.types).unwrap_or_else(|_| "[]".to_string()),
        prefixes_json: serde_json::to_string(&manifest.prefixes)
            .unwrap_or_else(|_| "[]".to_string()),
        enabled: true,
        installed_at: now,
        updated_at: now,
    }
}

fn info_for(row: &StremioAddonRecord) -> AppResult<StremioAddonInfo> {
    let resources: Vec<String> = serde_json::from_str(&row.resources_json)
        .map_err(|_| AppError::internal("A stored addon row could not be read."))?;
    let types: Vec<String> = serde_json::from_str(&row.types_json)
        .map_err(|_| AppError::internal("A stored addon row could not be read."))?;
    let prefixes: Vec<String> = serde_json::from_str(&row.prefixes_json)
        .map_err(|_| AppError::internal("A stored addon row could not be read."))?;
    Ok(StremioAddonInfo {
        id: row.id.clone(),
        name: row.name.clone(),
        version: row.version.clone(),
        manifest_url: row.manifest_url.clone(),
        resources,
        types,
        prefixes,
        enabled: row.enabled,
        installed_at: row.installed_at,
        updated_at: row.updated_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addon_row(id: &str, name: &str, resources: &str) -> StremioAddonRecord {
        StremioAddonRecord {
            id: id.to_string(),
            manifest_url: "https://addons.example.com/manifest.json".to_string(),
            name: name.to_string(),
            version: "1.0.0".to_string(),
            manifest_json: "{}".to_string(),
            resources_json: resources.to_string(),
            types_json: "[\"movie\"]".to_string(),
            prefixes_json: "[\"tt\"]".to_string(),
            enabled: true,
            installed_at: 100,
            updated_at: 100,
        }
    }

    #[test]
    fn streams_skips_catalog_only() {
        let addons = vec![
            addon_row(
                "com.example.catalog",
                "Example Catalog",
                "[\"catalog\", \"meta\"]",
            ),
            addon_row("com.example.streams", "Example Streams", "[\"stream\"]"),
        ];
        let (stream, catalog_only) = split_stream_addons(&addons);
        assert_eq!(stream.len(), 1);
        assert_eq!(stream[0].id, "com.example.streams");
        assert_eq!(catalog_only, vec!["Example Catalog".to_string()]);
    }

    use crate::db::scoped;
    use crate::error::ErrorCode;
    use crate::ext::pstream_proxy::PstreamProxy;
    use crate::stremio::mock::MockStremioUpstream;
    use std::sync::{Arc, Once};

    const SECRET: &str = "stremio-service-secret-value";

    static SECRET_STORE: Once = Once::new();

    fn ensure_secret_store() {
        SECRET_STORE.call_once(|| {
            let dir = std::env::temp_dir().join(format!(
                "marquee-stremio-service-tests-{}",
                std::process::id()
            ));
            let _ = std::fs::create_dir_all(&dir);
            keyring::init_secret_store_path(dir.join("marquee-secret-store.json"));
        });
    }

    fn mock_manifest(id: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "name": "Example Streams",
            "version": "1.2.0",
            "resources": ["stream"],
            "types": ["movie", "series"],
            "idPrefixes": ["tt"]
        })
    }

    fn mock_streams() -> serde_json::Value {
        serde_json::json!({
            "streams": [
                {
                    "name": "Sample 1080p",
                    "title": "Playable file",
                    "url": format!("https://cdn.example.com/clip.mp4?token={SECRET}"),
                    "subtitles": [
                        {"id": "en", "url": "https://cdn.example.com/en.vtt", "lang": "en"},
                        {"id": "de", "url": format!("https://cdn.example.com/de.vtt?token={SECRET}"), "lang": "de"}
                    ]
                },
                {
                    "name": "Watch page",
                    "externalUrl": "https://watch.example.com/title/tt0137523"
                },
                {
                    "name": "Token page",
                    "externalUrl": format!("https://watch.example.com/token?access_token={SECRET}")
                }
            ]
        })
    }

    fn service_with_mock(db: Db, mock: MockStremioUpstream) -> StremioService {
        StremioService::new_for_tests(db, "0.1.0", Arc::new(mock))
    }

    fn scopes(db: &Db) -> (Scope, Scope) {
        let alice = db
            .with_conn(|conn| scoped::resolve_or_claim(conn, "alice"))
            .expect("alice scope");
        let bob = db
            .with_conn(|conn| scoped::resolve_or_claim(conn, "bob"))
            .expect("bob scope");
        (alice, bob)
    }

    fn seed_movie(db: &Db) {
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO titles
                    (kind, title, sort_title, year, runtime_min, status,
                     metadata_json, fetched_at, updated_at)
                  VALUES ('movie', 'Fight Club', 'fight club', 1999, 139,
                          'Released', '{}', 100, 100)",
                [],
            )?;
            let id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO external_ids
                    (title_id, source, external_id, kind, is_primary, confidence,
                     season_offset, episode_offset, updated_at)
                  VALUES (?1, 'tmdb', '550', 'movie', 1, 1.0, 0, 0, 100)",
                [id],
            )?;
            conn.execute(
                "INSERT INTO external_ids
                    (title_id, source, external_id, kind, is_primary, confidence,
                     season_offset, episode_offset, updated_at)
                  VALUES (?1, 'imdb', 'tt0137523', 'movie', 1, 1.0, 0, 0, 100)",
                [id],
            )?;
            Ok(())
        })
        .expect("seed movie");
    }

    #[tokio::test]
    async fn scoped_add_stores_the_address_only_in_the_secret_store() {
        ensure_secret_store();
        let db = Db::open_in_memory().expect("db opens");
        let (alice, bob) = scopes(&db);
        let service = service_with_mock(
            db.clone(),
            MockStremioUpstream::new(mock_manifest("com.example.scoped-add"), mock_streams()),
        );

        let info = service
            .add_scoped(
                alice,
                format!("https://addons.example.com/{SECRET}/manifest.json"),
            )
            .await
            .expect("add");
        assert_eq!(info.id, "com.example.scoped-add");
        assert_eq!(info.manifest_url, "", "the web info carries no address");
        let wire = serde_json::to_string(&info).expect("wire");
        assert!(!wire.contains(SECRET), "{wire}");
        assert!(!wire.contains("addons.example.com"), "{wire}");

        // The row keeps only a digest placeholder; the address itself lives
        // in the tenant secret store and nowhere else.
        let row = db
            .with_conn(|conn| scoped::stremio_addon_get(conn, alice, "com.example.scoped-add"))
            .expect("row")
            .expect("row present");
        assert!(
            row.manifest_url.starts_with("manifest-sha256:"),
            "{}",
            row.manifest_url
        );
        assert!(!row.manifest_url.contains(SECRET));
        assert_eq!(
            keyring::read_stremio_manifest_url_scoped(alice.tenant_id, "com.example.scoped-add")
                .expect("secret read"),
            Some(format!("https://addons.example.com/{SECRET}/manifest.json"))
        );
        assert_eq!(
            keyring::read_stremio_manifest_url_scoped(bob.tenant_id, "com.example.scoped-add")
                .expect("secret read"),
            None,
            "another tenant never reads the address"
        );

        // Bob lists nothing, and the same addon id answers not found for him.
        assert!(service.list_scoped(bob).await.expect("bob list").is_empty());
        assert_eq!(
            service
                .toggle_scoped(bob, "com.example.scoped-add".to_string(), false)
                .await
                .expect_err("cross tenant toggle")
                .code,
            ErrorCode::NotFound
        );
        assert_eq!(
            service
                .health_scoped(bob, "com.example.scoped-add".to_string())
                .await
                .expect_err("cross tenant health")
                .code,
            ErrorCode::NotFound
        );

        // Alice toggles, checks health, and removes; the secret goes with it.
        let toggled = service
            .toggle_scoped(alice, "com.example.scoped-add".to_string(), false)
            .await
            .expect("toggle off");
        assert!(!toggled.enabled);
        let health = service
            .health_scoped(alice, "com.example.scoped-add".to_string())
            .await
            .expect("health");
        assert!(health.ok, "{}", health.message);
        service
            .remove_scoped(alice, "com.example.scoped-add".to_string())
            .await
            .expect("remove");
        assert!(service.list_scoped(alice).await.expect("list").is_empty());
        assert_eq!(
            keyring::read_stremio_manifest_url_scoped(alice.tenant_id, "com.example.scoped-add")
                .expect("secret read"),
            None
        );
    }

    #[tokio::test]
    async fn scoped_open_refuses_token_links_and_cross_tenant_ids() {
        ensure_secret_store();
        let db = Db::open_in_memory().expect("db opens");
        let (alice, bob) = scopes(&db);
        let service = service_with_mock(
            db.clone(),
            MockStremioUpstream::new(mock_manifest("com.example.scoped-open"), mock_streams()),
        );
        service
            .add_scoped(
                alice,
                "https://addons.example.com/manifest.json".to_string(),
            )
            .await
            .expect("add");

        let opened = service
            .open_scoped(
                alice,
                "com.example.scoped-open".to_string(),
                "https://watch.example.com/title/tt0137523".to_string(),
            )
            .await
            .expect("open");
        assert_eq!(opened.url, "https://watch.example.com/title/tt0137523");
        assert_eq!(opened.display_host, "watch.example.com");

        let refused = service
            .open_scoped(
                alice,
                "com.example.scoped-open".to_string(),
                format!("https://watch.example.com/title?access_token={SECRET}"),
            )
            .await
            .expect_err("token link refused");
        assert_eq!(refused.code, ErrorCode::ExtensionDenied);
        assert!(!refused.message.contains(SECRET));

        // The same token hidden behind a percent-encoded equals sign
        // (%3D) parses as one pair with no separator, so the decoded-pair
        // scan has to catch it as well.
        let encoded_refused = service
            .open_scoped(
                alice,
                "com.example.scoped-open".to_string(),
                format!("https://watch.example.com/title?access_token%3D{SECRET}"),
            )
            .await
            .expect_err("encoded token link refused");
        assert_eq!(encoded_refused.code, ErrorCode::ExtensionDenied);
        assert!(!encoded_refused.message.contains(SECRET));

        assert_eq!(
            service
                .open_scoped(
                    bob,
                    "com.example.scoped-open".to_string(),
                    "https://watch.example.com/title/tt0137523".to_string(),
                )
                .await
                .expect_err("cross tenant open")
                .code,
            ErrorCode::NotFound
        );

        service
            .toggle_scoped(alice, "com.example.scoped-open".to_string(), false)
            .await
            .expect("disable");
        assert_eq!(
            service
                .open_scoped(
                    alice,
                    "com.example.scoped-open".to_string(),
                    "https://watch.example.com/title/tt0137523".to_string(),
                )
                .await
                .expect_err("disabled open")
                .code,
            ErrorCode::ExtensionDisabled
        );
    }

    #[tokio::test]
    async fn scoped_streams_and_plan_carry_only_same_origin_urls() {
        ensure_secret_store();
        let db = Db::open_in_memory().expect("db opens");
        seed_movie(&db);
        let (alice, bob) = scopes(&db);
        let service = service_with_mock(
            db.clone(),
            MockStremioUpstream::new(mock_manifest("com.example.scoped-streams"), mock_streams()),
        );
        service
            .add_scoped(
                alice,
                "https://addons.example.com/manifest.json".to_string(),
            )
            .await
            .expect("add");
        let proxy = PstreamProxy::without_loopback_listener();

        let result = service
            .streams_scoped(
                alice,
                &proxy,
                StremioStreamsInput {
                    title_id: "tmdb:movie:550".to_string(),
                    season: None,
                    episode: None,
                },
            )
            .await
            .expect("streams");
        let wire = serde_json::to_string(&result).expect("wire");
        assert!(!wire.contains(SECRET), "{wire}");
        assert!(!wire.contains("cdn.example.com"), "{wire}");
        let playable: Vec<_> = result.streams.iter().filter(|item| item.playable).collect();
        assert_eq!(playable.len(), 1);
        let url = playable[0].url.as_deref().expect("playable url");
        assert!(url.starts_with("/extension-stream/"), "{url}");
        assert_eq!(
            playable[0].subtitles.len(),
            1,
            "the token subtitle is dropped"
        );
        assert!(playable[0].subtitles[0]
            .url
            .starts_with("/extension-stream/"));
        // The token-bearing handoff is dropped whole; the clean one stays.
        assert_eq!(result.streams.len(), 2);
        assert!(result
            .streams
            .iter()
            .any(|item| item.external_url.as_deref()
                == Some("https://watch.example.com/title/tt0137523")));

        // Bob has no addons: no queried addon and no streams leak to him.
        let bob_result = service
            .streams_scoped(
                bob,
                &proxy,
                StremioStreamsInput {
                    title_id: "tmdb:movie:550".to_string(),
                    season: None,
                    episode: None,
                },
            )
            .await
            .expect("bob streams");
        assert!(bob_result.streams.is_empty());
        assert!(bob_result.queried_addons.is_empty());

        let plan = service
            .plan_scoped(
                alice,
                &proxy,
                StremioPlanInput {
                    addon_id: "com.example.scoped-streams".to_string(),
                    video_id: "tt0137523".to_string(),
                    stream_index: Some(0),
                    start_position_sec: None,
                },
            )
            .await
            .expect("plan");
        assert!(plan.url.starts_with("/extension-stream/"), "{}", plan.url);
        assert_eq!(plan.variants.len(), 1);
        assert!(plan.variants[0].url.starts_with("/extension-stream/"));
        assert_eq!(plan.source_page, "");
        assert!(plan.headers.is_empty());
        assert_eq!(plan.subtitles.len(), 1);
        assert!(plan.subtitles[0].url.starts_with("/extension-stream/"));
        let wire = serde_json::to_string(&plan).expect("plan wire");
        assert!(!wire.contains(SECRET), "{wire}");
        assert!(!wire.contains("cdn.example.com"), "{wire}");
        assert!(!wire.contains("addons.example.com"), "{wire}");

        assert_eq!(
            service
                .plan_scoped(
                    bob,
                    &proxy,
                    StremioPlanInput {
                        addon_id: "com.example.scoped-streams".to_string(),
                        video_id: "tt0137523".to_string(),
                        stream_index: Some(0),
                        start_position_sec: None,
                    },
                )
                .await
                .expect_err("cross tenant plan")
                .code,
            ErrorCode::NotFound
        );
    }

    #[tokio::test]
    async fn scoped_progress_writes_only_the_callers_tenant() {
        ensure_secret_store();
        let db = Db::open_in_memory().expect("db opens");
        seed_movie(&db);
        let (alice, bob) = scopes(&db);
        let service = service_with_mock(
            db.clone(),
            MockStremioUpstream::new(mock_manifest("com.example.scoped-progress"), mock_streams()),
        );
        service
            .add_scoped(
                alice,
                "https://addons.example.com/manifest.json".to_string(),
            )
            .await
            .expect("add");

        let input = |addon: &str| StremioProgressInput {
            title_id: "tmdb:movie:550".to_string(),
            video_id: "tt0137523".to_string(),
            addon_id: addon.to_string(),
            event: "progress".to_string(),
            position_sec: 90,
            duration_sec: 100,
            paused: false,
        };
        let summary = service
            .progress_scoped(alice, input("com.example.scoped-progress"))
            .await
            .expect("progress");
        assert_eq!(summary.percent, 90);

        assert_eq!(
            service
                .progress_scoped(bob, input("com.example.scoped-progress"))
                .await
                .expect_err("cross tenant progress")
                .code,
            ErrorCode::NotFound
        );

        // Bob's own progress write for the same title stays his alone.
        service
            .add_scoped(bob, "https://addons.example.com/manifest.json".to_string())
            .await
            .expect("bob add");
        let bob_summary = service
            .progress_scoped(
                bob,
                StremioProgressInput {
                    position_sec: 10,
                    ..input("com.example.scoped-progress")
                },
            )
            .await
            .expect("bob progress");
        assert_eq!(bob_summary.percent, 10);
        let alice_rows: i64 = db
            .with_conn(|conn| {
                Ok(conn.query_row(
                    "SELECT position_sec FROM playback_state WHERE tenant_id = ?1 AND episode_id = 0",
                    [alice.tenant_id],
                    |row| row.get(0),
                )?)
            })
            .expect("alice row");
        assert_eq!(alice_rows, 90, "bob progress must not move alice progress");
    }

    #[tokio::test]
    async fn scoped_health_reports_a_manifest_failure_without_an_error() {
        ensure_secret_store();
        let db = Db::open_in_memory().expect("db opens");
        let (alice, _) = scopes(&db);
        let service = service_with_mock(
            db.clone(),
            MockStremioUpstream::new(
                mock_manifest("com.example.scoped-health-fail"),
                mock_streams(),
            )
            .with_manifest_failure(),
        );
        // Seed the row and secret directly: add itself needs the manifest
        // answer this mock refuses, and health must report ok false.
        let record = StremioAddonRecord {
            id: "com.example.scoped-health-fail".to_string(),
            manifest_url: manifest_placeholder("https://addons.example.com/manifest.json"),
            name: "Example Streams".to_string(),
            version: "1.2.0".to_string(),
            manifest_json: "{}".to_string(),
            resources_json: "[\"stream\"]".to_string(),
            types_json: "[\"movie\"]".to_string(),
            prefixes_json: "[\"tt\"]".to_string(),
            enabled: true,
            installed_at: 100,
            updated_at: 100,
        };
        db.with_conn(|conn| scoped::stremio_addon_upsert(conn, alice, &record))
            .expect("seed row");
        write_stremio_secrets_scoped(
            alice,
            &record.id,
            "https://addons.example.com/manifest.json",
            "{}",
        )
        .await
        .expect("seed secret");

        let health = service
            .health_scoped(alice, "com.example.scoped-health-fail".to_string())
            .await
            .expect("health answers ok false, not an error");
        assert!(!health.ok);
        assert!(!health.message.contains("addons.example.com"));
    }

    #[tokio::test]
    async fn scoped_streams_fill_a_missing_imdb_through_a_meta_addon() {
        ensure_secret_store();
        let db = Db::open_in_memory().expect("db opens");
        // A movie with a TMDB id but no IMDb id yet.
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO titles
                    (kind, title, sort_title, year, runtime_min, status,
                     metadata_json, fetched_at, updated_at)
                  VALUES ('movie', 'Iron Man', 'iron man', 2008, 126,
                          'Released', '{}', 100, 100)",
                [],
            )?;
            let id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO external_ids
                    (title_id, source, external_id, kind, is_primary, confidence,
                     season_offset, episode_offset, updated_at)
                  VALUES (?1, 'tmdb', '1726', 'movie', 1, 1.0, 0, 0, 100)",
                [id],
            )?;
            Ok(())
        })
        .expect("seed movie without imdb");
        let (alice, _) = scopes(&db);
        let manifest = serde_json::json!({
            "id": "com.example.scoped-meta",
            "name": "Meta And Streams",
            "version": "1.0.0",
            "resources": ["meta", "stream"],
            "types": ["movie"],
            "idPrefixes": ["tt"]
        });
        let mock = MockStremioUpstream::new(manifest, mock_streams())
            .with_meta(serde_json::json!({ "meta": { "id": "tt0371746" } }));
        let probe = mock.clone();
        let service = service_with_mock(db.clone(), mock);
        service
            .add_scoped(
                alice,
                "https://addons.example.com/manifest.json".to_string(),
            )
            .await
            .expect("add");
        let proxy = PstreamProxy::without_loopback_listener();
        let result = service
            .streams_scoped(
                alice,
                &proxy,
                StremioStreamsInput {
                    title_id: "tmdb:movie:1726".to_string(),
                    season: None,
                    episode: None,
                },
            )
            .await
            .expect("streams through meta lookup");
        assert_eq!(result.video_id, "tt0371746");
        assert!(probe.calls().iter().any(|call| call == "meta"));
        // The found IMDb id is cached for the next call.
        let cached = db
            .with_conn(|conn| {
                let internal = catalog::resolve_title_id(conn, "tmdb:movie:1726")?;
                stremio::imdb_id_for_title(conn, internal)
            })
            .expect("cached lookup");
        assert_eq!(cached.as_deref(), Some("tt0371746"));
    }
}
