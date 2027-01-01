use std::fmt;

use crate::security::keyring::{KeyKind, TmdbKeySource, TmdbKeys};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::db::media::MediaServerRecord;
use crate::player::{PlaybackDecoder, PlaybackFormatHint};
use crate::security::keyring::media_server_token_present;

pub const MOVIE_COMPLETION: i64 = 90;
pub const EPISODE_COMPLETION: i64 = 80;

pub fn media_kind_for_api(db_kind: &str) -> &'static str {
    match db_kind {
        "movie" => "film",
        "series" => "series",
        "anime" => "anime",
        _ => "film",
    }
}

pub fn title_boundary_id(tmdb_kind: &str, tmdb_id: i64) -> String {
    format!("tmdb:{tmdb_kind}:{tmdb_id}")
}

/// Parse `tmdb:movie:123` or `tmdb:tv:123`. Plain numeric ids resolve through
/// the external ids table because movie and TV ids can overlap.
pub fn parse_title_boundary_id(value: &str) -> Option<(String, String)> {
    let mut parts = value.split(':');
    let source = parts.next()?;
    let kind = parts.next()?;
    let id = parts.next()?;
    if source != "tmdb" || parts.next().is_some() || id.is_empty() {
        return None;
    }
    if kind != "movie" && kind != "tv" {
        return None;
    }
    if !id.chars().all(|character| character.is_ascii_digit()) {
        return None;
    }
    Some((kind.to_string(), id.to_string()))
}

pub fn media_item_boundary_id(server_kind: &str, server_id: &str, item_id: &str) -> String {
    format!("{server_kind}:{server_id}:{item_id}")
}

/// Accept a raw media item id or a boundary id for this server and kind.
pub fn parse_media_item_id_for<'a>(server_kind: &str, server_id: &str, value: &'a str) -> &'a str {
    let prefix = format!("{server_kind}:{server_id}:");
    value.strip_prefix(&prefix).unwrap_or(value)
}

/// Accept a raw Jellyfin item id or a boundary id for this server.
pub fn parse_media_item_id<'a>(server_id: &str, value: &'a str) -> &'a str {
    parse_media_item_id_for("jellyfin", server_id, value)
}

pub fn episode_boundary_id(id: i64) -> String {
    format!("episode:{id}")
}

pub fn parse_episode_boundary_id(value: &str) -> Option<i64> {
    let id = value.strip_prefix("episode:").unwrap_or(value);
    id.parse::<i64>().ok().filter(|value| *value > 0)
}

pub fn is_complete(position_sec: i64, duration_sec: i64, threshold_percent: i64) -> bool {
    if duration_sec <= 0 || position_sec <= 0 {
        return false;
    }
    position_sec.saturating_mul(100) >= duration_sec.saturating_mul(threshold_percent)
}

pub fn completion_threshold(kind: &str, episode_id: Option<i64>) -> i64 {
    let is_episode = episode_id.is_some_and(|id| id > 0) || kind != "movie";
    if is_episode {
        EPISODE_COMPLETION
    } else {
        MOVIE_COMPLETION
    }
}

pub fn percent(position_sec: i64, duration_sec: i64) -> i64 {
    if duration_sec <= 0 {
        return 0;
    }
    (position_sec.clamp(0, duration_sec) * 100 / duration_sec).clamp(0, 100)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecommendationRef {
    pub tmdb_id: i64,
    pub tmdb_kind: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TitleMetadata {
    pub genres: Vec<String>,
    pub networks: Vec<String>,
    pub creators: Vec<String>,
    pub cast: Vec<String>,
    pub credits: Vec<CreditDto>,
    pub videos: Vec<VideoDto>,
    pub recommendations: Vec<RecommendationRef>,
    pub season_count: Option<i64>,
    pub episode_count: Option<i64>,
    pub avg_episode_min: Option<i64>,
    pub accent: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AvailabilityDto {
    pub provider_id: String,
    #[serde(rename = "type")]
    pub availability_type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProgressSummary {
    pub episode_id: Option<String>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub position_sec: i64,
    pub duration_sec: i64,
    pub percent: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TitleSummary {
    pub id: String,
    pub tmdb_id: i64,
    pub kind: String,
    pub title: String,
    pub year: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_year: Option<i64>,
    pub certification: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_min: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub season_count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode_count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avg_episode_min: Option<i64>,
    pub status: String,
    pub network: String,
    pub creators: Vec<String>,
    pub cast: Vec<String>,
    pub genres: Vec<String>,
    pub synopsis: String,
    pub score: f64,
    pub votes: i64,
    pub poster_path: String,
    pub backdrop_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logo_path: Option<String>,
    pub accent: String,
    pub providers: Vec<String>,
    pub availability: Vec<AvailabilityDto>,
    pub in_library: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<ProgressSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderDto {
    pub id: String,
    pub tmdb_provider_id: Option<i64>,
    pub name: String,
    pub slug: String,
    pub logo_path: Option<String>,
    pub display_priority: i64,
    pub kind: String,
    pub local: bool,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PriceDto {
    pub amount_cents: i64,
    pub currency: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OfferDto {
    pub id: String,
    pub region: String,
    pub provider: ProviderDto,
    pub monetization: String,
    pub quality: Option<String>,
    pub price: Option<PriceDto>,
    pub deep_link: Option<String>,
    pub source: String,
    pub confidence: f64,
    pub observed_at: i64,
    pub expires_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OfferOpenResult {
    pub url: String,
    pub display_host: String,
    pub provider: String,
    pub provider_name: String,
    pub kind: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeasonSummaryDto {
    pub season_number: i64,
    pub name: String,
    pub overview: String,
    pub poster_path: Option<String>,
    pub air_date: Option<String>,
    pub episode_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EpisodeDto {
    pub id: String,
    pub title_id: String,
    pub season: i64,
    pub number: i64,
    pub name: String,
    pub overview: String,
    pub still_path: Option<String>,
    pub air_date: Option<String>,
    pub runtime_min: Option<i64>,
    pub special: bool,
    pub watched: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<ProgressSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeasonDetailDto {
    pub title_id: String,
    pub season_number: i64,
    pub name: String,
    pub overview: String,
    pub poster_path: Option<String>,
    pub air_date: Option<String>,
    pub episodes: Vec<EpisodeDto>,
    pub stale: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalIdDto {
    pub source: String,
    pub id: String,
    pub primary: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreditDto {
    pub id: String,
    pub name: String,
    pub role: String,
    pub character: Option<String>,
    pub profile_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoDto {
    pub id: String,
    pub name: String,
    pub key: String,
    pub site: String,
    #[serde(rename = "type")]
    pub video_type: String,
    pub official: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NextUpDto {
    pub episode_id: String,
    pub season: i64,
    pub episode: i64,
    pub name: String,
    pub still_path: Option<String>,
    pub air_date: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryEntryDto {
    pub title_id: String,
    pub status: String,
    pub rating: Option<f64>,
    pub favorite: bool,
    pub notes: Option<String>,
    pub added_at: i64,
    pub updated_at: i64,
    pub last_activity_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<TitleSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<ProgressSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EpisodeRefDto {
    pub id: String,
    pub season: i64,
    pub number: i64,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryEntryDto {
    pub id: String,
    pub title_id: String,
    pub episode_id: Option<String>,
    pub title: TitleSummary,
    pub episode: Option<EpisodeRefDto>,
    pub watched_at: i64,
    pub position_sec: i64,
    pub duration_sec: i64,
    pub completed: bool,
    pub origin: String,
    /// Display name when a history row names an installed extension package.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_label: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TitleDetail {
    #[serde(flatten)]
    pub title: TitleSummary,
    pub original_title: Option<String>,
    pub tagline: Option<String>,
    pub seasons: Vec<SeasonSummaryDto>,
    pub credits: Vec<CreditDto>,
    pub videos: Vec<VideoDto>,
    pub external_ids: Vec<ExternalIdDto>,
    pub offers: Vec<OfferDto>,
    pub recommendations: Vec<TitleSummary>,
    pub library: Option<LibraryEntryDto>,
    pub next_up: Option<NextUpDto>,
    pub stale: bool,
    pub last_checked_at: Option<i64>,
    pub demo: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Section {
    pub id: String,
    pub title: String,
    pub kind: String,
    pub items: Vec<TitleSummary>,
    pub stale: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HomePayload {
    pub sections: Vec<Section>,
    pub region: String,
    pub generated_at: i64,
    pub stale: bool,
    pub demo: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchPage {
    pub query: String,
    pub page: i64,
    pub total_pages: i64,
    pub total_results: i64,
    pub items: Vec<TitleSummary>,
    pub local_only: bool,
    pub stale: bool,
    pub demo: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BrowseInput {
    pub kind: String,
    pub region: Option<String>,
    pub language: Option<String>,
    pub service: Option<String>,
    pub genre: Option<i64>,
    pub year: Option<i64>,
    pub sort: Option<String>,
    pub page: Option<i64>,
    pub per_page: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowsePage {
    pub items: Vec<TitleSummary>,
    pub page: i64,
    pub total_pages: i64,
    pub total_results: i64,
    pub has_next: bool,
    pub per_page: i64,
    pub kind: String,
    pub region: String,
    pub source: String,
    pub stale: bool,
    pub demo: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ContinueListInput {
    pub include_completed: Option<bool>,
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContinueEntryDto {
    pub title: TitleSummary,
    pub progress: Option<ProgressSummary>,
    pub next_episode: Option<NextUpDto>,
    pub total_episodes: i64,
    pub last_source: String,
    /// Display name when the last source names an installed extension package.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_label: Option<String>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CalendarInput {
    pub from: Option<String>,
    pub to: Option<String>,
    pub days: Option<i64>,
    pub timezone_offset_minutes: Option<i64>,
    pub region: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalendarEntryDto {
    pub id: String,
    pub title: TitleSummary,
    pub season: i64,
    pub episode: i64,
    pub name: String,
    pub overview: String,
    pub still_path: Option<String>,
    pub air_date: String,
    pub airs_at: i64,
    pub kind: String,
    pub beyond_window: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalendarPayload {
    pub entries: Vec<CalendarEntryDto>,
    pub window_start: i64,
    pub window_end: i64,
    pub from_date: String,
    pub to_date: String,
    pub region: String,
    pub timezone_offset: i64,
    pub source: String,
    pub stale: bool,
    pub demo: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceState {
    pub tmdb_enabled: bool,
    pub subscribed_providers: Vec<String>,
    pub local_servers: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Bootstrap {
    pub app_version: String,
    pub schema_version: i64,
    pub demo_mode: bool,
    pub region: String,
    pub language: String,
    pub theme: String,
    pub onboarding_complete: bool,
    pub settings: crate::db::settings::AppSettings,
    pub is_owner: bool,
    pub tmdb_key: TmdbKeyStatus,
    pub providers: Vec<ProviderDto>,
    pub sources: SourceState,
    pub media_servers: Vec<MediaServerSummary>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TmdbKeyStatus {
    pub source: Option<TmdbKeySource>,
    pub kind: Option<KeyKind>,
    pub own_saved: bool,
    pub server_saved: bool,
}

impl From<TmdbKeys> for TmdbKeyStatus {
    fn from(keys: TmdbKeys) -> Self {
        let in_use = keys.in_use.as_ref();
        Self {
            source: in_use.map(|(source, _)| *source),
            kind: in_use.map(|(_, credential)| credential.kind()),
            own_saved: keys.own_saved,
            server_saved: keys.server_saved,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TmdbTestResult {
    pub ok: bool,
    pub key_kind: String,
    pub message: String,
    pub checked_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryClearResult {
    pub cleared: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaServerSummary {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub base_url: String,
    pub user_id: String,
    pub user_name: Option<String>,
    pub version: Option<String>,
    pub movie_libraries: Option<i64>,
    pub show_libraries: Option<i64>,
    pub created_at: i64,
    pub last_seen_at: Option<i64>,
    pub token_present: bool,
}

/// Build the page-facing summary from a stored row. `token_present` is passed in
/// so a caller that just wrote the token can report it without another keyring
/// lookup, and a test store can exercise the same path offline.
pub fn media_server_summary(row: &MediaServerRecord, token_present: bool) -> MediaServerSummary {
    MediaServerSummary {
        id: row.id.clone(),
        kind: row.kind.clone(),
        name: row.name.clone(),
        base_url: row.base_url.clone(),
        user_id: row.user_id.clone(),
        user_name: row.user_name.clone(),
        version: row.server_version.clone(),
        movie_libraries: row.movie_libraries,
        show_libraries: row.show_libraries,
        created_at: row.created_at,
        last_seen_at: row.last_seen_at,
        token_present,
    }
}

pub fn summary_from_row(row: MediaServerRecord) -> MediaServerSummary {
    let token_present = media_server_token_present(&row.kind, &row.id);
    media_server_summary(&row, token_present)
}

static SERVER_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn new_media_server_id(kind: &str, base_url: &str, user_id: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or_default();
    let seq = SERVER_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in format!("{kind}|{base_url}|{user_id}|{nanos}|{seq}").bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let prefix = if kind == "plex" { "px" } else { "jf" };
    format!("{prefix}_{hash:016x}")
}

pub fn media_server_display_name(
    requested: Option<&str>,
    server_name: &str,
    fallback: &str,
) -> String {
    let name = requested
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| server_name.trim().to_string());
    if name.is_empty() {
        fallback.to_string()
    } else {
        name
    }
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MediaServerAddInput {
    pub base_url: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub allow_private_network: bool,
}

impl fmt::Debug for MediaServerAddInput {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MediaServerAddInput")
            .field("base_url", &self.base_url)
            .field("kind", &self.kind)
            .field("username", &self.username)
            .field("password", &"[redacted]")
            .field("token", &"[redacted]")
            .field("name", &self.name)
            .field("allow_private_network", &self.allow_private_network)
            .finish()
    }
}

/// The page sends a user typed address and its private-network grant. The
/// Quick Connect secret, code and token are all Rust-side until approval.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct JellyfinQuickConnectStartInput {
    pub base_url: String,
    #[serde(default)]
    pub allow_private_network: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JellyfinQuickConnectStart {
    pub handle: String,
    pub code: String,
    pub approve_url: String,
    pub server_name: String,
    pub version: String,
}

impl fmt::Debug for JellyfinQuickConnectStart {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("JellyfinQuickConnectStart")
            .field("handle", &"[redacted]")
            .field("code", &self.code)
            .field("server_name", &self.server_name)
            .field("version", &self.version)
            .finish()
    }
}

/// A fast poll returns one typed outcome. `Expired` is a normal outcome so the
/// page can show the expiry copy; an unknown, canceled or reused handle is a
/// typed `NOT_FOUND` error instead.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum JellyfinQuickConnectPoll {
    Waiting,
    Approved { server: Box<MediaServerSummary> },
    Expired,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct MediaServerBrowseInput {
    pub server_id: String,
    pub parent_id: Option<String>,
    pub query: Option<String>,
    pub page: Option<i64>,
    pub per_page: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaServerHealth {
    pub server_id: String,
    pub kind: String,
    pub ok: bool,
    pub server_name: String,
    pub version: String,
    pub user_name: String,
    pub movie_libraries: Option<i64>,
    pub show_libraries: Option<i64>,
    pub checked_at: i64,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaItemDto {
    pub id: String,
    pub server_id: String,
    pub item_id: String,
    pub kind: String,
    pub title: String,
    pub year: Option<i64>,
    pub overview: Option<String>,
    pub poster_url: Option<String>,
    pub backdrop_url: Option<String>,
    pub runtime_sec: Option<i64>,
    pub parent_id: Option<String>,
    pub series_id: Option<String>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub played_percent: Option<f64>,
    /// Plex library section type ("movie" or "show") on a view item.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub library_type: Option<String>,
    pub last_synced_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaItemPage {
    pub server_id: String,
    pub parent_id: Option<String>,
    pub parent: Option<MediaItemDto>,
    pub items: Vec<MediaItemDto>,
    pub page: i64,
    pub has_next: bool,
    pub total: i64,
    pub source: String,
    pub stale: bool,
    pub fetched_at: i64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct MediaContinueListInput {
    pub limit: Option<u32>,
}

/// One saved media-server position for the Continue watching rail. It is a
/// separate row shape from the catalogue continue entry because a media item
/// is resolved by server and item id, not by a catalogue title id.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaContinueEntryDto {
    pub id: String,
    pub server_id: String,
    pub server_kind: String,
    pub server_name: String,
    pub item: MediaItemDto,
    pub position_sec: i64,
    pub duration_sec: i64,
    pub percent: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MediaProgressInput {
    pub server_id: String,
    pub item_id: String,
    pub event: String,
    pub position_sec: i64,
    pub duration_sec: i64,
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub play_session_id: Option<String>,
    #[serde(default)]
    pub played: Option<bool>,
    #[serde(default)]
    pub media_source_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaProgressResult {
    pub server_id: String,
    pub item_id: String,
    pub position_sec: i64,
    pub duration_sec: i64,
    pub played: bool,
    pub reported: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryUpsertInput {
    pub title_id: String,
    pub status: String,
    #[serde(default)]
    pub rating: Option<f64>,
    #[serde(default)]
    pub favorite: Option<bool>,
    #[serde(default)]
    pub notes: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LibraryListInput {
    pub status: Option<String>,
    pub query: Option<String>,
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProgressSetInput {
    pub title_id: String,
    #[serde(default)]
    pub episode_id: Option<String>,
    pub position_sec: i64,
    pub duration_sec: i64,
    #[serde(default)]
    pub completed: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HistoryListInput {
    pub limit: Option<u32>,
    pub before: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchInput {
    pub query: String,
    #[serde(default)]
    pub page: Option<i64>,
    #[serde(default)]
    pub kind: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TitleDetailInput {
    pub id: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeasonDetailInput {
    pub title_id: String,
    pub season: i64,
}

pub fn valid_library_status(status: &str) -> bool {
    matches!(
        status,
        "planned" | "watching" | "paused" | "completed" | "dropped"
    )
}

/// Ids only. A page can name a package and a title, never a URL to probe.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExtVerifyInput {
    pub extension_id: String,
    pub tmdb_id: i64,
    #[serde(rename = "type")]
    pub media_type: String,
    #[serde(default)]
    pub season: Option<i64>,
    #[serde(default)]
    pub episode: Option<i64>,
    #[serde(default)]
    pub imdb_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtVerifyRow {
    pub index: usize,
    pub kind: String,
    pub alive: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Who decodes this row. Web is the safe default for an unprobed row.
    #[serde(default)]
    pub decoder: PlaybackDecoder,
    /// The bounded sniff, unknown when the row was not read.
    #[serde(default)]
    pub format: PlaybackFormatHint,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtVerifyResult {
    pub results: Vec<ExtVerifyRow>,
    pub verified_at: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completion_math_uses_plan_thresholds() {
        assert!(!is_complete(89, 100, MOVIE_COMPLETION));
        assert!(is_complete(90, 100, MOVIE_COMPLETION));
        assert!(is_complete(100, 100, MOVIE_COMPLETION));
        assert!(!is_complete(79, 100, EPISODE_COMPLETION));
        assert!(is_complete(80, 100, EPISODE_COMPLETION));
        assert!(!is_complete(30, 0, MOVIE_COMPLETION));
        assert!(!is_complete(0, 100, MOVIE_COMPLETION));
    }

    #[test]
    fn movie_and_episode_thresholds_differ() {
        assert_eq!(completion_threshold("movie", Some(0)), 90);
        assert_eq!(completion_threshold("movie", Some(12)), 80);
        assert_eq!(completion_threshold("series", Some(0)), 80);
    }

    #[test]
    fn percent_is_clamped() {
        assert_eq!(percent(0, 100), 0);
        assert_eq!(percent(50, 100), 50);
        assert_eq!(percent(150, 100), 100);
        assert_eq!(percent(10, 0), 0);
    }

    #[test]
    fn boundary_ids_round_trip() {
        assert_eq!(title_boundary_id("movie", 550), "tmdb:movie:550");
        assert_eq!(
            parse_title_boundary_id("tmdb:tv:1396"),
            Some(("tv".to_string(), "1396".to_string()))
        );
        assert_eq!(parse_title_boundary_id("tmdb:person:1"), None);
        assert_eq!(parse_title_boundary_id("tt0137523"), None);
        assert_eq!(parse_episode_boundary_id("episode:42"), Some(42));
        assert_eq!(parse_episode_boundary_id("42"), Some(42));
        assert_eq!(parse_episode_boundary_id("episode:nope"), None);
    }

    #[test]
    fn media_item_boundary_ids_are_text_and_round_trip() {
        assert_eq!(
            media_item_boundary_id("jellyfin", "jf_1", "abc123"),
            "jellyfin:jf_1:abc123"
        );
        assert_eq!(
            media_item_boundary_id("plex", "px_1", "1042"),
            "plex:px_1:1042"
        );
        assert_eq!(
            parse_media_item_id("jf_1", "jellyfin:jf_1:abc123"),
            "abc123"
        );
        assert_eq!(parse_media_item_id("jf_1", "abc123"), "abc123");
        assert_eq!(
            parse_media_item_id_for("plex", "px_1", "plex:px_1:1042"),
            "1042"
        );
    }

    #[test]
    fn media_server_add_input_debug_redacts_password_and_token() {
        let input = MediaServerAddInput {
            base_url: "http://192.168.50.30:32400".to_string(),
            kind: Some("plex".to_string()),
            username: "alex".to_string(),
            password: "hunter2-secret".to_string(),
            token: Some("plex-token-secret".to_string()),
            name: Some("Living Room Plex".to_string()),
            allow_private_network: true,
        };
        let debug = format!("{input:?}");
        assert!(debug.contains("[redacted]"));
        assert!(debug.contains("Living Room Plex"));
        assert!(!debug.contains("hunter2-secret"));
        assert!(!debug.contains("plex-token-secret"));
    }
}
