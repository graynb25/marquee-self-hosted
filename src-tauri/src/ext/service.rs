use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use reqwest::Url;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, Semaphore};

use crate::anilist::{AniListClient, AnimeMapping, LocalAnime};
use crate::db;
use crate::db::anime_map;
use crate::db::extensions::{ExtensionLogRow, ExtensionRow};
use crate::db::scoped::{Scope, MAINTENANCE_TENANT_ID};
use crate::db::Db;
use crate::domain::{ExtVerifyInput, ExtVerifyResult, ExtVerifyRow, ProgressSummary};
use crate::error::{AppError, AppResult};
use crate::ext::format::{decoder_for, playback_kind_for};
use crate::ext::host::{self, ExtLogger, ExtStorage, HostLimits};
use crate::ext::install::{self, ExtensionInspect, PendingStore};
use crate::ext::manifest::{ExtensionOp, Manifest, StreamKind};
use crate::ext::package::ExtPackage;
use crate::ext::pstream::{tmdb_kind_for, validate_plan_input, validate_progress_input};
use crate::ext::pstream::{PlanKeys, PstreamPlanInput, PstreamProgressInput};
use crate::ext::pstream_proxy::{
    PeekTarget, ProbeKind, ProxyOwner, PstreamProxy, BROWSER_USER_AGENT,
};
use crate::ext::result::{self, AvailabilityItem, CatalogItem, PstreamStream, StreamItem};
use crate::ext::MAX_EPISODE_NUMBER;
use crate::player::{
    FormatConfidence, PlaybackDecoder, PlaybackHeader, PlaybackKind, PlaybackPlan,
    PlaybackSubtitle, PlaybackVariant,
};
use crate::security::keyring::{read_tmdb_key, read_tmdb_key_for_subject, Credential};
use crate::tmdb::service::TmdbService;

const MAX_CONCURRENT_CALLS: usize = 4;
const MAX_QUERY_BYTES: usize = 200;
const MAX_ARG_ID_BYTES: usize = 2048;

/// Preferred source order for autoplay. The source picker queries packages in
/// extension list order and autoplay takes the first playable row, so this is
/// the fallback order: VixSrc, then Aether, then every other source in its
/// existing order. A manual pick in the picker names its package and stream
/// directly and still wins.
///
/// Anime titles use their own order. AniKoto and HiAnime are the packs built
/// for flat anime episode lists, so they lead only when the catalogue says
/// the title is anime. Shows and films never see an anime pack promoted.
const PREFERRED_SOURCE_IDS: [&str; 2] = ["app.marquee.vixsrc", "app.marquee.aether"];
const ANIME_PREFERRED_SOURCE_IDS: [&str; 2] = ["app.marquee.anikoto", "app.marquee.hianime"];

/// Source verification budgets. A row gets eight seconds and four run at once.
/// The twelve second budget stops new probes from starting; it never turns a
/// slow or unprobed row into a dead one.
const VERIFY_PER_ROW_TIMEOUT: Duration = Duration::from_secs(8);
const VERIFY_TOTAL_BUDGET: Duration = Duration::from_secs(12);
const VERIFY_CONCURRENCY: usize = 4;
const VERIFY_CACHE_TTL: Duration = Duration::from_secs(120);
/// One bounded prefix read when a row is played. A slow host does not hold
/// playback: the timeout keeps the declared, web-safe answer.
const FORMAT_PEEK_TIMEOUT: Duration = Duration::from_secs(3);

/// A validated AniList entry map is stable for a week. Past that it is
/// refreshed, and a failed refresh keeps the old rows rather than dropping a
/// working mapping. A failure also closes the door for ten minutes so a plan
/// list does not hammer AniList.
const ANILIST_CACHE_TTL_SECS: i64 = 7 * 24 * 60 * 60;
const ANILIST_RETRY_COOLDOWN: Duration = Duration::from_secs(600);
/// The whole lookup, including the polite rate limiter, is bounded. A slow
/// AniList costs this much at most and then today's arguments are used.
const ANILIST_RESOLVE_TIMEOUT: Duration = Duration::from_secs(10);

/// The wire keeps `alive` plus a safe detail string. An unknown row is the one
/// whose detail is exactly this token. Status numbers, connection errors and
/// body sniff failures stay dead.
const VERIFY_UNKNOWN_DETAIL: &str = "unverified";

/// The three states the picker and the player share. An unknown row is kept and
/// offered after the alive rows: it was not answered in time, not proven dead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyState {
    Alive,
    Unknown,
    Dead,
}

fn verify_state(row: &ExtVerifyRow) -> VerifyState {
    if row.alive {
        VerifyState::Alive
    } else if row.detail.as_deref() == Some(VERIFY_UNKNOWN_DETAIL) {
        VerifyState::Unknown
    } else {
        VerifyState::Dead
    }
}

/// Tenant first: probe answers are shared mutable state, so one tenant must
/// never read another tenant's cached row.
type VerifyKey = (i64, String, i64, String, i64, i64);

struct CachedVerify {
    result: ExtVerifyResult,
    fetched_at: Instant,
}

struct ProbeTarget {
    index: usize,
    kind: String,
    /// None only when a validated row still cannot be parsed. Such a row is
    /// reported dead without ever touching the network.
    url: Option<Url>,
    headers: Vec<(String, String)>,
    needs_proxy: bool,
    probe_kind: ProbeKind,
}

/// Which door a plan's browser-facing entries use. The desktop core keeps the
/// loopback listener; the self-hosted web surface uses the authenticated
/// same-origin route and never starts that listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamMode {
    Loopback,
    SameOrigin,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionInfo {
    pub id: String,
    pub name: String,
    pub version: String,
    pub api_version: String,
    pub kind: String,
    pub trust: String,
    pub source: String,
    pub enabled: bool,
    pub capabilities: Vec<String>,
    pub legal_kind: String,
    pub description: String,
    pub storage_kb: u32,
    pub installed_at: i64,
    pub updated_at: i64,
    pub code_sha256: String,
    pub last_error: Option<String>,
    pub last_health: Option<ExtensionHealth>,
    /// Whether the stored code defines `pstream.embed`. False means the package
    /// can only hand a source link to the browser, never play it here.
    pub embed_resolver: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aether: Option<crate::ext::manifest::AetherMeta>,
    /// True on a member's copy of a package the install owner added. The
    /// member can enable and use it but cannot change or remove it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub owner_managed: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionHealth {
    pub extension_id: String,
    pub ok: bool,
    pub checked_at: i64,
    pub duration_ms: u64,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionRunResult {
    pub extension_id: String,
    pub op: String,
    pub items: Vec<CatalogItem>,
    pub availability: Vec<AvailabilityItem>,
    pub metadata: Option<CatalogItem>,
    pub stream: Option<StreamItem>,
    pub pstreams: Vec<PstreamStream>,
    pub embeds: Vec<String>,
    pub embed_resolvers: Vec<Option<String>>,
    pub health: Option<ExtensionHealth>,
    pub dropped: u32,
    /// True when this resolve ran for a catalogue title whose kind is anime.
    /// The picker uses it to lead AniKoto and HiAnime only for anime. A failed
    /// or non pstream run answers false.
    pub anime: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionOpenResult {
    pub url: String,
    pub display_host: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionLogEntry {
    pub id: i64,
    pub level: String,
    pub message: String,
    pub created_at: i64,
}

/// A pack body from the web surface. Only a validated https URL or bounded
/// uploaded bytes are accepted; a local filesystem path has no variant.
#[derive(Debug, Clone)]
pub enum AetherPackSource {
    Url(String),
    Upload(Vec<u8>),
}

/// User-facing labels for one import loop. They never carry a URL or a host.
struct ImportLabels<'a> {
    origin_label: &'a str,
    log_line: &'a str,
    empty_message: &'a str,
}

pub struct ExtensionService {
    db: Db,
    calls: Arc<Semaphore>,
    locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    pending: PendingStore,
    /// One season fetch per title and season per process. The DB decides whether
    /// a fetch is needed; this only stops a burst of plan and progress writes
    /// from starting the same slow request together.
    season_fetches: Arc<Mutex<HashSet<(i64, i64)>>>,
    /// Test double for the TMDB credential. Production reads the stored key.
    tmdb_credential: Option<Credential>,
    /// Recent source checks. Reopening the picker does not re-probe upstream.
    verify_cache: Arc<Mutex<HashMap<VerifyKey, CachedVerify>>>,
    /// Public AniList client for anime identity. None in tests and when the
    /// client cannot start, which keeps today's arguments.
    anilist: Option<AniListClient>,
    /// Titles whose AniList lookup failed recently, so a burst of plans does
    /// not repeat a slow or rate limited request.
    anilist_cooldown: Arc<Mutex<HashMap<i64, Instant>>>,
}

/// The player header for a series names the episode. A film keeps its title.
fn pstream_display_title(title: &str, media_type: &str, season: i64, episode: i64) -> String {
    if media_type == "series" {
        format!("{title} · S{season} E{episode}")
    } else {
        title.to_string()
    }
}

fn preferred_source_rank(id: &str) -> usize {
    PREFERRED_SOURCE_IDS
        .iter()
        .position(|preferred| *preferred == id)
        .unwrap_or(PREFERRED_SOURCE_IDS.len())
}

/// Anime-only preferred order. VixSrc and Aether stay available, but after the
/// two anime packs. Any other package keeps its stored order.
fn anime_source_rank(id: &str) -> usize {
    ANIME_PREFERRED_SOURCE_IDS
        .iter()
        .position(|preferred| *preferred == id)
        .unwrap_or(ANIME_PREFERRED_SOURCE_IDS.len() + preferred_source_rank(id))
}

fn source_rank(id: &str, anime: bool) -> usize {
    if anime {
        anime_source_rank(id)
    } else {
        preferred_source_rank(id)
    }
}

/// Stable order for the source picker. Builtin rows stay first. With `anime`
/// false this is exactly the old (trust, preferred rank) sort. With `anime`
/// true the two anime packs lead and every other package follows the normal
/// VixSrc, Aether order.
fn order_source_rows(rows: &mut [ExtensionRow], anime: bool) {
    rows.sort_by_key(|row| (row.trust != "builtin", source_rank(&row.id, anime)));
}

/// How many packages lead for a catalogue kind. Anime uses AniKoto and
/// HiAnime; every other title uses VixSrc and Aether. The same count keeps the
/// "dubious until the preferred sources have been tried" rule kind aware.
const PREFERRED_SOURCE_COUNT: usize = 2;

/// One file an autoplay decision may try. The page sends ids and indices;
/// whether a row is trusted comes from its verify answer and its shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoplayCandidate<'a> {
    pub extension_id: &'a str,
    pub index: usize,
    pub state: VerifyState,
    /// A proxied row the verify pass never answered. It is still offered, but
    /// only after the sources that are certified for this catalogue kind.
    pub proxied: bool,
    /// A link that resolves to an embed rather than a playable file.
    pub embed_only: bool,
}

impl AutoplayCandidate<'_> {
    /// Zero is an ordinary file, one is an unchecked proxied file from a
    /// package that is not preferred for this kind, two is a link-only row.
    /// All three stay listed; only the order in which they are tried differs.
    fn dubious_rank(&self, anime: bool) -> u8 {
        if self.embed_only {
            return 2;
        }
        if self.proxied
            && self.state == VerifyState::Unknown
            && source_rank(self.extension_id, anime) >= PREFERRED_SOURCE_COUNT
        {
            return 1;
        }
        0
    }
}

/// Autoplay picks a package before a row. A file from a preferred source wins
/// even when another package answered alive first, which is the same idea as
/// the VixSrc block for shows and the AniKoto block for anime. Inside one
/// package, alive rows come before unanswered rows. Dubious rows stay in the
/// list and are tried only after every ordinary row is gone.
pub fn autoplay_pick<'a>(
    rows: &'a [AutoplayCandidate<'a>],
    anime: bool,
) -> Option<&'a AutoplayCandidate<'a>> {
    for rank in 0..=2 {
        let mut packages: Vec<&'a str> = Vec::new();
        for row in rows.iter().filter(|row| row.dubious_rank(anime) == rank) {
            if !packages.contains(&row.extension_id) {
                packages.push(row.extension_id);
            }
        }
        packages.sort_by_key(|id| source_rank(id, anime));
        for id in packages {
            for state in [VerifyState::Alive, VerifyState::Unknown] {
                if let Some(pick) = rows
                    .iter()
                    .filter(|row| {
                        row.extension_id == id
                            && row.state == state
                            && row.dubious_rank(anime) == rank
                    })
                    .min_by_key(|row| row.index)
                {
                    return Some(pick);
                }
            }
        }
    }
    None
}

/// The honest quality a free-form pack label states, or None when it states
/// none. AniFlow labels such as `1080p · Kitty (Sub)` name a server as well as
/// a height; only the height belongs in a quality menu.
pub fn honest_quality_label(source_label: &str) -> Option<String> {
    let label = source_label.trim().to_ascii_lowercase();
    if label.is_empty() {
        return None;
    }
    let bytes = label.as_bytes();
    let bounded = |start: usize, end: usize| -> bool {
        let before = start.checked_sub(1).and_then(|at| bytes.get(at)).copied();
        let after = bytes.get(end).copied();
        let plain = |byte: Option<u8>| byte.is_none_or(|value| !value.is_ascii_alphanumeric());
        plain(before) && plain(after)
    };
    if let Some(at) = label.find("4k") {
        if bounded(at, at + 2) {
            return Some("4K".to_string());
        }
    }
    let digits = |from: usize| -> Option<(usize, u32)> {
        let mut end = from;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
        if end == from || end - from > 4 {
            return None;
        }
        label[from..end]
            .parse::<u32>()
            .ok()
            .map(|value| (end, value))
    };
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at].is_ascii_digit() {
            if let Some((after_first, first)) = digits(at) {
                let separator = bytes.get(after_first).copied();
                if separator == Some(b'x') || separator == Some(0xc3) {
                    // A width by height pair, with x or the first byte of ×.
                    let skip = if separator == Some(0xc3) { 2 } else { 1 };
                    let height_at = after_first + skip;
                    if let Some((after_second, second)) = digits(height_at) {
                        if (144..=4320).contains(&second) && bounded(at, after_second) {
                            return Some(height_label(second));
                        }
                    }
                }
                let height_at = after_first;
                if bytes.get(height_at).copied() == Some(b'p')
                    && (144..=4320).contains(&first)
                    && bounded(at, height_at + 1)
                {
                    return Some(height_label(first));
                }
                at = after_first;
                continue;
            }
        }
        at += 1;
    }
    None
}

fn height_label(height: u32) -> String {
    if height >= 2160 {
        "4K".to_string()
    } else {
        format!("{height}P")
    }
}

/// One honest option per distinct quality. Rows that name no quality collapse
/// into one kind-labelled option; the server names stay out of the menu.
pub fn distinct_quality_count(labels: &[&str]) -> usize {
    let mut seen: Vec<String> = Vec::new();
    for label in labels {
        let token = honest_quality_label(label).unwrap_or_else(|| "HLS".to_string());
        if !seen.contains(&token) {
            seen.push(token);
        }
    }
    seen.len().max(1)
}

/// Subtitle identity across two plans. The quality can change the file and the
/// caption URLs, but a track with the same language and label is the same user
/// choice. This is the rule the player uses to keep text subtitles on while a
/// quality variant restarts.
pub fn subtitle_carries_over(previous: &[&str], next: &[&str], selected: &str) -> Option<usize> {
    let at = previous.iter().position(|item| *item == selected)?;
    let identity = previous[at];
    next.iter().position(|item| *item == identity)
}

impl ExtensionService {
    pub fn new(db: Db) -> Self {
        let mut service = Self::with_pending(db, PendingStore::new());
        service.anilist = AniListClient::new("Marquee").ok();
        service
    }

    fn with_pending(db: Db, pending: PendingStore) -> Self {
        Self {
            db,
            calls: Arc::new(Semaphore::new(MAX_CONCURRENT_CALLS)),
            locks: Arc::new(Mutex::new(HashMap::new())),
            pending,
            season_fetches: Arc::new(Mutex::new(HashSet::new())),
            tmdb_credential: None,
            verify_cache: Arc::new(Mutex::new(HashMap::new())),
            anilist: None,
            anilist_cooldown: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    #[cfg(test)]
    pub fn with_pending_ttl(db: Db, ttl: std::time::Duration) -> Self {
        Self::with_pending(db, PendingStore::with_ttl(ttl))
    }

    #[cfg(test)]
    fn with_tmdb_credential(db: Db, credential: Credential) -> Self {
        let mut service = Self::with_pending(db, PendingStore::new());
        service.tmdb_credential = Some(credential);
        service
    }

    /// Seed one cached verify answer for a plan test. A plan test only needs
    /// the format decision, not a live upstream probe, so it writes the cache
    /// directly. This helper is cfg(test) only: it is never compiled into the
    /// server, and the tenant id keeps the seeded row in the same cache slot
    /// the plan under test reads.
    #[cfg(test)]
    pub(crate) async fn seed_verify_hint(
        &self,
        tenant_id: i64,
        extension_id: &str,
        tmdb_id: i64,
        media_type: &str,
        index: usize,
        format: crate::player::PlaybackFormatHint,
    ) {
        let declared = StreamKind::Mp4;
        let kind = playback_kind_for(declared, &format);
        let row = ExtVerifyRow {
            index,
            kind: "mp4".to_string(),
            alive: true,
            detail: None,
            decoder: decoder_for(kind, &format),
            format,
        };
        self.verify_cache.lock().await.insert(
            (
                tenant_id,
                extension_id.to_string(),
                tmdb_id,
                media_type.to_string(),
                0,
                0,
            ),
            CachedVerify {
                result: ExtVerifyResult {
                    results: vec![row],
                    verified_at: 0,
                },
                fetched_at: Instant::now(),
            },
        );
    }

    pub async fn list(&self) -> AppResult<Vec<ExtensionInfo>> {
        self.db
            .run(|conn| {
                let mut rows = db::extensions::list(conn, MAINTENANCE_TENANT_ID)?;
                // Builtin rows stay first, as the database returns them. The
                // rest keep their stored order except the preferred sources,
                // which lead so the picker and autoplay try them first. Anime
                // ordering is applied by the picker once it knows the title
                // kind; this list has no title context.
                order_source_rows(&mut rows, false);
                Ok(rows.iter().map(info_from_row).collect())
            })
            .await
    }

    /// The web-surface list: only the caller's tenant rows. Stored code and
    /// manifest JSON are read server side to derive the DTO fields, and never
    /// leave the server or reach the wire.
    pub async fn list_scoped(&self, scope: Scope) -> AppResult<Vec<ExtensionInfo>> {
        self.db
            .run(move |conn| {
                let mut rows = db::scoped::extensions_list(conn, scope)?;
                // The same source order the desktop list uses, so the picker
                // and autoplay see preferred sources first.
                order_source_rows(&mut rows, false);
                let managed = db::scoped::owner_managed_ids(conn, scope)?;
                Ok(rows
                    .iter()
                    .map(|row| owner_managed_info(row, &managed))
                    .collect())
            })
            .await
    }

    /// Inspect uploaded package bytes without running them. The bytes and
    /// manifest stay in the pending store, keyed by the verified subject, until
    /// the permission sheet's Install action or expiry. No path is accepted and
    /// no file is opened.
    pub async fn inspect_upload(
        &self,
        scope: Scope,
        subject: &str,
        bytes: Vec<u8>,
    ) -> AppResult<ExtensionInspect> {
        if bytes.len() > crate::ext::package::MAX_ARCHIVE_BYTES {
            return Err(AppError::extension_package_invalid(
                "The package is larger than 4 MB.",
            ));
        }
        let subject = subject.to_string();
        let (bytes, package) = tokio::task::spawn_blocking(move || {
            let package = install::parse_upload(&bytes)?;
            Ok::<_, AppError>((bytes, package))
        })
        .await
        .map_err(|_| AppError::internal("The package reader stopped unexpectedly."))??;
        let id = package.manifest.id.clone();
        let existing = self
            .db
            .run(move |conn| crate::db::scoped::extension_get(conn, scope, &id))
            .await?;
        let token = self.pending.insert(
            &subject,
            bytes.clone(),
            package.manifest.clone(),
            package.code_sha256(),
        )?;
        install::build_inspect(token, &bytes, &package, existing.as_ref())
    }

    /// Install only from the reviewed pending bytes of this subject. Consent is
    /// explicit and a missing, expired or other-subject token is a typed error.
    pub async fn install_scoped(
        &self,
        scope: Scope,
        subject: &str,
        token: String,
        consent: bool,
    ) -> AppResult<ExtensionInfo> {
        if !consent {
            return Err(AppError::extension_consent_required());
        }
        let pending = self.pending.take(subject, &token)?;
        let package = install::parse_upload(&pending.bytes)?;
        if package.manifest.id != pending.manifest.id
            || package.code_sha256() != pending.code_sha256
        {
            return Err(AppError::extension_package_invalid(
                "The inspected package changed before install. Choose the file again.",
            ));
        }
        let extension_id = package.manifest.id.clone();
        let (info, shared) = self
            .db
            .run(move |conn| {
                let transaction = conn.transaction()?;
                let row = crate::db::scoped::extension_install_community(
                    &transaction,
                    scope,
                    &package.manifest,
                    &package.code,
                    &package.code_sha256(),
                )?;
                let shared =
                    crate::db::scoped::extension_share_from_owner(&transaction, scope, &row.id)?;
                transaction.commit()?;
                Ok((info_from_row(&row), shared))
            })
            .await?;
        self.forget_verify_results(scope, &extension_id, shared > 0)
            .await;
        Ok(info)
    }

    pub async fn remove_scoped(&self, scope: Scope, extension_id: String) -> AppResult<()> {
        let shared = self
            .db
            .run({
                let id = extension_id.clone();
                move |conn| {
                    let transaction = conn.transaction()?;
                    let shared =
                        crate::db::scoped::owner_tenant_id(&transaction)? == Some(scope.tenant_id);
                    crate::db::scoped::extension_remove_community(&transaction, scope, &id)?;
                    transaction.commit()?;
                    Ok(shared)
                }
            })
            .await?;
        // A removed package must never keep serving cached probe results.
        self.forget_verify_results(scope, &extension_id, shared)
            .await;
        Ok(())
    }

    /// Drop cached probe results for one package. Only the caller's tenant slot
    /// is cleared unless the owner's change reached every tenant, in which case
    /// every tenant's copy of that package changed too.
    async fn forget_verify_results(&self, scope: Scope, extension_id: &str, every_tenant: bool) {
        self.verify_cache
            .lock()
            .await
            .retain(|(tenant, id, _, _, _, _), _| {
                !(id == extension_id && (every_tenant || *tenant == scope.tenant_id))
            });
    }

    /// The web Aether import. Owner-only, from the verified subject scope.
    /// Only a validated https pack URL or bounded uploaded bytes reach here;
    /// a local filesystem path has no variant. The pack is parsed by the same
    /// parser as the desktop path, its entries install in the caller's tenant,
    /// and no package code runs during import.
    pub async fn aether_import_scoped(
        &self,
        scope: Scope,
        source: AetherPackSource,
        app_version: String,
    ) -> AppResult<crate::ext::aether::AetherImportResult> {
        let owner = self
            .db
            .run(move |conn| crate::db::scoped::user_is_owner(conn, scope))
            .await?;
        if !owner {
            return Err(AppError::extension_denied(
                "Only the install owner can import Aether packs.",
            ));
        }
        let text = match source {
            AetherPackSource::Url(raw) => {
                let url = crate::ext::aether::validate_web_pack_url(&raw)?;
                crate::ext::aether::fetch_pack_web(&url, &app_version).await?
            }
            AetherPackSource::Upload(bytes) => crate::ext::aether::read_pack_bytes(bytes)?,
        };
        let (entries, dropped, warnings) = crate::ext::aether::parse_pack(&text)?;
        self.install_valid_entries_for(
            scope,
            entries,
            dropped,
            warnings,
            ImportLabels {
                origin_label: "pack source",
                log_line: "Aether pack entry installed disabled by default.",
                empty_message: "That pack has no usable sources.",
            },
        )
        .await
    }

    /// Import an Aether pack from a user pasted URL or a local JSON file path.
    /// The pack is fetched in Rust with a 10 second timeout, a 5 MB cap and
    /// three redirect rechecks. Each entry maps to one community pstream
    /// package and is stored disabled by default. No new trust level exists.
    pub async fn aether_import(
        &self,
        source: String,
        app_version: String,
    ) -> AppResult<crate::ext::aether::AetherImportResult> {
        let trimmed = source.trim().to_string();
        if trimmed.is_empty() || trimmed.len() > 4096 {
            return Err(AppError::validation(
                "Enter an Aether pack URL or file path.",
            ));
        }
        let text = if trimmed.to_ascii_lowercase().starts_with("https://") {
            let url = crate::ext::aether::validate_pack_url(&trimmed)?;
            crate::ext::aether::fetch_pack(&url, &app_version).await?
        } else {
            crate::ext::aether::read_pack_file(&trimmed)?
        };
        let (entries, dropped, warnings) = crate::ext::aether::parse_pack(&text)?;
        self.install_valid_entries(
            entries,
            dropped,
            warnings,
            "pack source",
            "Aether pack entry installed disabled by default.",
            "That pack has no usable sources.",
        )
        .await
    }

    /// Preview a providers fork registry without writing. The registry file
    /// is fetched in Rust and read as text. No registry JS runs.
    pub async fn fork_registry_preview(
        &self,
        source: String,
        app_version: String,
    ) -> AppResult<crate::ext::fork::ForkRegistryPreview> {
        let (preview, _) = crate::ext::fork::load_registry(&source, &app_version).await?;
        Ok(preview)
    }

    /// Import a providers fork registry. Each usable entry maps to one
    /// community pstream package and is stored disabled by default.
    pub async fn fork_registry_import(
        &self,
        source: String,
        app_version: String,
    ) -> AppResult<crate::ext::aether::AetherImportResult> {
        let (preview, entries) = crate::ext::fork::load_registry(&source, &app_version).await?;
        if entries.is_empty() {
            return Err(AppError::extension_invalid(
                "That registry has no usable sources.",
            ));
        }
        self.install_valid_entries(
            entries,
            preview.dropped,
            preview.warnings,
            "fork source",
            "Fork registry entry installed disabled by default.",
            "That registry has no usable sources.",
        )
        .await
    }

    async fn install_valid_entries(
        &self,
        entries: Vec<crate::ext::aether::ValidEntry>,
        dropped: usize,
        warnings: Vec<String>,
        origin_label: &str,
        log_line: &str,
        empty_message: &str,
    ) -> AppResult<crate::ext::aether::AetherImportResult> {
        self.install_valid_entries_for(
            Scope::maintenance(),
            entries,
            dropped,
            warnings,
            ImportLabels {
                origin_label,
                log_line,
                empty_message,
            },
        )
        .await
    }

    /// Install parsed pack entries in one tenant. New rows start disabled and
    /// keep their enabled flag on a same-id update. Logs bind the same tenant
    /// and name no URL, host or code.
    async fn install_valid_entries_for(
        &self,
        scope: Scope,
        entries: Vec<crate::ext::aether::ValidEntry>,
        mut dropped: usize,
        mut warnings: Vec<String>,
        labels: ImportLabels<'_>,
    ) -> AppResult<crate::ext::aether::AetherImportResult> {
        let ImportLabels {
            origin_label,
            log_line,
            empty_message,
        } = labels;
        let mut installed_ids = Vec::new();
        for entry in entries {
            let entry_id = entry.id.clone();
            let (manifest, code) = match crate::ext::aether::entry_to_manifest(&entry) {
                Ok(mapped) => mapped,
                Err(error) => {
                    dropped += 1;
                    warnings.push(format!(
                        "dropped {origin_label} {entry_id}: {}",
                        error.message
                    ));
                    continue;
                }
            };
            let code_sha = {
                use sha2::{Digest, Sha256};
                hex::encode(Sha256::digest(code.as_bytes()))
            };
            let manifest_clone = manifest.clone();
            let code_clone = code.clone();
            let code_sha_clone = code_sha.clone();
            let log_line = log_line.to_string();
            let shared = self
                .db
                .run(move |conn| {
                    let transaction = conn.transaction()?;
                    let existing =
                        crate::db::scoped::extension_get(&transaction, scope, &manifest_clone.id)?;
                    let row = crate::db::scoped::extension_install_community(
                        &transaction,
                        scope,
                        &manifest_clone,
                        &code_clone,
                        &code_sha_clone,
                    )?;
                    if existing.is_none() {
                        db::extensions::set_enabled(&transaction, scope.tenant_id, &row.id, false)?;
                    }
                    crate::db::scoped::extension_insert_log(
                        &transaction,
                        scope,
                        &row.id,
                        "info",
                        &log_line,
                    )?;
                    let shared = crate::db::scoped::extension_share_from_owner(
                        &transaction,
                        scope,
                        &row.id,
                    )?;
                    transaction.commit()?;
                    Ok::<_, AppError>(shared)
                })
                .await?;
            self.forget_verify_results(scope, &manifest.id, shared > 0)
                .await;
            installed_ids.push(manifest.id.clone());
        }
        if installed_ids.is_empty() {
            return Err(AppError::extension_invalid(empty_message));
        }
        warnings.sort();
        warnings.dedup();
        Ok(crate::ext::aether::AetherImportResult {
            installed: installed_ids,
            dropped,
            warnings,
        })
    }

    /// Preview a CloudStream plugins.json list without writing. Each row is
    /// marked as Source, Installer or Unsupported. jars never run.
    pub async fn cloudstream_preview(
        &self,
        source: String,
        app_version: String,
    ) -> AppResult<crate::ext::cloudstream::CloudstreamPreview> {
        let (preview, _) = crate::ext::cloudstream::load_plugins(&source, &app_version).await?;
        Ok(preview)
    }

    /// Import a CloudStream plugins.json list. Each usable row maps to one
    /// disabled community package. Installer rows map to guidance only.
    /// Consent is explicit and stored entries stay disabled by default.
    pub async fn cloudstream_import(
        &self,
        source: String,
        app_version: String,
        consent: bool,
    ) -> AppResult<crate::ext::aether::AetherImportResult> {
        if !consent {
            return Err(AppError::extension_consent_required());
        }
        let (preview, entries) =
            crate::ext::cloudstream::load_plugins(&source, &app_version).await?;
        if entries.is_empty() {
            return Err(AppError::extension_invalid(
                "That list has no usable sources. Installer rows map to guidance only.",
            ));
        }
        self.install_cloudstream_entries(entries, preview.dropped, preview.warnings)
            .await
    }

    async fn install_cloudstream_entries(
        &self,
        entries: Vec<crate::ext::cloudstream::CloudstreamPackage>,
        mut dropped: usize,
        mut warnings: Vec<String>,
    ) -> AppResult<crate::ext::aether::AetherImportResult> {
        let mut installed_ids = Vec::new();
        for entry in entries {
            let entry_id = entry.id.clone();
            let (manifest, code) = match crate::ext::cloudstream::package_to_manifest(&entry) {
                Ok(mapped) => mapped,
                Err(error) => {
                    dropped += 1;
                    warnings.push(format!("dropped plugin row {entry_id}: {}", error.message));
                    continue;
                }
            };
            let code_sha = {
                use sha2::{Digest, Sha256};
                hex::encode(Sha256::digest(code.as_bytes()))
            };
            let manifest_clone = manifest.clone();
            let code_clone = code.clone();
            let code_sha_clone = code_sha.clone();
            self.db
                .run(move |conn| {
                    let existing =
                        db::extensions::get(conn, MAINTENANCE_TENANT_ID, &manifest_clone.id)?;
                    let row = db::extensions::install_community(
                        conn,
                        MAINTENANCE_TENANT_ID,
                        &manifest_clone,
                        &code_clone,
                        &code_sha_clone,
                    )?;
                    if existing.is_none() {
                        db::extensions::set_enabled(conn, MAINTENANCE_TENANT_ID, &row.id, false)?;
                    }
                    db::extensions::insert_log(
                        conn,
                        MAINTENANCE_TENANT_ID,
                        &row.id,
                        "info",
                        "CloudStream row installed disabled by default.",
                    )?;
                    Ok::<_, AppError>(())
                })
                .await?;
            installed_ids.push(manifest.id.clone());
        }
        if installed_ids.is_empty() {
            return Err(AppError::extension_invalid(
                "That list has no usable sources. Installer rows map to guidance only.",
            ));
        }
        warnings.sort();
        warnings.dedup();
        Ok(crate::ext::aether::AetherImportResult {
            installed: installed_ids,
            dropped,
            warnings,
        })
    }

    pub async fn toggle_scoped(
        &self,
        scope: Scope,
        extension_id: String,
        enabled: bool,
    ) -> AppResult<ExtensionInfo> {
        self.db
            .run(move |conn| {
                let row =
                    crate::db::scoped::extension_set_enabled(conn, scope, &extension_id, enabled)?;
                let managed = db::scoped::owner_managed_ids(conn, scope)?;
                Ok(owner_managed_info(&row, &managed))
            })
            .await
    }

    pub async fn logs_scoped(
        &self,
        scope: Scope,
        extension_id: String,
        limit: Option<u32>,
    ) -> AppResult<Vec<ExtensionLogEntry>> {
        self.db
            .run(move |conn| {
                let rows = crate::db::scoped::extension_list_logs(
                    conn,
                    scope,
                    &extension_id,
                    limit.unwrap_or(50),
                )?;
                Ok(rows.into_iter().map(log_from_row).collect())
            })
            .await
    }

    /// Health is a status probe. A runtime failure is recorded and returned as
    /// `ok: false` so the page can show the last result; an unknown, disabled
    /// or untrusted package is still a typed command error. Package, storage,
    /// logs and the recorded result all bind the caller's tenant.
    pub async fn health_scoped(
        &self,
        scope: Scope,
        extension_id: String,
    ) -> AppResult<ExtensionHealth> {
        let id = extension_id.clone();
        let permit = self
            .calls
            .acquire()
            .await
            .map_err(|_| AppError::internal("The extension host is unavailable."))?;
        let lock = self.extension_lock(scope, &id).await;
        let _guard = lock.lock().await;
        let db = self.db.clone();
        let result = tokio::task::spawn_blocking(move || health_blocking(&db, scope, &id))
            .await
            .map_err(|_| AppError::internal("The extension worker stopped unexpectedly."));
        drop(permit);
        result?
    }

    pub async fn run(
        &self,
        extension_id: String,
        op: String,
        args: Option<Value>,
    ) -> AppResult<ExtensionRunResult> {
        self.run_scoped(Scope::maintenance(), extension_id, op, args)
            .await
    }

    /// The tenant-bound run: package lookup, storage, logs and recorded
    /// errors all bind the caller's tenant, never the maintenance scope.
    async fn run_scoped(
        &self,
        scope: Scope,
        extension_id: String,
        op: String,
        args: Option<Value>,
    ) -> AppResult<ExtensionRunResult> {
        let op = ExtensionOp::parse(&op).ok_or_else(|| {
            AppError::validation("That extension operation is not part of the .mqx v1 API.")
        })?;
        if op == ExtensionOp::HealthCheck {
            return Err(AppError::validation(
                "Use extension_health for a health check.",
            ));
        }
        let args = normalize_args(op, args)?;
        let args = if matches!(op, ExtensionOp::PstreamResolve | ExtensionOp::PstreamEmbed) {
            self.add_local_pstream_title(args).await?
        } else {
            args
        };

        let id = extension_id.clone();
        let queued = crate::profiling::timer();
        let permit = self
            .calls
            .acquire()
            .await
            .map_err(|_| AppError::internal("The extension host is unavailable."))?;
        let lock = self.extension_lock(scope, &id).await;
        let _guard = lock.lock().await;
        if let Some(queued) = queued {
            crate::profiling::observe(
                &crate::profiling::registry::EXTENSION_WAIT,
                &[("extension", id.as_str()), ("op", op.as_str())],
                queued.elapsed().as_secs_f64(),
            );
        }
        let started = crate::profiling::timer();
        let db = self.db.clone();
        let result = tokio::task::spawn_blocking(move || run_blocking(&db, scope, &id, op, args))
            .await
            .map_err(|_| AppError::internal("The extension worker stopped unexpectedly."));
        if let Some(started) = started {
            crate::profiling::note(crate::profiling::Phase::Extension, started.elapsed());
        }
        drop(permit);
        result?
    }

    /// The web-surface run. It executes the same tenant-bound package host as
    /// the desktop run and keeps the result shape the bundled picker reads,
    /// but a browser never receives an upstream URL, header or caption target.
    ///
    /// Header-bearing source rows are registered on the authenticated
    /// same-origin extension stream route, so the row URL becomes that route
    /// path and the upstream address and headers stay in Rust. Embed links
    /// keep their index and resolver pairing but not their URL, because the
    /// page can only hand an index back to `extension_plan`. The ops that
    /// return a stream URL or take one from the page are not accepted here:
    /// `extension_plan` owns the embed stage and playback.
    pub async fn run_scoped_web(
        &self,
        proxy: Arc<PstreamProxy>,
        scope: Scope,
        extension_id: String,
        op: String,
        args: Option<Value>,
    ) -> AppResult<ExtensionRunResult> {
        let parsed = ExtensionOp::parse(&op).ok_or_else(|| {
            AppError::validation("That extension operation is not part of the .mqx v1 API.")
        })?;
        match parsed {
            ExtensionOp::PstreamResolve
            | ExtensionOp::CatalogList
            | ExtensionOp::CatalogSearch
            | ExtensionOp::MetadataGet
            | ExtensionOp::AvailabilityList => {}
            ExtensionOp::PstreamEmbed => {
                return Err(AppError::validation(
                    "The embed stage runs only inside extension_plan.",
                ));
            }
            ExtensionOp::StreamResolve => {
                return Err(AppError::validation(
                    "Use extension_plan to play an extension source.",
                ));
            }
            ExtensionOp::HealthCheck => {
                return Err(AppError::validation(
                    "Use extension_health for a health check.",
                ));
            }
        }
        let media_origins = if parsed == ExtensionOp::PstreamResolve {
            self.media_origins_scoped(scope, &extension_id).await?
        } else {
            Vec::new()
        };
        let mut run = self.run_scoped(scope, extension_id, op, args).await?;
        if parsed == ExtensionOp::PstreamResolve {
            self.sanitize_web_run(&proxy, scope, &mut run, media_origins)
                .await?;
        }
        Ok(run)
    }

    /// The manifest media origins of one installed extension in the caller's
    /// tenant. They let playlist children and redirects of a registered stream
    /// reach only the hosts the package declared, exactly as `plan_in` does.
    async fn media_origins_scoped(
        &self,
        scope: Scope,
        extension_id: &str,
    ) -> AppResult<Vec<crate::ext::net::HostRule>> {
        let id = extension_id.to_string();
        self.db
            .run(move |conn| {
                let row = crate::db::scoped::extension_get(conn, scope, &id)?
                    .ok_or_else(|| AppError::not_found("That extension is not installed."))?;
                row.manifest()?.allowed_rules()
            })
            .await
    }

    /// Reduce one resolve answer to the safe rows the browser picker expects.
    /// A header-bearing row is served by the same-origin route, so its URL is
    /// that route and `needsProxy` is true; a headerless row keeps no URL at
    /// all. Captions keep their count and labels; `extension_plan` re-resolves
    /// their URLs when a row plays.
    async fn sanitize_web_run(
        &self,
        proxy: &Arc<PstreamProxy>,
        scope: Scope,
        run: &mut ExtensionRunResult,
        media_origins: Vec<crate::ext::net::HostRule>,
    ) -> AppResult<()> {
        let owner = ProxyOwner {
            tenant_id: scope.tenant_id,
            extension_id: run.extension_id.clone(),
        };
        for stream in &mut run.pstreams {
            let headers: Vec<(String, String)> = stream
                .headers
                .iter()
                .map(|header| (header.name.clone(), header.value.clone()))
                .collect();
            let needs_proxy = !headers.is_empty() || stream.needs_proxy;
            stream.headers.clear();
            for caption in &mut stream.captions {
                caption.url.clear();
            }
            if !needs_proxy {
                // Nothing on this row needs the proxy, so the page gets no URL
                // at all. `extension_plan` re-resolves the row before it plays.
                stream.url.clear();
                stream.needs_proxy = false;
                continue;
            }
            let parsed = Url::parse(&stream.url)
                .map_err(|_| AppError::playback_rejected("That stream link is not valid."))?;
            if parsed.to_string().len() > 2048 {
                return Err(AppError::playback_rejected("That stream link is too long."));
            }
            let entry =
                proxy.register_owned(owner.clone(), parsed, headers, media_origins.clone())?;
            stream.url = proxy.scoped_url_for(&owner, &entry).await?;
            stream.needs_proxy = true;
        }
        for (index, embed) in run.embeds.iter_mut().enumerate() {
            *embed = format!("source-link-{index}");
        }
        Ok(())
    }

    /// A page may identify a title, but only the local catalogue supplies the
    /// display title and year that a source uses for its own-site search.
    /// Ignore any page-provided copy of those fields.
    async fn add_local_pstream_title(&self, mut args: Value) -> AppResult<Value> {
        let tmdb_id = args.get("tmdbId").and_then(Value::as_u64).unwrap_or(0);
        let media_type = args
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if let Some(object) = args.as_object_mut() {
            object.remove("title");
            object.remove("year");
            // The page cannot supply an identity the Rust side did not prove.
            for key in [
                "absoluteEpisode",
                "anilistId",
                "anilistEntryTitle",
                "anilistEntryYear",
                "anilistEntryEpisode",
                "anilistFlatEpisode",
            ] {
                object.remove(key);
            }
        }
        if tmdb_id == 0 || (media_type != "movie" && media_type != "series") {
            return Ok(args);
        }
        let season = args.get("season").and_then(Value::as_i64).unwrap_or(0);
        let episode = args.get("episode").and_then(Value::as_i64).unwrap_or(0);
        let kind = tmdb_kind_for(&media_type).to_string();
        let tmdb_text = tmdb_id.to_string();
        let details = self
            .db
            .run(move |conn| {
                use rusqlite::OptionalExtension;
                let internal: Option<i64> = conn
                    .query_row(
                        "SELECT title_id FROM external_ids
                          WHERE source = 'tmdb' AND external_id = ?1 AND kind = ?2 LIMIT 1",
                        rusqlite::params![tmdb_text, kind],
                        |row| row.get(0),
                    )
                    .optional()?;
                let Some(internal) = internal else {
                    return Ok::<_, AppError>(None);
                };
                let (title, year, _, _) = crate::db::stremio::title_meta(conn, internal)?;
                // Season 1 is the flat list itself. For a later anime season,
                // send the proven flat number beside the real season and
                // episode so a flat-list pack can map it without pretending
                // the season is 1. Non-anime titles get no extra argument and
                // keep their exact request shape.
                let local =
                    if media_type == "series" && season != 1 && title_is_anime(conn, internal)? {
                        let seasons = resolved_season_counts(conn, internal)?;
                        Some(LocalAnime {
                            title: title.clone(),
                            year,
                            seasons,
                        })
                    } else {
                        None
                    };
                Ok(Some((internal, title, year, local)))
            })
            .await?;
        let Some((internal, title, year, local)) = details else {
            return Ok(args);
        };

        let mapping = match &local {
            Some(local) => self.anilist_mapping(internal, local).await,
            None => None,
        };

        let (flat, entry) = self
            .db
            .run(move |conn| {
                let flat = match &local {
                    Some(_) => flat_episode_for(
                        conn,
                        internal,
                        season,
                        episode,
                        mapping.as_ref().map(AnimeMapping::total),
                    )?,
                    None => None,
                };
                let entry = match (flat, &mapping) {
                    (Some(flat), Some(mapping)) => {
                        mapping.entry_for_flat(flat).map(|(entry, entry_episode)| {
                            (
                                entry.anilist_id,
                                entry.search_title(),
                                entry.season_year,
                                entry_episode,
                            )
                        })
                    }
                    _ => None,
                };
                Ok::<_, AppError>((flat, entry))
            })
            .await?;

        args["title"] = serde_json::json!(title);
        args["year"] = serde_json::json!(year);
        if let Some(flat) = flat {
            args["absoluteEpisode"] = serde_json::json!(flat);
        }
        if let Some((anilist_id, entry_title, entry_year, entry_episode)) = entry {
            // Ids stay TEXT on every boundary, the same as TMDB and IMDb.
            args["anilistId"] = serde_json::json!(anilist_id.to_string());
            args["anilistEntryTitle"] = serde_json::json!(entry_title);
            if let Some(entry_year) = entry_year {
                args["anilistEntryYear"] = serde_json::json!(entry_year);
            }
            args["anilistEntryEpisode"] = serde_json::json!(entry_episode);
            if let Some(flat) = flat {
                args["anilistFlatEpisode"] = serde_json::json!(flat);
            }
        }
        Ok(args)
    }

    /// The cached AniList map for a title, refreshed when it is stale. Every
    /// failure returns the cached rows (or None) instead of an error: a source
    /// must still load when AniList is down or slow.
    async fn anilist_mapping(&self, title_id: i64, local: &LocalAnime) -> Option<AnimeMapping> {
        let cached = self
            .db
            .run(move |conn| anime_map::load(conn, title_id))
            .await
            .ok()
            .flatten();
        let cached_mapping = cached
            .as_ref()
            .map(|map| AnimeMapping {
                entries: map.entries.clone(),
            })
            .filter(|mapping| mapping.fits(local));
        let now = db::now_secs();
        if cached_mapping.is_some()
            && cached
                .as_ref()
                .is_some_and(|map| now.saturating_sub(map.updated_at) < ANILIST_CACHE_TTL_SECS)
        {
            return cached_mapping;
        }
        let Some(client) = self.anilist.as_ref() else {
            return cached_mapping;
        };
        {
            let mut cooldown = self.anilist_cooldown.lock().await;
            if let Some(failed_at) = cooldown.get(&title_id) {
                if failed_at.elapsed() < ANILIST_RETRY_COOLDOWN {
                    return cached_mapping;
                }
            }
            cooldown.remove(&title_id);
        }
        match tokio::time::timeout(ANILIST_RESOLVE_TIMEOUT, client.resolve(local)).await {
            Ok(Some(mapping)) => {
                let entries = mapping.entries.clone();
                let _ = self
                    .db
                    .run(move |conn| anime_map::store(conn, title_id, &entries, now))
                    .await;
                Some(mapping)
            }
            Ok(None) | Err(_) => {
                self.anilist_cooldown
                    .lock()
                    .await
                    .insert(title_id, Instant::now());
                cached_mapping
            }
        }
    }

    pub async fn open(
        &self,
        extension_id: String,
        external_url: String,
    ) -> AppResult<ExtensionOpenResult> {
        let trimmed = external_url.trim().to_string();
        if trimmed.is_empty() || trimmed.len() > 4096 {
            return Err(AppError::validation("That link is not valid."));
        }
        let row = self
            .db
            .run(move |conn| db::extensions::get(conn, MAINTENANCE_TENANT_ID, &extension_id))
            .await?
            .ok_or_else(|| AppError::not_found("That extension is not installed."))?;
        if !row.enabled {
            return Err(AppError::extension_disabled());
        }
        if row.trust != "builtin" && row.trust != "community" {
            return Err(AppError::extension_untrusted());
        }
        let url = crate::ext::net::public_https_url(&trimmed)
            .ok_or_else(|| AppError::extension_denied("That link is not a public https link."))?;
        let display = url.host_str().unwrap_or_default().to_string();
        if display.is_empty() {
            return Err(AppError::extension_invalid("That link has no host."));
        }
        Ok(ExtensionOpenResult {
            url: url.to_string(),
            display_host: display,
        })
    }

    /// The web-surface form of `open`. The page never names a URL: it hands
    /// back the extension id and the index of one `embeds` row from its
    /// `pstream.resolve` answer, and Rust re-runs that resolve in the
    /// caller's tenant and picks the row itself. The row lookup binds the
    /// tenant in the same statement, so a cross-tenant id answers exactly
    /// like an unknown one. The picked link must pass the desktop public
    /// https rule plus the token-free query and fragment scan. Only the
    /// validated URL and its host leave here; no header, storage value or
    /// local path ever does. The caller passes resolve arguments built from
    /// ids, a media type and page numbers only.
    pub async fn open_link_scoped(
        &self,
        scope: Scope,
        extension_id: String,
        embed_index: usize,
        args: Value,
    ) -> AppResult<ExtensionOpenResult> {
        let id = extension_id.clone();
        self.db
            .run(move |conn| {
                let row = crate::db::scoped::extension_get(conn, scope, &id)?
                    .ok_or_else(|| AppError::not_found("That extension is not installed."))?;
                if !row.enabled {
                    return Err(AppError::extension_disabled());
                }
                if row.trust != "builtin" && row.trust != "community" {
                    return Err(AppError::extension_untrusted());
                }
                Ok::<_, AppError>(())
            })
            .await?;
        let run = self
            .run_scoped(
                scope,
                extension_id,
                "pstream.resolve".to_string(),
                Some(args),
            )
            .await?;
        let embed = run
            .embeds
            .get(embed_index)
            .cloned()
            .ok_or_else(|| AppError::not_found("That source link is not available."))?;
        if embed.len() > 4096 {
            return Err(AppError::extension_denied(
                "That source link is not a public https link.",
            ));
        }
        let url = crate::ext::net::public_https_url(&embed).ok_or_else(|| {
            AppError::extension_denied("That source link is not a public https link.")
        })?;
        if crate::ext::net::url_has_token_param(&url) {
            return Err(AppError::extension_denied(
                "That source link is not a public https link.",
            ));
        }
        let display = url.host_str().unwrap_or_default().to_string();
        if display.is_empty() {
            return Err(AppError::extension_invalid("That source link has no host."));
        }
        Ok(ExtensionOpenResult {
            url: url.to_string(),
            display_host: display,
        })
    }

    pub async fn plan(
        &self,
        proxy: Arc<PstreamProxy>,
        input: PstreamPlanInput,
    ) -> AppResult<PlaybackPlan> {
        self.plan_in(
            proxy,
            Scope::maintenance(),
            None,
            input,
            StreamMode::Loopback,
        )
        .await
    }

    /// The web-surface plan. The extension row, storage and logs bind the
    /// caller's tenant, and a browser-facing entry is served by the
    /// authenticated same-origin route instead of the loopback listener.
    /// The caller must still pass the result through
    /// `NativePlayback::prepare_plan` before it reaches a browser: that step
    /// turns a native row into a server session and consumes its headers.
    /// The verified subject is passed on so the background season cache uses
    /// the same TMDB credential the caller's other reads use.
    pub async fn plan_scoped(
        &self,
        proxy: Arc<PstreamProxy>,
        scope: Scope,
        subject: &str,
        input: PstreamPlanInput,
    ) -> AppResult<PlaybackPlan> {
        self.plan_in(proxy, scope, Some(subject), input, StreamMode::SameOrigin)
            .await
    }

    async fn plan_in(
        &self,
        proxy: Arc<PstreamProxy>,
        scope: Scope,
        subject: Option<&str>,
        input: PstreamPlanInput,
        mode: StreamMode,
    ) -> AppResult<PlaybackPlan> {
        let PlanKeys {
            extension_id,
            media_type,
            season,
            episode,
            stream_index: index,
            embed_index: embed,
            start_position_sec: start,
        } = validate_plan_input(&input)?;
        let tmdb_id = input.tmdb_id;
        let package = self
            .db
            .run({
                let extension_id = extension_id.clone();
                move |conn| {
                    let row = crate::db::scoped::extension_get(conn, scope, &extension_id)?
                        .ok_or_else(|| AppError::not_found("That extension is not installed."))?;
                    if !row.enabled {
                        return Err(AppError::extension_disabled());
                    }
                    if row.trust != "builtin" && row.trust != "community" {
                        return Err(AppError::extension_untrusted());
                    }
                    row.manifest().map(|manifest| (row.name.clone(), manifest))
                }
            })
            .await?;
        let (extension_name, manifest) = package;
        if !manifest.capabilities().contains(&"pstream") {
            return Err(AppError::extension_denied(
                "That extension has no pstream capability.",
            ));
        }
        if manifest.api_version != "1.1" {
            return Err(AppError::extension_denied("Pstream needs apiVersion 1.1."));
        }
        let tmdb_kind = tmdb_kind_for(&media_type).to_string();
        let media_type_for_rows = media_type.clone();
        let resolved = self
            .db
            .run(move |conn| {
                use rusqlite::OptionalExtension;
                let tmdb_text = tmdb_id.to_string();
                let internal: Option<i64> = conn
                    .query_row(
                        "SELECT title_id FROM external_ids
                          WHERE source = 'tmdb' AND external_id = ?1 AND kind = ?2 LIMIT 1",
                        rusqlite::params![tmdb_text, tmdb_kind],
                        |row| row.get(0),
                    )
                    .optional()?;
                let internal = internal.ok_or_else(|| {
                    AppError::not_found("That title is not in the local catalogue yet.")
                })?;
                let boundary = crate::db::stremio::boundary_id_for_title(conn, internal)?;
                let (title, year, runtime_min, _) = crate::db::stremio::title_meta(conn, internal)?;
                let episode_row = match (&media_type_for_rows as &str, season, episode) {
                    ("series", s, e) => crate::db::stremio::episode_row_for(conn, internal, s, e)?,
                    _ => None,
                };
                let imdb = crate::db::stremio::imdb_id_for_title(conn, internal)?;
                Ok::<_, AppError>((
                    internal,
                    boundary,
                    title,
                    year,
                    runtime_min * 60,
                    episode_row,
                    imdb,
                ))
            })
            .await?;
        let (internal_id, boundary, title, year, runtime_sec, episode_row, imdb) = resolved;
        // A series plan names the episode in the player header. If a source
        // answers with another episode, the mismatch is visible immediately.
        let display_title = pstream_display_title(&title, &media_type, season, episode);
        // Extension titles often have no cached episodes, which leaves Up next
        // empty. Fill the one season this plan needs without holding the plan.
        self.ensure_season_episodes(subject, tmdb_id, &media_type, season)
            .await;
        let episode_id = episode_row.map(|(id, _)| id).unwrap_or(0);
        let mut args = serde_json::json!({
            "tmdbId": tmdb_id,
            "type": media_type,
            "title": title,
            "year": year,
        });
        if media_type == "series" {
            args["season"] = serde_json::json!(season);
            args["episode"] = serde_json::json!(episode);
        }
        if let Some(imdb) = imdb {
            args["imdbId"] = serde_json::json!(imdb);
        }
        let run = self
            .run_scoped(
                scope,
                extension_id.clone(),
                "pstream.resolve".to_string(),
                Some(args.clone()),
            )
            .await?;
        // Second stage. A P-Stream family source usually returns embed links
        // rather than a file, so an embed index resolves that link through the
        // package's optional `pstream.embed`. The WebView sends an index; the
        // URL comes from the resolve result Rust just read.
        let embedded = match embed {
            Some(embed_index) => {
                let url = run
                    .embeds
                    .get(embed_index)
                    .ok_or_else(|| AppError::validation("That source link index is not valid."))?;
                let resolver_id = run
                    .embed_resolvers
                    .get(embed_index)
                    .and_then(|id| id.as_deref())
                    .unwrap_or(&extension_id)
                    .to_string();
                let mut embed_args = args.clone();
                embed_args["url"] = serde_json::json!(url);
                Some(
                    self.run_scoped(
                        scope,
                        resolver_id,
                        "pstream.embed".to_string(),
                        Some(embed_args),
                    )
                    .await?,
                )
            }
            None => None,
        };
        let resolved: &[PstreamStream] = match &embedded {
            Some(result) => &result.pstreams,
            None => &run.pstreams,
        };
        // A stored index can outlive the resolve that produced it, for one
        // example when a package lists fewer files on the next call. The
        // first row is the package's own first choice, so it is the honest
        // fallback. An empty answer is a real failure and is named as one.
        let picked_index = if index < resolved.len() { index } else { 0 };
        let picked = resolved.get(picked_index).ok_or_else(|| {
            AppError::validation("The source did not return a playable file for this title.")
        })?;
        let parsed = reqwest::Url::parse(&picked.url)
            .map_err(|_| AppError::playback_rejected("That stream link is not valid."))?;
        if parsed.to_string().len() > 2048 {
            return Err(AppError::playback_rejected("That stream link is too long."));
        }
        let declared = picked.kind;
        let probe_kind = match declared {
            StreamKind::Mp4 => ProbeKind::Mp4,
            StreamKind::Hls => ProbeKind::Hls,
        };
        let headers: Vec<(String, String)> = picked
            .headers
            .iter()
            .map(|header| (header.name.clone(), header.value.clone()))
            .collect();
        // The proxy may leave an entry's origin only for the origins this
        // package declared. The rules come from the installed manifest, never
        // from the request.
        let media_origins = manifest.allowed_rules()?;
        // A fresh verify answer already carries the bounded sniff for this row.
        // Reuse it so opening a checked source does not fetch its prefix twice.
        let cached_hint = {
            let cache = self.verify_cache.lock().await;
            cache
                .get(&(
                    scope.tenant_id,
                    extension_id.clone(),
                    tmdb_id,
                    media_type.clone(),
                    season,
                    episode,
                ))
                .filter(|entry| entry.fetched_at.elapsed() < VERIFY_CACHE_TTL)
                .and_then(|entry| {
                    entry
                        .result
                        .results
                        .iter()
                        .find(|row| row.index == picked_index)
                })
                .map(|row| row.format.clone())
                .filter(|hint| hint.confidence != FormatConfidence::Unknown)
        };
        let owner = ProxyOwner {
            tenant_id: scope.tenant_id,
            extension_id: extension_id.clone(),
        };
        let needs_proxy_before = picked.needs_proxy || !headers.is_empty();
        let mut entry_id = if needs_proxy_before {
            Some(match mode {
                StreamMode::Loopback => proxy.register_with_origins(
                    parsed.clone(),
                    headers.clone(),
                    media_origins.clone(),
                )?,
                StreamMode::SameOrigin => proxy.register_owned(
                    owner.clone(),
                    parsed.clone(),
                    headers.clone(),
                    media_origins.clone(),
                )?,
            })
        } else {
            None
        };
        let hint = if let Some(hint) = cached_hint {
            hint
        } else if let Some(id) = &entry_id {
            proxy
                .peek_format(PeekTarget::Proxy(id), probe_kind, FORMAT_PEEK_TIMEOUT)
                .await
        } else {
            proxy
                .peek_format(PeekTarget::Direct(&parsed), probe_kind, FORMAT_PEEK_TIMEOUT)
                .await
        };
        let playback_kind = playback_kind_for(declared, &hint);
        let decoder = decoder_for(playback_kind, &hint);
        let mut plan_headers: Vec<PlaybackHeader> = Vec::new();
        if decoder == PlaybackDecoder::Native {
            match mode {
                StreamMode::Loopback => {
                    if entry_id.is_none() {
                        // mpv only receives loopback URLs, so a native row is
                        // always proxied. A pack's own user agent wins; a
                        // headerless row looks like the browser that would
                        // have fetched it.
                        let mut native_headers = headers.clone();
                        if !native_headers
                            .iter()
                            .any(|(name, _)| name.eq_ignore_ascii_case("user-agent"))
                        {
                            native_headers
                                .push(("user-agent".to_string(), BROWSER_USER_AGENT.to_string()));
                        }
                        entry_id = Some(proxy.register_with_origins(
                            parsed.clone(),
                            native_headers,
                            media_origins.clone(),
                        )?);
                    }
                }
                StreamMode::SameOrigin => {
                    // mpv fetches the upstream itself on the server. The
                    // browser entry is not used, and the stored headers stay
                    // in the plan only until prepare_plan rewrites it.
                    entry_id = None;
                    plan_headers = headers
                        .iter()
                        .map(|(name, value)| PlaybackHeader {
                            name: name.clone(),
                            value: value.clone(),
                        })
                        .collect();
                }
            }
        }
        let stream_url = match (&entry_id, mode) {
            (Some(id), StreamMode::Loopback) => proxy.proxy_url_for(id).await?,
            (Some(id), StreamMode::SameOrigin) => proxy.scoped_url_for(&owner, id).await?,
            (None, _) => parsed.to_string(),
        };
        let via_proxy = entry_id.is_some();
        let mut subtitles: Vec<PlaybackSubtitle> = Vec::new();
        // Row validation already caps captions at 20. Keep every one the source
        // supplied: the picker counts them all, and a fixed lower cap here made
        // the player attach fewer tracks than it advertised.
        for (caption_index, caption) in picked.captions.iter().enumerate() {
            let Ok(caption_url) = reqwest::Url::parse(&caption.url) else {
                continue;
            };
            let caption_proxy = match mode {
                StreamMode::Loopback => {
                    let Ok(caption_id) = proxy.register_with_origins(
                        caption_url,
                        headers.clone(),
                        media_origins.clone(),
                    ) else {
                        continue;
                    };
                    let Ok(url) = proxy.proxy_url_for(&caption_id).await else {
                        continue;
                    };
                    url
                }
                StreamMode::SameOrigin => {
                    let Ok(caption_id) = proxy.register_owned(
                        owner.clone(),
                        caption_url,
                        headers.clone(),
                        media_origins.clone(),
                    ) else {
                        continue;
                    };
                    let Ok(url) = proxy.scoped_url_for(&owner, &caption_id).await else {
                        continue;
                    };
                    url
                }
            };
            let language = if caption.lang.trim().is_empty() {
                "und".to_string()
            } else {
                caption.lang.trim().to_ascii_lowercase()
            };
            let label = if caption.label.trim().is_empty() {
                if language == "und" {
                    "Subtitles".to_string()
                } else {
                    language.clone()
                }
            } else {
                caption.label.trim().chars().take(64).collect::<String>()
            };
            subtitles.push(PlaybackSubtitle {
                id: format!("pstream-{picked_index}-{caption_index}"),
                language,
                label,
                url: caption_proxy,
                burn_in: false,
            });
        }
        let duration_sec = episode_row.map(|(_, secs)| secs).unwrap_or(runtime_sec);
        let stored =
            self.db
                .run(move |conn| {
                    use rusqlite::OptionalExtension;
                    let stored: Option<(i64, i64, i64)> = conn
                        .query_row(
                            "SELECT position_sec, duration_sec, completed FROM playback_state
                          WHERE tenant_id = ?1 AND title_id = ?2 AND episode_id = ?3",
                            rusqlite::params![scope.tenant_id, internal_id, episode_id],
                            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                        )
                        .optional()?;
                    Ok::<_, AppError>(stored.map(|(position, duration, completed)| {
                        (position, duration, completed == 1)
                    }))
                })
                .await?;
        let resume_position_sec = match start {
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
            None => stored.and_then(|(position, duration, completed)| {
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
        let resume_position_sec = resume_position_sec.filter(|value| *value > 0);
        let kind_label = match playback_kind {
            PlaybackKind::Mp4 => "MP4",
            PlaybackKind::Webm => "WebM",
            PlaybackKind::Hls => "HLS",
            PlaybackKind::Mkv => "MKV",
        };
        let variant_label = if via_proxy {
            format!("{kind_label} via proxy")
        } else {
            format!("{kind_label} source")
        };
        let variant_id = format!("pstream-{picked_index}");
        let variant = PlaybackVariant {
            id: variant_id.clone(),
            label: variant_label,
            url: stream_url.clone(),
            kind: playback_kind,
            decoder,
            format: Some(hint),
            native_session_id: None,
            height: None,
            bitrate: None,
        };
        let source_page = match embed {
            Some(embed_index) => run.embeds.get(embed_index).cloned().unwrap_or_default(),
            None => run.embeds.first().cloned().unwrap_or_default(),
        };
        let item_id = format!("pstream:{tmdb_id}:{media_type}:{season}:{episode}:{picked_index}");
        Ok(PlaybackPlan {
            title_id: boundary,
            title: display_title,
            year,
            url: stream_url,
            kind: playback_kind,
            variants: vec![variant],
            default_variant_id: variant_id,
            duration_sec,
            poster: String::new(),
            subtitles,
            headers: plan_headers,
            license_label: format!("{extension_name} Pstream stream"),
            license_url: String::new(),
            source_page,
            source_name: extension_id,
            play_session_id: None,
            media_source_id: None,
            item_id: Some(item_id),
            server_id: None,
            resume_position_sec,
        })
    }

    /// Re-run the package's resolve from ids alone, then probe every file row
    /// server side. The page never names a URL, a header or a probe target.
    pub async fn verify(
        &self,
        proxy: Arc<PstreamProxy>,
        input: ExtVerifyInput,
    ) -> AppResult<ExtVerifyResult> {
        self.verify_in(proxy, Scope::maintenance(), input).await
    }

    /// The web-surface verify. The extension row, package storage and logs
    /// bind the caller's tenant, and the cache key carries that tenant so a
    /// probe answer is never read across tenants. The page supplies ids only;
    /// every URL and header comes from the package's own resolve output.
    pub async fn verify_scoped(
        &self,
        proxy: Arc<PstreamProxy>,
        scope: Scope,
        input: ExtVerifyInput,
    ) -> AppResult<ExtVerifyResult> {
        self.verify_in(proxy, scope, input).await
    }

    async fn verify_in(
        &self,
        proxy: Arc<PstreamProxy>,
        scope: Scope,
        input: ExtVerifyInput,
    ) -> AppResult<ExtVerifyResult> {
        let extension_id = input.extension_id.trim().to_string();
        if extension_id.is_empty() || extension_id.len() > 128 {
            return Err(AppError::validation("That extension id is not valid."));
        }
        let media_type = input.media_type.trim().to_string();
        let key = (
            scope.tenant_id,
            extension_id.clone(),
            input.tmdb_id,
            media_type.clone(),
            input.season.unwrap_or_default(),
            input.episode.unwrap_or_default(),
        );
        let args = serde_json::json!({
            "tmdbId": input.tmdb_id,
            "type": media_type,
            "season": input.season,
            "episode": input.episode,
            "imdbId": input.imdb_id,
        });
        normalize_pstream_args(&args)?;
        let id = extension_id.clone();
        self.db
            .run(move |conn| -> AppResult<()> {
                let row = crate::db::scoped::extension_get(conn, scope, &id)?
                    .ok_or_else(|| AppError::not_found("That extension is not installed."))?;
                if !row.enabled {
                    return Err(AppError::extension_disabled());
                }
                if row.trust != "builtin" && row.trust != "community" {
                    return Err(AppError::extension_untrusted());
                }
                let manifest = row.manifest()?;
                if !manifest.capabilities().contains(&"pstream") {
                    return Err(AppError::extension_denied(
                        "That extension has no pstream capability.",
                    ));
                }
                if manifest.api_version != "1.1" {
                    return Err(AppError::extension_denied("Pstream needs apiVersion 1.1."));
                }
                Ok(())
            })
            .await?;
        let run = self
            .run_scoped(
                scope,
                extension_id,
                "pstream.resolve".to_string(),
                Some(args),
            )
            .await?;
        let targets = run
            .pstreams
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let (kind, probe_kind) = match row.kind {
                    crate::ext::manifest::StreamKind::Mp4 => ("mp4".to_string(), ProbeKind::Mp4),
                    crate::ext::manifest::StreamKind::Hls => ("hls".to_string(), ProbeKind::Hls),
                };
                let headers: Vec<(String, String)> = row
                    .headers
                    .iter()
                    .map(|header| (header.name.clone(), header.value.clone()))
                    .collect();
                let parsed = Url::parse(&row.url)
                    .ok()
                    .filter(|url| url.to_string().len() <= 2048);
                let needs_proxy = row.needs_proxy || !headers.is_empty();
                ProbeTarget {
                    index,
                    kind,
                    url: parsed,
                    headers,
                    needs_proxy,
                    probe_kind,
                }
            })
            .collect();
        Ok(verify_targets(
            &self.verify_cache,
            key,
            &proxy,
            targets,
            VERIFY_PER_ROW_TIMEOUT,
            VERIFY_TOTAL_BUDGET,
            VERIFY_CONCURRENCY,
        )
        .await)
    }

    pub async fn progress(&self, input: PstreamProgressInput) -> AppResult<ProgressSummary> {
        self.progress_in(Scope::maintenance(), None, input).await
    }

    /// The web-surface progress write. The extension row and every playback,
    /// history and library row bind the caller's tenant, so another tenant's
    /// extension answers not found and nothing lands in a tenant the caller
    /// cannot see. The verified subject is passed on for the background season
    /// cache.
    pub async fn progress_scoped(
        &self,
        scope: Scope,
        subject: &str,
        input: PstreamProgressInput,
    ) -> AppResult<ProgressSummary> {
        self.progress_in(scope, Some(subject), input).await
    }

    async fn progress_in(
        &self,
        scope: Scope,
        subject: Option<&str>,
        input: PstreamProgressInput,
    ) -> AppResult<ProgressSummary> {
        let (extension_id, event, season, episode) = validate_progress_input(&input)?;
        let tmdb_id = input.tmdb_id;
        let media_type = input.media_type.trim().to_string();
        let _paused = input.paused;
        let position = input.position_sec.clamp(0, 100 * 60 * 60);
        let duration = input.duration_sec.clamp(0, 100 * 60 * 60);
        let played_hint =
            duration > 0 && position.saturating_mul(100) >= duration.saturating_mul(90);
        self.ensure_season_episodes(subject, tmdb_id, &media_type, season)
            .await;
        let db = self.db.clone();
        db.run(move |conn| {
            use rusqlite::OptionalExtension;
            let tmdb_kind = tmdb_kind_for(&media_type).to_string();
            let tmdb_text = tmdb_id.to_string();
            let internal: Option<i64> = conn
                .query_row(
                    "SELECT title_id FROM external_ids
                      WHERE source = 'tmdb' AND external_id = ?1 AND kind = ?2 LIMIT 1",
                    rusqlite::params![tmdb_text, tmdb_kind],
                    |row| row.get(0),
                )
                .optional()?;
            let internal = internal.ok_or_else(|| {
                AppError::not_found("That title is not in the local catalogue yet.")
            })?;
            // The extension id must belong to the caller's tenant before any
            // progress is written for it. Another tenant's row answers the
            // same not found as an unknown id.
            crate::db::scoped::extension_get(conn, scope, &extension_id)?
                .ok_or_else(|| AppError::not_found("That extension is not installed."))?;
            let episode_id = if media_type == "series" {
                crate::db::stremio::episode_row_for(conn, internal, season, episode)?
                    .map(|(id, _)| id)
                    .unwrap_or(0)
            } else {
                0
            };
            let completed = if event == "stopped" && played_hint {
                Some(true)
            } else {
                None
            };
            crate::db::scoped::extension_progress_set(
                conn,
                scope,
                crate::db::stremio::ProgressWrite {
                    title_id: internal,
                    episode_id,
                    position_sec: position,
                    duration_sec: duration,
                    completed,
                    source_id: &extension_id,
                },
            )
        })
        .await
    }

    /// Fetch one season's episodes when an extension plan or progress write is
    /// the first one to notice the gap. The fetch runs in the background: a
    /// slow or offline TMDB never delays or fails playback.
    ///
    /// The subject is the verified caller when the web surface is the origin
    /// of the write. Its own stored TMDB key is used first, exactly as
    /// `AppState::tmdb_for` does, and the deployment default is only a
    /// fallback when the subject has no own entry. The maintenance paths have
    /// no subject and keep the deployment default.
    async fn ensure_season_episodes(
        &self,
        subject: Option<&str>,
        tmdb_id: i64,
        media_type: &str,
        season: i64,
    ) {
        if media_type != "series" {
            return;
        }
        if !(0..=99).contains(&season) {
            return;
        }
        if !self.season_fetches.lock().await.insert((tmdb_id, season)) {
            return;
        }
        let db = self.db.clone();
        let test_credential = self.tmdb_credential.clone();
        let subject = subject.map(str::to_string);
        tokio::spawn(async move {
            let credential = match test_credential {
                Some(credential) => Some(credential),
                None => {
                    tokio::task::spawn_blocking(move || season_tmdb_credential(subject.as_deref()))
                        .await
                        .unwrap_or_default()
                }
            };
            let result = refresh_season_episodes(&db, credential, tmdb_id, season).await;
            if let Err(error) = result {
                tracing::warn!(
                    code = error.code.as_str(),
                    "extension season episode cache refresh failed"
                );
            }
        });
    }

    async fn extension_lock(&self, scope: Scope, id: &str) -> Arc<Mutex<()>> {
        let key = format!("{}:{id}", scope.tenant_id);
        let mut locks = self.locks.lock().await;
        locks
            .entry(key)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }
}

/// One season per call. The TMDB service is built here so the extension host
/// keeps using the same cached season path as the catalogue command.
async fn refresh_season_episodes(
    db: &Db,
    credential: Option<Credential>,
    tmdb_id: i64,
    season: i64,
) -> AppResult<()> {
    let tmdb_text = tmdb_id.to_string();
    let kind = tmdb_kind_for("series").to_string();
    let internal = db
        .run(move |conn| {
            use rusqlite::OptionalExtension;
            conn.query_row(
                "SELECT title_id FROM external_ids
                  WHERE source = 'tmdb' AND external_id = ?1 AND kind = ?2 LIMIT 1",
                rusqlite::params![tmdb_text, kind],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(AppError::from)
        })
        .await?;
    let Some(internal) = internal else {
        return Ok(());
    };
    let cached = db
        .run(move |conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM episodes WHERE title_id = ?1 AND season_number = ?2",
                rusqlite::params![internal, season],
                |row| row.get::<_, i64>(0),
            )
            .map_err(AppError::from)
        })
        .await?;
    if cached > 0 {
        return Ok(());
    }
    let language = db
        .run(|conn| Ok(db::settings::load(conn)?.language))
        .await?;
    let Some(tmdb) = TmdbService::new(db.clone(), env!("CARGO_PKG_VERSION"), credential).ok()
    else {
        return Ok(());
    };
    let fetched = tmdb.season(tmdb_id, season, &language).await?;
    let season_detail = fetched.value;
    db.run(move |conn| crate::db::catalog::upsert_season_detail(conn, internal, &season_detail))
        .await
}

/// Resolve the TMDB credential for one background season fetch. The rule
/// matches `AppState::tmdb_for`: the subject's own stored key first, the
/// deployment default only when the subject has no own entry. A stored key
/// that no longer parses yields no credential instead of borrowing the
/// default, and no key value is ever logged.
fn season_tmdb_credential(subject: Option<&str>) -> Option<Credential> {
    let subject_key = match subject {
        Some(subject) => match read_tmdb_key_for_subject(subject) {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!(
                    code = error.code.as_str(),
                    "TMDB key lookup failed for the season cache"
                );
                return None;
            }
        },
        None => None,
    };
    let deployment_key = read_tmdb_key().ok().flatten();
    choose_tmdb_credential(subject_key.as_deref(), deployment_key.as_deref())
}

/// The precedence rule on its own, kept out of the secret store so it is
/// tested directly.
fn choose_tmdb_credential(
    subject_key: Option<&str>,
    deployment_key: Option<&str>,
) -> Option<Credential> {
    match subject_key {
        Some(raw) => match Credential::from_key(raw) {
            Ok(credential) => Some(credential),
            Err(error) => {
                tracing::warn!(
                    code = error.code.as_str(),
                    "stored TMDB key for this subject is not usable"
                );
                None
            }
        },
        None => deployment_key.and_then(|raw| Credential::from_key(raw).ok()),
    }
}

/// One cache lookup per picker resolve. The key leaves out the IMDb id on
/// purpose: season and episode already identify the title row being checked.
async fn verify_targets(
    cache: &Mutex<HashMap<VerifyKey, CachedVerify>>,
    key: VerifyKey,
    proxy: &Arc<PstreamProxy>,
    targets: Vec<ProbeTarget>,
    per_row: Duration,
    total: Duration,
    concurrency: usize,
) -> ExtVerifyResult {
    {
        let guard = cache.lock().await;
        if let Some(entry) = guard.get(&key) {
            if entry.fetched_at.elapsed() < VERIFY_CACHE_TTL {
                return entry.result.clone();
            }
        }
    }
    let result = probe_targets(proxy, targets, per_row, total, concurrency).await;
    let mut guard = cache.lock().await;
    guard.remove(&key);
    // A row that was not verified in time must be tried again on the next
    // open. Caching an unknown answer would keep it from ever being proven.
    if result
        .results
        .iter()
        .any(|row| verify_state(row) == VerifyState::Unknown)
    {
        return result;
    }
    guard.insert(
        key,
        CachedVerify {
            result: result.clone(),
            fetched_at: Instant::now(),
        },
    );
    result
}

/// Four probes at a time, eight seconds each. The twelve second budget only
/// stops new probes from starting: a row is checked as soon as a worker is
/// free, and its answer is written to the result the moment it settles. Rows
/// that never start are unknown, never dead. Completed answers are never
/// discarded by a budget boundary.
async fn probe_targets(
    proxy: &Arc<PstreamProxy>,
    targets: Vec<ProbeTarget>,
    per_row: Duration,
    total: Duration,
    concurrency: usize,
) -> ExtVerifyResult {
    let kinds: HashMap<usize, String> = targets
        .iter()
        .map(|target| (target.index, target.kind.clone()))
        .collect();
    let started = Instant::now();
    let probes = targets.into_iter().map(|target| {
        let proxy = Arc::clone(proxy);
        async move {
            let mut outcome = if started.elapsed() >= total {
                crate::ext::pstream_proxy::ProbeOutcome::unknown("budget")
            } else {
                match target.url {
                    Some(url) => {
                        // The probe uses the same loopback path as the player
                        // when the row carries headers. A headered row that is
                        // skipped here stays unknown and can be selected first,
                        // which is how a dead server reached Play. One probe is
                        // cheaper than a dead end.
                        proxy
                            .probe(
                                &url,
                                &target.headers,
                                target.needs_proxy,
                                target.probe_kind,
                                per_row,
                            )
                            .await
                    }
                    None => crate::ext::pstream_proxy::ProbeOutcome::dead("invalid row"),
                }
            };
            // A proxied row that answers 404 is gone. Any other proxied
            // failure can be a challenge or a rate limit, so it stays unknown
            // and the player may still try it. This is the same honesty as a
            // slow probe: not proven dead is not dead.
            if target.needs_proxy
                && outcome.state == crate::ext::pstream_proxy::ProbeState::Dead
                && outcome.detail.as_deref() != Some("status 404")
            {
                outcome = crate::ext::pstream_proxy::ProbeOutcome::unknown("proxy");
            }
            (target.index, outcome)
        }
    });
    let mut running = futures_util::stream::iter(probes).buffer_unordered(concurrency);
    let mut rows: Vec<ExtVerifyRow> = Vec::new();
    while let Some((index, outcome)) = running.next().await {
        let alive = outcome.is_alive();
        let detail = if outcome.state == crate::ext::pstream_proxy::ProbeState::Unknown {
            Some(VERIFY_UNKNOWN_DETAIL.to_string())
        } else {
            outcome.detail
        };
        let declared = match kinds.get(&index).map(String::as_str) {
            Some("hls") => StreamKind::Hls,
            _ => StreamKind::Mp4,
        };
        let format = outcome.format;
        let playback_kind = playback_kind_for(declared, &format);
        rows.push(ExtVerifyRow {
            index,
            kind: kinds.get(&index).cloned().unwrap_or_default(),
            alive,
            detail,
            decoder: decoder_for(playback_kind, &format),
            format,
        });
    }
    rows.sort_by_key(|row| row.index);
    ExtVerifyResult {
        results: rows,
        verified_at: db::now_secs(),
    }
}

fn normalize_args(op: ExtensionOp, args: Option<Value>) -> AppResult<Value> {
    let args = args.unwrap_or_else(|| Value::Object(Default::default()));
    if !args.is_object() {
        return Err(AppError::validation(
            "Extension arguments must be a JSON object.",
        ));
    }
    match op {
        ExtensionOp::CatalogSearch => {
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if query.len() > MAX_QUERY_BYTES {
                return Err(AppError::validation("The search query is too long."));
            }
        }
        ExtensionOp::MetadataGet | ExtensionOp::StreamResolve => {
            let id = args.get("id").and_then(Value::as_str).unwrap_or("").trim();
            if id.is_empty() || id.len() > MAX_ARG_ID_BYTES {
                return Err(AppError::validation("A catalog item id is required."));
            }
        }
        ExtensionOp::PstreamResolve => {
            normalize_pstream_args(&args)?;
        }
        ExtensionOp::PstreamEmbed => {
            // `extension_plan` builds this from the package's own resolve
            // output. The page cannot reach this op, but the URL is still
            // checked here so a bug upstream cannot pass an arbitrary target
            // to the scraper.
            let url = args
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if url.is_empty()
                || url.len() > 2048
                || crate::ext::net::public_https_url(url).is_none()
            {
                return Err(AppError::validation(
                    "A source link must be a public https URL.",
                ));
            }
            normalize_pstream_args(&args)?;
        }
        _ => {}
    }
    Ok(args)
}

/// Whether the title is anime in the app's own sense: browsed as anime, or a
/// Japanese animation. Flat-list source packs are anime sites, so only these
/// titles get the extra flat episode argument. Every other show and every
/// movie keeps exactly the request shape it had before.
fn title_is_anime(conn: &rusqlite::Connection, title_id: i64) -> AppResult<bool> {
    use rusqlite::OptionalExtension;
    let row: Option<(String, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT kind, original_language, metadata_json FROM titles WHERE id = ?1",
            [title_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((kind, language, metadata)) = row else {
        return Ok(false);
    };
    if kind == "anime" {
        return Ok(true);
    }
    if !language
        .as_deref()
        .is_some_and(|value| value.eq_ignore_ascii_case("ja"))
    {
        return Ok(false);
    }
    let Some(metadata) = metadata else {
        return Ok(false);
    };
    let Ok(value) = serde_json::from_str::<Value>(&metadata) else {
        return Ok(false);
    };
    Ok(value
        .get("genres")
        .and_then(Value::as_array)
        .is_some_and(|genres| {
            genres.iter().any(|genre| {
                genre
                    .as_str()
                    .is_some_and(|name| name.eq_ignore_ascii_case("Animation"))
            })
        }))
}

/// Resolve the anime flag for one pstream run from the local catalogue. The
/// page supplies a TMDB id, never a kind, so this is the only place that can
/// answer it without a second request.
fn pstream_args_anime(db: &Db, args: &Value) -> bool {
    let tmdb_id = args.get("tmdbId").and_then(Value::as_u64).unwrap_or(0);
    let media_type = args.get("type").and_then(Value::as_str).unwrap_or("");
    if tmdb_id == 0 || (media_type != "movie" && media_type != "series") {
        return false;
    }
    let kind = tmdb_kind_for(media_type).to_string();
    let tmdb_text = tmdb_id.to_string();
    db.with_conn(|conn| {
        use rusqlite::OptionalExtension;
        let internal: Option<i64> = conn
            .query_row(
                "SELECT title_id FROM external_ids
                  WHERE source = 'tmdb' AND external_id = ?1 AND kind = ?2 LIMIT 1",
                rusqlite::params![tmdb_text, kind],
                |row| row.get(0),
            )
            .optional()?;
        match internal {
            Some(title_id) => title_is_anime(conn, title_id),
            None => Ok(false),
        }
    })
    .unwrap_or(false)
}

/// Season rows for the flat list, in season order. Season 0 specials are
/// excluded everywhere: they are not part of the source's flat list.
fn season_rows(conn: &rusqlite::Connection, title_id: i64) -> AppResult<Vec<(i64, Option<i64>)>> {
    let mut statement = conn.prepare(
        "SELECT season_number, episode_count FROM seasons
          WHERE title_id = ?1 AND season_number > 0
          ORDER BY season_number ASC",
    )?;
    let rows = statement.query_map([title_id], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, Option<i64>>(1)?))
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// One count per season for the flat total. A missing count is read from the
/// cached episode rows; a zero stays zero so an unknown total is refused
/// instead of silently shortened.
fn resolved_season_counts(conn: &rusqlite::Connection, title_id: i64) -> AppResult<Vec<i64>> {
    let mut counts = Vec::new();
    for (number, count) in season_rows(conn, title_id)? {
        let count = match count {
            Some(value) if value > 0 => value,
            _ => conn.query_row(
                "SELECT COUNT(*) FROM episodes WHERE title_id = ?1 AND season_number = ?2",
                rusqlite::params![title_id, number],
                |row| row.get::<_, i64>(0),
            )?,
        };
        counts.push(count);
    }
    Ok(counts)
}

/// The flat-list episode number for one local season and episode.
///
/// Anime sites keep one continuous episode list per entry while TMDB splits
/// the same run into seasons, so the local season number is not the source
/// number. The stored season rows decide the mapping: a season whose episodes
/// start at 1 is numbered relative to itself and is offset by the episodes
/// before it, while a season whose episodes start at the running total plus
/// one already stores absolute numbers and must not be offset again.
///
/// When no episode rows are cached, `anilist_total` (the validated end of the
/// AniList chain) separates the two readings: a candidate must be after the
/// previous season, inside this season's block and inside the chain. Exactly
/// one candidate has to qualify. Anything else is ambiguous and returns None,
/// so no pack is asked for a guessed episode.
fn flat_episode_for(
    conn: &rusqlite::Connection,
    title_id: i64,
    season: i64,
    episode: i64,
    anilist_total: Option<i64>,
) -> AppResult<Option<i64>> {
    if season < 1 || episode < 1 {
        return Ok(None);
    }
    let seasons = season_rows(conn, title_id)?;
    let Some((_, requested_count)) = seasons.iter().find(|(number, _)| *number == season) else {
        return Ok(None);
    };
    let requested_count = *requested_count;
    let mut prior = 0i64;
    for (number, count) in &seasons {
        if *number >= season {
            break;
        }
        let count = match count {
            Some(value) if *value > 0 => *value,
            _ => conn.query_row(
                "SELECT COUNT(*) FROM episodes WHERE title_id = ?1 AND season_number = ?2",
                rusqlite::params![title_id, number],
                |row| row.get::<_, i64>(0),
            )?,
        };
        if count <= 0 {
            return Ok(None);
        }
        prior += count;
    }
    let (rows, first): (i64, Option<i64>) = conn.query_row(
        "SELECT COUNT(*), MIN(episode_number) FROM episodes
          WHERE title_id = ?1 AND season_number = ?2",
        rusqlite::params![title_id, season],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let flat = if rows > 0 {
        match first {
            // Relative rows: the season restarts at 1.
            Some(1) => {
                if requested_count.is_some_and(|count| episode > count) {
                    return Ok(None);
                }
                prior + episode
            }
            // Absolute rows: the season continues the running total.
            Some(start) if start == prior + 1 => {
                let exists: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM episodes
                      WHERE title_id = ?1 AND season_number = ?2 AND episode_number = ?3",
                    rusqlite::params![title_id, season, episode],
                    |row| row.get(0),
                )?;
                if exists == 0 {
                    return Ok(None);
                }
                episode
            }
            _ => return Ok(None),
        }
    } else if prior == 0 {
        // Season 1: the local list is the flat list.
        episode
    } else if let Some(total) = anilist_total {
        // No rows cached, but AniList knows where the chain ends. Accept the
        // relative reading (prior + episode) and the absolute reading
        // (episode) only when each is strictly after the previous season,
        // inside this season's episode count and inside the chain total.
        let mut candidates: Vec<i64> = Vec::new();
        let relative = prior + episode;
        if requested_count.is_none_or(|count| count <= 0 || episode <= count)
            && relative > prior
            && relative <= total
        {
            candidates.push(relative);
        }
        let absolute = episode;
        if absolute > prior
            && requested_count.is_none_or(|count| count <= 0 || absolute <= prior + count)
            && absolute <= total
            && !candidates.contains(&absolute)
        {
            candidates.push(absolute);
        }
        if candidates.len() != 1 {
            return Ok(None);
        }
        candidates[0]
    } else if requested_count.is_some_and(|count| episode > count) {
        // No rows cached, but the number cannot be relative to this season.
        episode
    } else {
        // No rows cached and the number could be either numbering. Refuse.
        return Ok(None);
    };
    if !(1..=MAX_EPISODE_NUMBER).contains(&flat) {
        return Ok(None);
    }
    Ok(Some(flat))
}

fn normalize_pstream_args(args: &Value) -> AppResult<()> {
    let tmdb_id = args.get("tmdbId").and_then(Value::as_u64).unwrap_or(0);
    if tmdb_id == 0 || tmdb_id > 100_000_000 {
        return Err(AppError::validation("A TMDB id is required."));
    }
    let kind = args
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if kind != "movie" && kind != "series" {
        return Err(AppError::validation(
            "A type of movie or series is required.",
        ));
    }
    let season = args.get("season").and_then(Value::as_i64);
    let episode = args.get("episode").and_then(Value::as_i64);
    if kind == "movie" {
        if let Some(s) = season {
            if s != 0 {
                return Err(AppError::validation("A film takes no season."));
            }
        }
        if let Some(e) = episode {
            if e != 0 {
                return Err(AppError::validation("A film takes no episode."));
            }
        }
    } else {
        let s = season.ok_or_else(|| AppError::validation("A series needs a season number."))?;
        let e = episode.ok_or_else(|| AppError::validation("A series needs an episode number."))?;
        if !(0..=99).contains(&s) {
            return Err(AppError::validation("A season must be 0 to 99."));
        }
        if !(1..=MAX_EPISODE_NUMBER).contains(&e) {
            return Err(AppError::validation(format!(
                "An episode must be 1 to {MAX_EPISODE_NUMBER}."
            )));
        }
    }
    if let Some(imdb) = args.get("imdbId") {
        if !imdb.is_null() {
            let raw = imdb
                .as_str()
                .ok_or_else(|| AppError::validation("An IMDb id must be text."))?;
            check_imdb_id(raw)?;
        }
    }
    Ok(())
}

fn check_imdb_id(raw: &str) -> AppResult<()> {
    let trimmed = raw.trim();
    if trimmed.len() < 3 || trimmed.len() > 32 {
        return Err(AppError::validation("That IMDb id is not usable."));
    }
    let (prefix, digits) = trimmed.split_at(2);
    if prefix != "tt" || digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return Err(AppError::validation("That IMDb id is not usable."));
    }
    Ok(())
}

fn owner_managed_info(row: &ExtensionRow, managed: &HashSet<String>) -> ExtensionInfo {
    let mut info = info_from_row(row);
    info.owner_managed = managed.contains(&row.id);
    info
}

pub(crate) fn info_from_row(row: &ExtensionRow) -> ExtensionInfo {
    let manifest = Manifest::from_json(&row.manifest_json).ok();
    ExtensionInfo {
        id: row.id.clone(),
        name: row.name.clone(),
        version: row.version.clone(),
        api_version: row.api_version.clone(),
        kind: "provider".to_string(),
        trust: row.trust.clone(),
        source: if row.trust == "builtin" {
            "builtin".to_string()
        } else {
            "sideload".to_string()
        },
        enabled: row.enabled,
        capabilities: manifest
            .as_ref()
            .map(|manifest| {
                manifest
                    .capabilities()
                    .into_iter()
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
        legal_kind: manifest
            .as_ref()
            .map(|manifest| manifest.legal.kind.as_str().to_string())
            .unwrap_or_else(|| "unknown".to_string()),
        description: manifest
            .as_ref()
            .map(|manifest| manifest.metadata.description.clone())
            .unwrap_or_default(),
        storage_kb: row.storage_kb,
        installed_at: row.installed_at,
        updated_at: row.updated_at,
        code_sha256: row.code_sha256.clone(),
        last_error: row.last_error.clone(),
        embed_resolver: defines_embed_resolver(&row.code),
        last_health: row.last_health_at.map(|checked_at| ExtensionHealth {
            extension_id: row.id.clone(),
            ok: row.last_health_ok.unwrap_or(false),
            checked_at,
            duration_ms: 0,
            message: row
                .last_health_message
                .clone()
                .unwrap_or_else(|| "No health result was recorded.".to_string()),
        }),
        aether: manifest
            .as_ref()
            .and_then(|manifest| manifest.aether.clone()),
        owner_managed: false,
    }
}

/// Whether stored package code defines the optional second stage. The host
/// dispatches by name, so a literal key in `globalThis.marquee` is the only
/// signal that exists before a call runs.
fn defines_embed_resolver(code: &[u8]) -> bool {
    std::str::from_utf8(code)
        .map(|text| text.contains("pstream.embed"))
        .unwrap_or(false)
}

fn log_from_row(row: ExtensionLogRow) -> ExtensionLogEntry {
    ExtensionLogEntry {
        id: row.id,
        level: row.level,
        message: row.message,
        created_at: row.created_at,
    }
}

fn load_package(db: &Db, scope: Scope, id: &str) -> AppResult<ExtPackage> {
    let row = db
        .with_conn(|conn| crate::db::scoped::extension_get(conn, scope, id))?
        .ok_or_else(|| AppError::not_found("That extension is not installed."))?;
    if !row.enabled {
        return Err(AppError::extension_disabled());
    }
    if row.trust != "builtin" && row.trust != "community" {
        return Err(AppError::extension_untrusted());
    }
    let manifest = row.manifest()?;
    let code = row.code_text()?;
    let digest = hex::encode(Sha256::digest(code.as_bytes()));
    if digest != row.code_sha256 {
        return Err(AppError::extension_invalid(
            "The stored extension code does not match its recorded hash.",
        ));
    }
    Ok(ExtPackage {
        manifest,
        code,
        icon_present: false,
    })
}

fn health_blocking(db: &Db, scope: Scope, id: &str) -> AppResult<ExtensionHealth> {
    let package = load_package(db, scope, id)?;
    let storage = Arc::new(DbStorage {
        db: db.clone(),
        scope,
        extension_id: id.to_string(),
        limit_kb: package.manifest.permissions.storage_kb,
    });
    let logger = Arc::new(DbLogger {
        db: db.clone(),
        scope,
        extension_id: id.to_string(),
    });
    let started = std::time::Instant::now();
    let output = host::run(
        &package,
        ExtensionOp::HealthCheck,
        &Value::Object(Default::default()),
        storage,
        logger,
        &HostLimits::for_op(ExtensionOp::HealthCheck),
    );
    let checked_at = db::now_secs();
    let health = match output {
        Ok(output) => {
            let (ok, message) = result::validate_health_value(&output.value);
            let _ = db.with_conn(|conn| {
                crate::db::scoped::extension_record_health(conn, scope, id, ok, &message)
            });
            ExtensionHealth {
                extension_id: id.to_string(),
                ok,
                checked_at,
                duration_ms: output.duration_ms,
                message,
            }
        }
        Err(error) => {
            let message = error.message.clone();
            let _ = db.with_conn(|conn| {
                crate::db::scoped::extension_record_health(conn, scope, id, false, &message)
            });
            ExtensionHealth {
                extension_id: id.to_string(),
                ok: false,
                checked_at,
                duration_ms: started.elapsed().as_millis() as u64,
                message: error.message,
            }
        }
    };
    Ok(health)
}

fn run_blocking(
    db: &Db,
    scope: Scope,
    id: &str,
    op: ExtensionOp,
    args: Value,
) -> AppResult<ExtensionRunResult> {
    let package = load_package(db, scope, id)?;
    let storage = Arc::new(DbStorage {
        db: db.clone(),
        scope,
        extension_id: id.to_string(),
        limit_kb: package.manifest.permissions.storage_kb,
    });
    let logger = Arc::new(DbLogger {
        db: db.clone(),
        scope,
        extension_id: id.to_string(),
    });
    let output = match host::run(
        &package,
        op,
        &args,
        storage,
        logger.clone(),
        &HostLimits::for_op(op),
    ) {
        Ok(output) => output,
        Err(error) => {
            let _ = db.with_conn(|conn| {
                crate::db::scoped::extension_set_last_error(conn, scope, id, Some(&error.message))
            });
            return Err(error);
        }
    };

    let mut run = ExtensionRunResult {
        extension_id: id.to_string(),
        op: op.as_str().to_string(),
        items: Vec::new(),
        availability: Vec::new(),
        metadata: None,
        stream: None,
        pstreams: Vec::new(),
        embeds: Vec::new(),
        embed_resolvers: Vec::new(),
        health: None,
        dropped: 0,
        anime: false,
    };
    if matches!(op, ExtensionOp::PstreamResolve | ExtensionOp::PstreamEmbed) {
        run.anime = pstream_args_anime(db, &args);
    }

    match op {
        ExtensionOp::CatalogList | ExtensionOp::CatalogSearch => {
            let validated = result::validate_catalog(&output.value)?;
            run.items = validated.value;
            run.dropped = validated.dropped as u32;
            log_warnings(&logger, &validated.warnings);
        }
        ExtensionOp::MetadataGet => {
            run.metadata = Some(result::validate_metadata(&output.value)?);
        }
        ExtensionOp::AvailabilityList => {
            let validated = result::validate_availability(&output.value)?;
            run.availability = validated.value;
            run.dropped = validated.dropped as u32;
            log_warnings(&logger, &validated.warnings);
        }
        ExtensionOp::StreamResolve => {
            run.stream = Some(result::validate_stream(&package, &output.value)?);
        }
        ExtensionOp::PstreamResolve => {
            let validated = result::validate_pstream(&package, &output.value)?;
            run.pstreams = validated.value.streams;
            run.embeds = validated.value.embeds;
            run.embed_resolvers = validated.value.embed_resolvers;
            run.dropped = validated.dropped as u32;
            log_warnings(&logger, &validated.warnings);
        }
        ExtensionOp::PstreamEmbed => {
            // The second stage returns playable files for one embed link. The
            // same row validation applies: public https, inside the declared
            // media origins, mp4 or hls.
            let validated = result::validate_pstream(&package, &output.value)?;
            run.pstreams = validated.value.streams;
            run.dropped = validated.dropped as u32;
            log_warnings(&logger, &validated.warnings);
        }
        ExtensionOp::HealthCheck => {
            return Err(AppError::validation(
                "Use extension_health for a health check.",
            ));
        }
    }

    let _ = db.with_conn(|conn| crate::db::scoped::extension_set_last_error(conn, scope, id, None));
    Ok(run)
}

fn log_warnings(logger: &Arc<DbLogger>, warnings: &[String]) {
    for warning in warnings {
        logger.log("warn", warning);
    }
}

struct DbStorage {
    db: Db,
    scope: Scope,
    extension_id: String,
    limit_kb: u32,
}

impl ExtStorage for DbStorage {
    fn get(&self, key: &str) -> AppResult<Option<String>> {
        self.db.with_conn(|conn| {
            crate::db::scoped::extension_storage_get(conn, self.scope, &self.extension_id, key)
        })
    }

    fn set(&self, key: &str, value: &str) -> AppResult<()> {
        self.db.with_conn(|conn| {
            crate::db::scoped::extension_storage_set(
                conn,
                self.scope,
                &self.extension_id,
                key,
                value,
                self.limit_kb,
            )
        })
    }

    fn remove(&self, key: &str) -> AppResult<()> {
        self.db.with_conn(|conn| {
            crate::db::scoped::extension_storage_remove(conn, self.scope, &self.extension_id, key)
        })
    }
}

struct DbLogger {
    db: Db,
    scope: Scope,
    extension_id: String,
}

impl ExtLogger for DbLogger {
    fn log(&self, level: &str, message: &str) {
        let _ = self.db.with_conn(|conn| {
            crate::db::scoped::extension_insert_log(
                conn,
                self.scope,
                &self.extension_id,
                level,
                message,
            )
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::ext::builtin;
    use crate::ext::manifest::{valid_manifest, Capability};
    use crate::ext::package::fixtures::package_zip;
    use crate::ext::package::parse_package;
    use crate::player::PlaybackFormatHint;

    const TEST_SUBJECT: &str = "test.subject";

    struct TempPackage {
        bytes: Vec<u8>,
    }

    impl TempPackage {
        fn new(bytes: &[u8]) -> Self {
            Self {
                bytes: bytes.to_vec(),
            }
        }

        fn bytes(&self) -> Vec<u8> {
            self.bytes.clone()
        }
    }

    fn service() -> ExtensionService {
        let db = Db::open_in_memory().expect("db");
        db.with_conn(|conn| builtin::install(conn))
            .expect("install");
        // Tests stay offline: the AniList client is only started in the real
        // app. A test that needs a map seeds the cache table directly.
        ExtensionService::with_pending(db, PendingStore::new())
    }

    fn community_manifest() -> Manifest {
        let mut manifest = valid_manifest();
        manifest.id = "app.marquee.community-test".to_string();
        manifest.name = "Community Test".to_string();
        manifest.metadata.description = "A test community package.".to_string();
        manifest.capabilities = vec![
            Capability::Catalog,
            Capability::Metadata,
            Capability::Stream,
        ];
        manifest.permissions.media_origins = vec!["https://example.com".to_string()];
        manifest
    }

    const COMMUNITY_CODE: &str = r#"
globalThis.marquee = {
  "catalog.list"() {
    return { items: [{
      id: "community-test:one",
      title: "One",
      year: 2010,
      kind: "clip",
      overview: "A test clip.",
      runtimeSec: 30,
      artworkUrl: "",
      licenseLabel: "CC0 1.0",
      licenseUrl: "https://creativecommons.org/publicdomain/zero/1.0/",
      sourcePage: "https://example.com/one"
    }] };
  },
  "catalog.search"(args) {
    return { items: [] };
  },
  "metadata.get"() {
    return {
      id: "community-test:one",
      title: "One",
      year: 2010,
      kind: "clip",
      overview: "A test clip.",
      runtimeSec: 30,
      artworkUrl: "",
      licenseLabel: "CC0 1.0",
      licenseUrl: "https://creativecommons.org/publicdomain/zero/1.0/",
      sourcePage: "https://example.com/one"
    };
  },
  "availability.list"() {
    return { items: [{
      id: "community-test:one",
      regions: ["US"],
      monetization: "free",
      provider: "Example"
    }] };
  },
  "stream.resolve"() {
    return {
      id: "community-test:one",
      url: "https://example.com/media.mp4",
      kind: "mp4",
      licenseLabel: "CC0 1.0",
      licenseUrl: "https://creativecommons.org/publicdomain/zero/1.0/",
      sourcePage: "https://example.com/one",
      sourceName: "Example"
    };
  }
};
"#;

    fn community_zip() -> Vec<u8> {
        package_zip(&community_manifest(), COMMUNITY_CODE, &[])
    }

    async fn install_current(service: &ExtensionService, file: &TempPackage) -> ExtensionInfo {
        let inspection = service
            .inspect_upload(Scope::maintenance(), TEST_SUBJECT, file.bytes())
            .await
            .expect("inspect");
        service
            .install_scoped(Scope::maintenance(), TEST_SUBJECT, inspection.token, true)
            .await
            .expect("install")
    }

    #[tokio::test]
    async fn inspect_summarizes_a_valid_package_without_running_it() {
        let service = service();
        let file = TempPackage::new(&community_zip());
        let inspection = service
            .inspect_upload(Scope::maintenance(), TEST_SUBJECT, file.bytes())
            .await
            .expect("inspect");
        assert_eq!(inspection.id, "app.marquee.community-test");
        assert_eq!(inspection.trust, "community");
        assert_eq!(inspection.legal_kind, "public-domain");
        assert_eq!(inspection.capabilities.len(), 3);
        assert_eq!(inspection.network_hosts, vec!["example.com"]);
        assert_eq!(inspection.media_origins, vec!["https://example.com"]);
        assert_eq!(inspection.storage_kb, 128);
        assert_eq!(inspection.code_sha256.len(), 64);
        assert!(inspection.code_bytes > 0);
        assert!(inspection.archive_bytes > 0);
        assert!(!inspection.icon_present);
        assert!(inspection.existing_id.is_none());
        assert!(inspection.update.is_none());
        assert_eq!(inspection.token.len(), 64);

        assert_eq!(service.list().await.expect("list").len(), 1);
        assert_eq!(
            service
                .logs_scoped(
                    Scope::maintenance(),
                    "app.marquee.community-test".to_string(),
                    None
                )
                .await
                .expect_err("not installed")
                .code
                .as_str(),
            "NOT_FOUND"
        );
    }

    #[tokio::test]
    async fn inspect_rejects_bad_bytes_without_a_path() {
        let service = service();
        let not_zip = TempPackage::new(b"not a zip");
        let error = service
            .inspect_upload(Scope::maintenance(), TEST_SUBJECT, not_zip.bytes())
            .await
            .expect_err("bad zip");
        assert_eq!(error.code.as_str(), "EXT_PACKAGE_INVALID");

        let empty = TempPackage::new(b"");
        let error = service
            .inspect_upload(Scope::maintenance(), TEST_SUBJECT, empty.bytes())
            .await
            .expect_err("empty");
        assert_eq!(error.code.as_str(), "EXT_PACKAGE_INVALID");
    }

    #[tokio::test]
    async fn install_needs_consent_and_a_live_token() {
        let service = service();
        let file = TempPackage::new(&community_zip());
        let inspection = service
            .inspect_upload(Scope::maintenance(), TEST_SUBJECT, file.bytes())
            .await
            .expect("inspect");
        let error = service
            .install_scoped(
                Scope::maintenance(),
                TEST_SUBJECT,
                inspection.token.clone(),
                false,
            )
            .await
            .expect_err("no consent");
        assert_eq!(error.code.as_str(), "EXT_CONSENT_REQUIRED");
        let installed = service
            .install_scoped(Scope::maintenance(), TEST_SUBJECT, inspection.token, true)
            .await
            .expect("install after consent");
        assert!(installed.enabled);
        assert_eq!(installed.source, "sideload");

        let error = service
            .install_scoped(
                Scope::maintenance(),
                TEST_SUBJECT,
                "missing-token".to_string(),
                true,
            )
            .await
            .expect_err("unknown token");
        assert_eq!(error.code.as_str(), "EXT_PENDING_EXPIRED");

        let expired_service = ExtensionService::with_pending_ttl(
            {
                let db = Db::open_in_memory().expect("db");
                db.with_conn(|conn| builtin::install(conn))
                    .expect("builtin");
                db
            },
            std::time::Duration::ZERO,
        );
        let expired = expired_service
            .inspect_upload(Scope::maintenance(), TEST_SUBJECT, file.bytes())
            .await
            .expect("inspect");
        let error = expired_service
            .install_scoped(Scope::maintenance(), TEST_SUBJECT, expired.token, true)
            .await
            .expect_err("expired");
        assert_eq!(error.code.as_str(), "EXT_PENDING_EXPIRED");
    }

    #[tokio::test]
    async fn pending_tokens_cannot_cross_subjects() {
        let service = service();
        let file = TempPackage::new(&community_zip());
        let inspection = service
            .inspect_upload(Scope::maintenance(), "alice", file.bytes())
            .await
            .expect("inspect");
        let error = service
            .install_scoped(Scope::maintenance(), "bob", inspection.token.clone(), true)
            .await
            .expect_err("cross subject");
        assert_eq!(error.code.as_str(), "EXT_PENDING_EXPIRED");
        service
            .install_scoped(Scope::maintenance(), "alice", inspection.token, true)
            .await
            .expect("the owner can still install");
    }

    #[tokio::test]
    async fn builtin_ids_cannot_be_replaced_and_are_flagged_on_inspect() {
        let service = service();
        let mut manifest = community_manifest();
        manifest.id = builtin::PUBLIC_DOMAIN_ID.to_string();
        manifest.name = "Fake Public Domain".to_string();
        let zip = package_zip(&manifest, COMMUNITY_CODE, &[]);
        let file = TempPackage::new(&zip);
        let inspection = service
            .inspect_upload(Scope::maintenance(), TEST_SUBJECT, file.bytes())
            .await
            .expect("inspect");
        assert_eq!(
            inspection.existing_id.as_deref(),
            Some(builtin::PUBLIC_DOMAIN_ID)
        );
        assert_eq!(inspection.existing_trust.as_deref(), Some("builtin"));
        let error = service
            .install_scoped(Scope::maintenance(), TEST_SUBJECT, inspection.token, true)
            .await
            .expect_err("builtin");
        assert_eq!(error.code.as_str(), "EXT_ALREADY_BUILTIN");

        let error = service
            .remove_scoped(Scope::maintenance(), builtin::PUBLIC_DOMAIN_ID.to_string())
            .await
            .expect_err("builtin remove");
        assert_eq!(error.code.as_str(), "EXT_ALREADY_BUILTIN");

        let list = service.list().await.expect("list");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "Public Domain");
    }

    #[tokio::test]
    async fn update_keeps_storage_and_reports_added_hosts_and_capabilities() {
        let service = service();
        let first = TempPackage::new(&community_zip());
        let installed = install_current(&service, &first).await;
        service
            .db
            .with_conn(|conn| {
                db::extensions::storage_set(
                    conn,
                    MAINTENANCE_TENANT_ID,
                    &installed.id,
                    "saved",
                    "value",
                    128,
                )
            })
            .expect("storage");
        service
            .toggle_scoped(Scope::maintenance(), installed.id.clone(), false)
            .await
            .expect("disable");

        let mut next_manifest = community_manifest();
        next_manifest.version = "1.1.0".to_string();
        next_manifest.metadata.description = "An updated community package.".to_string();
        next_manifest.capabilities.push(Capability::Availability);
        next_manifest.permissions.media_origins = vec![
            "https://example.com".to_string(),
            "https://media.example.org".to_string(),
        ];
        let next_zip = package_zip(&next_manifest, &format!("{COMMUNITY_CODE}\n// v1.1\n"), &[]);
        let next = TempPackage::new(&next_zip);
        let inspection = service
            .inspect_upload(Scope::maintenance(), TEST_SUBJECT, next.bytes())
            .await
            .expect("inspect");
        let update = inspection.update.expect("update diff");
        assert_eq!(update.previous_version, "1.0.0");
        assert_eq!(update.next_version, "1.1.0");
        assert_eq!(update.capabilities_added, vec!["availability"]);
        assert!(update.capabilities_removed.is_empty());
        assert_eq!(update.hosts_added, vec!["media.example.org"]);
        assert!(update
            .origins_added
            .contains(&"https://media.example.org".to_string()));
        assert!(update.permission_widened);
        assert!(update.description_changed);
        assert!(update.code_changed);

        let updated = service
            .install_scoped(Scope::maintenance(), TEST_SUBJECT, inspection.token, true)
            .await
            .expect("update");
        assert_eq!(updated.version, "1.1.0");
        assert_eq!(updated.trust, "community");
        assert!(!updated.enabled, "an update keeps the user's enabled flag");
        let stored = service
            .db
            .with_conn(|conn| {
                db::extensions::storage_get(conn, MAINTENANCE_TENANT_ID, &updated.id, "saved")
            })
            .expect("storage get");
        assert_eq!(stored.as_deref(), Some("value"));
    }

    #[tokio::test]
    async fn toggle_and_remove_work_for_a_community_package() {
        let service = service();
        let file = TempPackage::new(&community_zip());
        let installed = install_current(&service, &file).await;
        service
            .db
            .with_conn(|conn| {
                db::extensions::storage_set(
                    conn,
                    MAINTENANCE_TENANT_ID,
                    &installed.id,
                    "saved",
                    "value",
                    128,
                )
            })
            .expect("storage");

        let disabled = service
            .toggle_scoped(Scope::maintenance(), installed.id.clone(), false)
            .await
            .expect("disable");
        assert!(!disabled.enabled);
        let error = service
            .run(installed.id.clone(), "catalog.list".to_string(), None)
            .await
            .expect_err("disabled");
        assert_eq!(error.code.as_str(), "EXT_DISABLED");

        let enabled = service
            .toggle_scoped(Scope::maintenance(), installed.id.clone(), true)
            .await
            .expect("enable");
        assert!(enabled.enabled);

        service
            .remove_scoped(Scope::maintenance(), installed.id.clone())
            .await
            .expect("remove");
        assert_eq!(service.list().await.expect("list").len(), 1);
        let leftovers: i64 = service
            .db
            .with_conn(|conn| {
                Ok(conn.query_row(
                    "SELECT
                       (SELECT COUNT(*) FROM extension_storage WHERE extension_id = ?1) +
                       (SELECT COUNT(*) FROM extension_logs WHERE extension_id = ?1)",
                    [&installed.id],
                    |row| row.get(0),
                )?)
            })
            .expect("cascade counts");
        assert_eq!(leftovers, 0);
        let error = service
            .logs_scoped(Scope::maintenance(), installed.id.clone(), None)
            .await
            .expect_err("removed");
        assert_eq!(error.code.as_str(), "NOT_FOUND");
    }

    #[tokio::test]
    async fn a_different_id_installs_separately_instead_of_updating_another_row() {
        let service = service();
        let first_file = TempPackage::new(&community_zip());
        let first = install_current(&service, &first_file).await;

        let mut other_manifest = community_manifest();
        other_manifest.id = "app.marquee.community-other".to_string();
        other_manifest.name = "Other Community".to_string();
        let other_file = TempPackage::new(&package_zip(&other_manifest, COMMUNITY_CODE, &[]));
        let other = install_current(&service, &other_file).await;

        assert_ne!(first.id, other.id);
        let list = service.list().await.expect("list");
        assert_eq!(list.len(), 3);
        let original = list
            .iter()
            .find(|extension| extension.id == first.id)
            .expect("original row");
        assert_eq!(original.name, "Community Test");
        let added = list
            .iter()
            .find(|extension| extension.id == other.id)
            .expect("other row");
        assert_eq!(added.name, "Other Community");
    }

    #[tokio::test]
    async fn installed_community_code_runs_and_health_is_recorded() {
        let service = service();
        let file = TempPackage::new(&community_zip());
        let installed = install_current(&service, &file).await;

        let run = service
            .run(installed.id.clone(), "catalog.list".to_string(), None)
            .await
            .expect("run");
        assert_eq!(run.items.len(), 1);
        assert_eq!(run.items[0].id, "community-test:one");
        assert_eq!(run.dropped, 0);

        let stream = service
            .run(
                installed.id.clone(),
                "stream.resolve".to_string(),
                Some(serde_json::json!({ "id": "community-test:one" })),
            )
            .await
            .expect("stream");
        assert_eq!(stream.stream.expect("stream").kind.as_str(), "mp4");

        let health = service
            .health_scoped(Scope::maintenance(), installed.id.clone())
            .await
            .expect("health");
        assert!(health.ok);
        let list = service.list().await.expect("list");
        let row = list
            .iter()
            .find(|extension| extension.id == installed.id)
            .expect("row");
        assert_eq!(row.trust, "community");
        assert_eq!(row.last_health.as_ref().map(|health| health.ok), Some(true));
    }

    #[tokio::test]
    async fn community_sample_archive_is_valid_and_installs() {
        let bytes = include_bytes!("../../../extensions/community-sample.mqx");
        let package = parse_package(bytes).expect("sample archive");
        assert_eq!(package.manifest.id, "app.marquee.community-sample");
        assert_eq!(package.manifest.legal.kind.as_str(), "creative-commons");
        assert_eq!(
            package.manifest.capabilities(),
            vec!["catalog", "metadata", "stream"]
        );
        assert!(package.icon_present);

        let service = service();
        let file = TempPackage::new(bytes);
        let installed = install_current(&service, &file).await;
        assert_eq!(installed.name, "Community Sample");
        assert!(installed.enabled);
        let run = service
            .run(installed.id.clone(), "catalog.list".to_string(), None)
            .await
            .expect("catalog");
        assert_eq!(run.items.len(), 2);
        assert!(run
            .items
            .iter()
            .any(|item| item.id == "community-sample:sintel-trailer"));
        assert!(run
            .items
            .iter()
            .any(|item| item.id == "community-sample:flower"));
        let stream = service
            .run(
                installed.id.clone(),
                "stream.resolve".to_string(),
                Some(serde_json::json!({ "id": "community-sample:flower" })),
            )
            .await
            .expect("stream");
        assert!(stream
            .stream
            .expect("stream")
            .url
            .starts_with("https://interactive-examples.mdn.mozilla.net/"));
    }

    #[tokio::test]
    async fn list_includes_the_builtin_extension() {
        let service = service();
        let list = service.list().await.expect("list");
        assert_eq!(list.len(), 1);
        let item = &list[0];
        assert_eq!(item.id, builtin::PUBLIC_DOMAIN_ID);
        assert_eq!(item.trust, "builtin");
        assert!(item.enabled);
        assert_eq!(item.legal_kind, "public-domain");
        assert_eq!(item.capabilities.len(), 4);
    }

    #[tokio::test]
    async fn list_puts_vixsrc_then_aether_before_other_sources() {
        let service = service();
        // Installed out of order so the assertion proves the preference sort,
        // not the install order or the alphabetical database order.
        for (id, name) in [
            ("app.marquee.other", "Other Source"),
            ("app.marquee.aether", "Aether"),
            ("app.marquee.vixsrc", "VixSrc"),
            ("app.marquee.hianime", "HiAnime"),
            ("app.marquee.anikoto", "Anikoto"),
        ] {
            let mut manifest = community_manifest();
            manifest.id = id.to_string();
            manifest.name = name.to_string();
            let file = TempPackage::new(&package_zip(&manifest, COMMUNITY_CODE, &[]));
            install_current(&service, &file).await;
        }
        let list = service.list().await.expect("list");
        let ids: Vec<&str> = list.iter().map(|entry| entry.id.as_str()).collect();
        // The preference is VixSrc, Aether, then every other package. Ties
        // keep the database order, so only the rank prefix is fixed.
        assert_eq!(
            &ids[..3],
            [
                builtin::PUBLIC_DOMAIN_ID,
                "app.marquee.vixsrc",
                "app.marquee.aether",
            ]
        );
        for anime in ["app.marquee.anikoto", "app.marquee.hianime"] {
            let position = ids.iter().position(|id| *id == anime).expect("anime pack");
            assert!(
                position
                    > ids
                        .iter()
                        .position(|id| *id == "app.marquee.aether")
                        .expect("aether"),
                "{anime} is not promoted for a show or movie"
            );
        }
        assert!(
            ids.iter()
                .position(|id| *id == "app.marquee.other")
                .expect("other")
                > 2,
            "other packages stay after the preferred pair"
        );
    }

    /// The anime order is a separate rank list. It only moves the two anime
    /// packs ahead of VixSrc and Aether; every other package keeps its stored
    /// order. The non-anime order above is unchanged.
    #[test]
    fn anime_sources_lead_only_for_anime_titles() {
        assert_eq!(source_rank("app.marquee.vixsrc", false), 0);
        assert_eq!(source_rank("app.marquee.aether", false), 1);
        assert_eq!(source_rank("app.marquee.anikoto", false), 2);
        assert_eq!(source_rank("app.marquee.hianime", false), 2);

        assert_eq!(source_rank("app.marquee.anikoto", true), 0);
        assert_eq!(source_rank("app.marquee.hianime", true), 1);
        assert_eq!(source_rank("app.marquee.vixsrc", true), 2);
        assert_eq!(source_rank("app.marquee.aether", true), 3);
        assert_eq!(source_rank("app.marquee.other", true), 4);
        assert!(
            source_rank("app.marquee.anikoto", true) < source_rank("app.marquee.vixsrc", true),
            "an anime pack leads for anime"
        );
        assert!(
            source_rank("app.marquee.vixsrc", false) < source_rank("app.marquee.anikoto", false),
            "VixSrc still leads for shows and movies"
        );
    }

    /// The picker gets the anime flag from the catalogue, not from a package
    /// name. A show or film run answers false even when an anime pack is
    /// installed; an anime series answers true.
    #[test]
    fn pstream_anime_flag_comes_from_the_catalogue_kind() {
        let service = service();
        service
            .db
            .with_conn(|conn| {
                let now = crate::db::now_secs();
                conn.execute(
                    "INSERT INTO titles
                       (kind, title, sort_title, year, fetched_at, updated_at)
                     VALUES ('anime', 'Anime title', 'anime title', 2024, ?1, ?1)",
                    [now],
                )?;
                let anime_id = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO external_ids
                       (title_id, source, external_id, kind, is_primary, confidence, season_offset,
                        episode_offset, updated_at)
                     VALUES (?1, 'tmdb', '9003', 'tv', 1, 1.0, 0, 0, ?2)",
                    rusqlite::params![anime_id, now],
                )?;
                conn.execute(
                    "INSERT INTO titles
                       (kind, title, sort_title, year, fetched_at, updated_at)
                     VALUES ('movie', 'Film title', 'film title', 2024, ?1, ?1)",
                    [now],
                )?;
                let film_id = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO external_ids
                       (title_id, source, external_id, kind, is_primary, confidence, season_offset,
                        episode_offset, updated_at)
                     VALUES (?1, 'tmdb', '550', 'movie', 1, 1.0, 0, 0, ?2)",
                    rusqlite::params![film_id, now],
                )?;
                Ok::<_, AppError>(())
            })
            .expect("seed title kinds");
        assert!(pstream_args_anime(
            &service.db,
            &serde_json::json!({ "tmdbId": 9003, "type": "series" })
        ));
        assert!(!pstream_args_anime(
            &service.db,
            &serde_json::json!({ "tmdbId": 550, "type": "movie" })
        ));
    }

    #[tokio::test]
    async fn health_is_recorded_and_catalog_is_validated() {
        let service = service();
        let health = service
            .health_scoped(Scope::maintenance(), builtin::PUBLIC_DOMAIN_ID.to_string())
            .await
            .expect("health");
        assert!(health.ok);
        assert!(health.message.contains("All declared operations"));

        let run = service
            .run(
                builtin::PUBLIC_DOMAIN_ID.to_string(),
                "catalog.list".to_string(),
                None,
            )
            .await
            .expect("catalog");
        assert_eq!(run.items.len(), 3);
        assert_eq!(run.dropped, 0);
        assert!(run.stream.is_none());

        let list = service.list().await.expect("list");
        let last = list[0].last_health.as_ref().expect("last health");
        assert!(last.ok);

        let logs = service
            .logs_scoped(
                Scope::maintenance(),
                builtin::PUBLIC_DOMAIN_ID.to_string(),
                Some(50),
            )
            .await
            .expect("logs");
        assert!(logs
            .iter()
            .any(|entry| entry.message.contains("catalogue ready")));
    }

    #[tokio::test]
    async fn stream_and_metadata_come_from_the_sample() {
        let service = service();
        let stream = service
            .run(
                builtin::PUBLIC_DOMAIN_ID.to_string(),
                "stream.resolve".to_string(),
                Some(serde_json::json!({ "id": "public-domain:flower" })),
            )
            .await
            .expect("stream");
        let stream = stream.stream.expect("stream result");
        assert_eq!(stream.kind.as_str(), "mp4");
        assert!(stream
            .url
            .starts_with("https://interactive-examples.mdn.mozilla.net/"));

        let metadata = service
            .run(
                builtin::PUBLIC_DOMAIN_ID.to_string(),
                "metadata.get".to_string(),
                Some(serde_json::json!({ "id": "public-domain:sintel-trailer" })),
            )
            .await
            .expect("metadata");
        assert_eq!(metadata.metadata.expect("item").year, Some(2010));
    }

    #[tokio::test]
    async fn disabled_and_unknown_packages_are_typed_errors() {
        let service = service();
        service
            .db
            .with_conn(|conn| {
                db::extensions::set_enabled(
                    conn,
                    MAINTENANCE_TENANT_ID,
                    builtin::PUBLIC_DOMAIN_ID,
                    false,
                )
            })
            .expect("disable");
        let error = service
            .run(
                builtin::PUBLIC_DOMAIN_ID.to_string(),
                "catalog.list".to_string(),
                None,
            )
            .await
            .expect_err("disabled");
        assert_eq!(error.code.as_str(), "EXT_DISABLED");

        let error = service
            .run("missing".to_string(), "catalog.list".to_string(), None)
            .await
            .expect_err("missing");
        assert_eq!(error.code.as_str(), "NOT_FOUND");
    }

    #[tokio::test]
    async fn capability_and_operation_denials_are_typed() {
        let service = service();
        let error = service
            .run(
                builtin::PUBLIC_DOMAIN_ID.to_string(),
                "shell.exec".to_string(),
                None,
            )
            .await
            .expect_err("unknown op");
        assert_eq!(error.code.as_str(), "VALIDATION");

        let error = service
            .run(
                builtin::PUBLIC_DOMAIN_ID.to_string(),
                "stream.resolve".to_string(),
                Some(serde_json::json!({ "id": "" })),
            )
            .await
            .expect_err("no id");
        assert_eq!(error.code.as_str(), "VALIDATION");
    }

    fn pstream_manifest() -> Manifest {
        let mut manifest = community_manifest();
        manifest.id = "app.marquee.pstream-test".to_string();
        manifest.name = "Pstream Test".to_string();
        manifest.api_version = "1.1".to_string();
        manifest.capabilities = vec![crate::ext::manifest::Capability::Pstream];
        manifest.legal.kind = crate::ext::manifest::LegalKind::ThirdPartyExplicit;
        manifest.permissions.media_origins = vec!["https://example.com".to_string()];
        manifest.permissions.network = true;
        manifest
    }

    const PSTREAM_CODE: &str = r#"
globalThis.marquee = {
  "pstream.resolve"(args) {
    return {
      streams: [
        {
          url: "https://example.com/video.mp4",
          kind: "mp4",
          headers: { referer: "https://example.com/" },
          captions: [
            { url: "https://example.com/captions.vtt", lang: "en", label: "English" }
          ]
        },
        { url: "https://other.example/video.mp4", kind: "mp4" }
      ],
      embeds: ["https://example.com/embed/1", "http://bad.example/"]
    };
  }
};
"#;

    const TITLE_AWARE_PSTREAM_CODE: &str = r#"
globalThis.marquee = {
  "pstream.resolve"(args) {
    if (args && args.title === "Local title" && args.year === 2024) {
      return { streams: [{ url: "https://example.com/video.mp4", kind: "mp4" }], embeds: [] };
    }
    return { streams: [], embeds: [] };
  }
};
"#;

    #[tokio::test]
    async fn pstream_search_gets_title_and_year_from_the_local_catalogue() {
        let service = service();
        service
            .db
            .with_conn(|conn| {
                let now = crate::db::now_secs();
                conn.execute(
                    "INSERT INTO titles
                       (kind, title, sort_title, year, fetched_at, updated_at)
                     VALUES ('movie', 'Local title', 'local title', 2024, ?1, ?1)",
                    [now],
                )?;
                let title_id = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO external_ids
                       (title_id, source, external_id, kind, is_primary, confidence, season_offset,
                        episode_offset, updated_at)
                     VALUES (?1, 'tmdb', '550', 'movie', 1, 1.0, 0, 0, ?2)",
                    rusqlite::params![title_id, now],
                )?;
                Ok::<_, AppError>(())
            })
            .expect("seed title");
        let file = TempPackage::new(&package_zip(
            &pstream_manifest(),
            TITLE_AWARE_PSTREAM_CODE,
            &[],
        ));
        let installed = install_current(&service, &file).await;
        let run = service
            .run(
                installed.id,
                "pstream.resolve".to_string(),
                Some(serde_json::json!({
                    "tmdbId": 550,
                    "type": "movie",
                    "title": "Forged page title",
                    "year": 1900
                })),
            )
            .await
            .expect("run");
        assert_eq!(run.pstreams.len(), 1);
    }

    #[test]
    fn pstream_series_titles_name_the_episode() {
        assert_eq!(
            pstream_display_title("Breaking Bad", "series", 5, 2),
            "Breaking Bad · S5 E2"
        );
        assert_eq!(pstream_display_title("A Film", "movie", 0, 0), "A Film");
    }

    #[tokio::test]
    async fn pstream_plan_routes_a_source_link_to_its_stored_embed_package() {
        let service = service();
        service
            .db
            .with_conn(|conn| {
                let now = crate::db::now_secs();
                conn.execute(
                    "INSERT INTO titles
                       (kind, title, sort_title, year, fetched_at, updated_at)
                     VALUES ('movie', 'Local title', 'local title', 2024, ?1, ?1)",
                    [now],
                )?;
                let title_id = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO external_ids
                       (title_id, source, external_id, kind, is_primary, confidence, season_offset,
                        episode_offset, updated_at)
                     VALUES (?1, 'tmdb', '550', 'movie', 1, 1.0, 0, 0, ?2)",
                    rusqlite::params![title_id, now],
                )?;
                Ok::<_, AppError>(())
            })
            .expect("seed title");

        let source_code = r#"
globalThis.marquee = {
  "pstream.resolve"(args) {
    if (!args || args.title !== "Local title") return { streams: [], embeds: [] };
    return {
      streams: [],
      embeds: ["https://example.com/embed/1"],
      embedResolvers: ["app.marquee.pstream-embed-target"]
    };
  }
};
"#;
        let target_code = r#"
globalThis.marquee = {
  "pstream.resolve"() { return { streams: [], embeds: [] }; },
  "pstream.embed"(args) {
    if (!args || args.url !== "https://example.com/embed/1" || args.title !== "Local title") {
      return { streams: [], embeds: [] };
    }
    var captions = [];
    for (var i = 0; i < 10; i += 1) {
      captions.push({ url: "https://example.com/captions/" + i + ".vtt", lang: "en", label: "English " + i });
    }
    return { streams: [{ url: "https://example.com/target.mp4", kind: "mp4", captions: captions }], embeds: [] };
  }
};
"#;
        let source_manifest = pstream_manifest();
        let mut target_manifest = pstream_manifest();
        target_manifest.id = "app.marquee.pstream-embed-target".to_string();
        target_manifest.name = "Pstream Embed Target".to_string();
        let source = TempPackage::new(&package_zip(&source_manifest, source_code, &[]));
        let target = TempPackage::new(&package_zip(&target_manifest, target_code, &[]));
        let installed_source = install_current(&service, &source).await;
        install_current(&service, &target).await;

        let plan = service
            .plan(
                Arc::new(PstreamProxy::new()),
                PstreamPlanInput {
                    extension_id: installed_source.id,
                    tmdb_id: 550,
                    media_type: "movie".to_string(),
                    season: None,
                    episode: None,
                    stream_index: Some(0),
                    embed_index: Some(0),
                    start_position_sec: None,
                },
            )
            .await
            .expect("two-package plan");
        assert_eq!(plan.url, "https://example.com/target.mp4");
        assert_eq!(plan.source_page, "https://example.com/embed/1");
        // The picker counts every caption the source supplies. The plan must
        // carry all ten, not a hidden lower cap.
        assert_eq!(plan.subtitles.len(), 10);
    }

    const HEADERLESS_PSTREAM_CODE: &str = r#"
globalThis.marquee = {
  "pstream.resolve"() {
    return { streams: [{ url: "https://example.com/video.mp4", kind: "mp4" }], embeds: [] };
  }
};
"#;

    async fn seed_tmdb_movie_550(service: &ExtensionService) {
        service
            .db
            .with_conn(|conn| {
                let now = crate::db::now_secs();
                conn.execute(
                    "INSERT INTO titles
                       (kind, title, sort_title, year, fetched_at, updated_at)
                     VALUES ('movie', 'Local title', 'local title', 2024, ?1, ?1)",
                    [now],
                )?;
                let title_id = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO external_ids
                       (title_id, source, external_id, kind, is_primary, confidence, season_offset,
                        episode_offset, updated_at)
                     VALUES (?1, 'tmdb', '550', 'movie', 1, 1.0, 0, 0, ?2)",
                    rusqlite::params![title_id, now],
                )?;
                Ok::<_, AppError>(())
            })
            .expect("seed title");
    }

    async fn seed_verify_hint(
        service: &ExtensionService,
        extension_id: &str,
        index: usize,
        format: PlaybackFormatHint,
    ) {
        let declared = StreamKind::Mp4;
        let kind = playback_kind_for(declared, &format);
        let row = ExtVerifyRow {
            index,
            kind: "mp4".to_string(),
            alive: true,
            detail: None,
            decoder: decoder_for(kind, &format),
            format,
        };
        service.verify_cache.lock().await.insert(
            (
                MAINTENANCE_TENANT_ID,
                extension_id.to_string(),
                550,
                "movie".to_string(),
                0,
                0,
            ),
            CachedVerify {
                result: ExtVerifyResult {
                    results: vec![row],
                    verified_at: 0,
                },
                fetched_at: Instant::now(),
            },
        );
    }

    fn movie_plan_input(extension_id: String, index: i64) -> PstreamPlanInput {
        PstreamPlanInput {
            extension_id,
            tmdb_id: 550,
            media_type: "movie".to_string(),
            season: None,
            episode: None,
            stream_index: Some(index),
            embed_index: None,
            start_position_sec: None,
        }
    }

    #[tokio::test]
    async fn pstream_plan_falls_back_when_the_saved_index_is_stale() {
        let service = service();
        seed_tmdb_movie_550(&service).await;
        let file = TempPackage::new(&package_zip(
            &pstream_manifest(),
            HEADERLESS_PSTREAM_CODE,
            &[],
        ));
        let installed = install_current(&service, &file).await;
        seed_verify_hint(
            &service,
            &installed.id,
            0,
            PlaybackFormatHint {
                container: Some("mp4".to_string()),
                video_codec: Some("h264".to_string()),
                audio_codec: Some("aac".to_string()),
                confidence: FormatConfidence::Known,
            },
        )
        .await;
        // The picker remembered index 9 from an older resolve. The package now
        // returns one file. The plan must use that file, not reject the play.
        let plan = service
            .plan(
                Arc::new(PstreamProxy::new()),
                movie_plan_input(installed.id, 9),
            )
            .await
            .expect("stale index falls back to the first row");
        assert_eq!(plan.variants[0].id, "pstream-0");
        assert_eq!(
            plan.item_id.as_deref(),
            Some("pstream:550:movie:0:0:0"),
            "the plan names the row it really picked"
        );
    }

    #[tokio::test]
    async fn pstream_plan_names_an_empty_resolve_as_a_source_failure() {
        let service = service();
        seed_tmdb_movie_550(&service).await;
        let code = r#"
globalThis.marquee = {
  "pstream.resolve"() { return { streams: [], embeds: [] }; }
};
"#;
        let file = TempPackage::new(&package_zip(&pstream_manifest(), code, &[]));
        let installed = install_current(&service, &file).await;
        let error = service
            .plan(
                Arc::new(PstreamProxy::new()),
                movie_plan_input(installed.id, 0),
            )
            .await
            .expect_err("an empty source has no file");
        assert_eq!(error.code.as_str(), "VALIDATION");
        assert!(
            error.message.contains("did not return a playable file"),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn pstream_plan_routes_a_sniffed_mkv_row_to_native_through_the_proxy() {
        let service = service();
        seed_tmdb_movie_550(&service).await;
        let file = TempPackage::new(&package_zip(
            &pstream_manifest(),
            HEADERLESS_PSTREAM_CODE,
            &[],
        ));
        let installed = install_current(&service, &file).await;
        let hint = PlaybackFormatHint {
            container: Some("mkv".to_string()),
            video_codec: Some("hevc".to_string()),
            audio_codec: Some("ac3".to_string()),
            confidence: FormatConfidence::Known,
        };
        seed_verify_hint(&service, &installed.id, 0, hint).await;
        let plan = service
            .plan(
                Arc::new(PstreamProxy::new()),
                movie_plan_input(installed.id, 0),
            )
            .await
            .expect("native plan");
        assert_eq!(plan.kind, PlaybackKind::Mkv);
        assert_eq!(plan.variants[0].kind, PlaybackKind::Mkv);
        assert_eq!(plan.variants[0].decoder, PlaybackDecoder::Native);
        assert_eq!(
            plan.variants[0]
                .format
                .as_ref()
                .and_then(|format| format.container.as_deref()),
            Some("mkv")
        );
        assert!(
            plan.variants[0].url.starts_with("http://127.0.0.1:"),
            "a native row always gets a loopback URL: {}",
            plan.variants[0].url
        );
        assert!(plan.variants[0].native_session_id.is_none());
    }

    #[tokio::test]
    async fn pstream_plan_keeps_a_headerless_h264_row_direct_and_web() {
        let service = service();
        seed_tmdb_movie_550(&service).await;
        let file = TempPackage::new(&package_zip(
            &pstream_manifest(),
            HEADERLESS_PSTREAM_CODE,
            &[],
        ));
        let installed = install_current(&service, &file).await;
        let hint = PlaybackFormatHint {
            container: Some("mp4".to_string()),
            video_codec: Some("h264".to_string()),
            audio_codec: Some("aac".to_string()),
            confidence: FormatConfidence::Known,
        };
        seed_verify_hint(&service, &installed.id, 0, hint).await;
        let plan = service
            .plan(
                Arc::new(PstreamProxy::new()),
                movie_plan_input(installed.id, 0),
            )
            .await
            .expect("web plan");
        assert_eq!(plan.kind, PlaybackKind::Mp4);
        assert_eq!(plan.variants[0].decoder, PlaybackDecoder::Web);
        assert_eq!(plan.variants[0].url, "https://example.com/video.mp4");
    }

    #[tokio::test]
    async fn pstream_plan_keeps_a_header_bearing_row_proxied_and_web() {
        let service = service();
        seed_tmdb_movie_550(&service).await;
        let file = TempPackage::new(&package_zip(&pstream_manifest(), PSTREAM_CODE, &[]));
        let installed = install_current(&service, &file).await;
        let hint = PlaybackFormatHint {
            container: Some("mp4".to_string()),
            video_codec: None,
            audio_codec: None,
            confidence: FormatConfidence::Declared,
        };
        seed_verify_hint(&service, &installed.id, 0, hint).await;
        let plan = service
            .plan(
                Arc::new(PstreamProxy::new()),
                movie_plan_input(installed.id, 0),
            )
            .await
            .expect("proxied plan");
        assert_eq!(plan.variants[0].decoder, PlaybackDecoder::Web);
        assert!(
            plan.variants[0].url.starts_with("http://127.0.0.1:"),
            "stored headers keep the row on the proxy: {}",
            plan.variants[0].url
        );
    }

    #[tokio::test]
    async fn extension_season_cache_makes_up_next_resolvable() {
        let db = Db::open_in_memory().expect("db");
        db.with_conn(|conn| {
            let now = crate::db::now_secs();
            conn.execute(
                "INSERT INTO titles
                   (kind, title, sort_title, year, runtime_min, status, metadata_json, fetched_at,
                    updated_at)
                 VALUES ('series', 'Test Show', 'test show', 2024, 45, 'Returning series',
                         '{\"episodeCount\":2}', ?1, ?1)",
                [now],
            )?;
            let title_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO external_ids
                   (title_id, source, external_id, kind, is_primary, confidence, season_offset,
                    episode_offset, updated_at)
                 VALUES (?1, 'tmdb', '900', 'tv', 1, 1.0, 0, 0, ?2)",
                rusqlite::params![title_id, now],
            )?;
            let body = serde_json::json!({
                "name": "Season 1",
                "season_number": 1,
                "episodes": [
                    { "episode_number": 1, "season_number": 1, "name": "Pilot", "runtime": 45 },
                    { "episode_number": 2, "season_number": 1, "name": "Second", "runtime": 45 }
                ]
            })
            .to_string();
            crate::db::cache::put(
                conn,
                &crate::db::cache::CacheRow {
                    key: "tmdb:tv/900/season/1?language=en-US".to_string(),
                    kind: "detail".to_string(),
                    body,
                    etag: None,
                    last_modified: None,
                    status: Some(200),
                    fetched_at: now,
                    expires_at: now + 86400,
                },
            )?;
            Ok::<_, AppError>(())
        })
        .expect("seed series with a cached TMDB season");

        let credential = Credential::from_key("testkey123456789").expect("credential");
        let service = ExtensionService::with_tmdb_credential(db.clone(), credential);
        // The cache row is the existing TMDB test double: no network is used.
        refresh_season_episodes(&db, service.tmdb_credential.clone(), 900, 1)
            .await
            .expect("season refresh");

        let episodes: i64 = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM episodes WHERE season_number = 1",
                    [],
                    |row| row.get(0),
                )
                .map_err(AppError::from)
            })
            .expect("episode count");
        assert_eq!(episodes, 2);

        db.with_conn(|conn| {
            let now = crate::db::now_secs();
            let ids: Vec<i64> = conn
                .prepare("SELECT id FROM episodes ORDER BY episode_number")?
                .query_map([], |row| row.get::<_, i64>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            conn.execute(
                "INSERT INTO playback_state
                   (title_id, episode_id, position_sec, duration_sec, completed, origin, updated_at)
                 VALUES (?1, ?2, 100, 100, 1, 'player', ?3)",
                rusqlite::params![ids[0], ids[0], now],
            )?;
            conn.execute(
                "INSERT INTO playback_state
                   (title_id, episode_id, position_sec, duration_sec, completed, origin, updated_at)
                 VALUES (?1, ?2, 25, 100, 0, 'player', ?3)",
                rusqlite::params![ids[0], ids[1], now + 1],
            )?;
            Ok::<_, AppError>(())
        })
        .expect("seed playback");

        let entries = db
            .with_conn(|conn| {
                crate::db::library::continue_list(
                    conn,
                    &crate::db::settings::AppSettings::default(),
                    crate::domain::ContinueListInput::default(),
                )
            })
            .expect("continue list");
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].next_episode.as_ref().map(|next| next.episode),
            Some(2)
        );
    }

    #[test]
    fn season_credential_follows_the_subject_first_rule() {
        let subject = "subject-key-0123456789";
        let deployment = "deployment-key-0123456789";
        assert_eq!(
            choose_tmdb_credential(Some(subject), Some(deployment))
                .map(|credential| credential.secret().to_string()),
            Some(subject.to_string()),
            "the caller's own key must win over the deployment default"
        );
        assert_eq!(
            choose_tmdb_credential(None, Some(deployment))
                .map(|credential| credential.secret().to_string()),
            Some(deployment.to_string()),
            "the deployment default is the fallback when the caller has no key"
        );
        assert_eq!(
            choose_tmdb_credential(Some("short"), Some(deployment)),
            None,
            "an unusable stored key must not borrow the deployment default"
        );
        assert_eq!(choose_tmdb_credential(None, None), None);
    }

    #[tokio::test]
    async fn season_cache_uses_the_subject_key_without_a_deployment_default() {
        let dir =
            std::env::temp_dir().join(format!("marquee-ext-season-key-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        crate::security::keyring::init_secret_store_path(dir.join("marquee-secret-store.json"));
        assert_eq!(
            crate::security::keyring::read_tmdb_key().expect("deployment key"),
            None,
            "this test needs no deployment default, or it would not prove the subject path"
        );
        let subject = format!("season-subject-{}", std::process::id());
        crate::security::keyring::write_tmdb_key_for_subject(&subject, "subjectkey123456789")
            .expect("write subject key");

        let db = Db::open_in_memory().expect("db");
        db.with_conn(|conn| {
            let now = crate::db::now_secs();
            conn.execute(
                "INSERT INTO titles
                   (kind, title, sort_title, year, runtime_min, status, metadata_json, fetched_at,
                    updated_at)
                 VALUES ('series', 'Subject Show', 'subject show', 2024, 45, 'Returning series',
                         '{\"episodeCount\":2}', ?1, ?1)",
                [now],
            )?;
            let title_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO external_ids
                   (title_id, source, external_id, kind, is_primary, confidence, season_offset,
                    episode_offset, updated_at)
                 VALUES (?1, 'tmdb', '901', 'tv', 1, 1.0, 0, 0, ?2)",
                rusqlite::params![title_id, now],
            )?;
            let body = serde_json::json!({
                "name": "Season 1",
                "season_number": 1,
                "episodes": [
                    { "episode_number": 1, "season_number": 1, "name": "Pilot", "runtime": 45 },
                    { "episode_number": 2, "season_number": 1, "name": "Second", "runtime": 45 }
                ]
            })
            .to_string();
            crate::db::cache::put(
                conn,
                &crate::db::cache::CacheRow {
                    key: "tmdb:tv/901/season/1?language=en-US".to_string(),
                    kind: "detail".to_string(),
                    body,
                    etag: None,
                    last_modified: None,
                    status: Some(200),
                    fetched_at: now,
                    expires_at: now + 86400,
                },
            )?;
            Ok::<_, AppError>(())
        })
        .expect("seed series with a cached TMDB season");

        let service = ExtensionService::new(db.clone());
        service
            .ensure_season_episodes(Some(&subject), 901, "series", 1)
            .await;
        let mut episodes = 0;
        for _ in 0..100 {
            episodes = db
                .with_conn(|conn| {
                    conn.query_row(
                        "SELECT COUNT(*) FROM episodes WHERE season_number = 1",
                        [],
                        |row| row.get::<_, i64>(0),
                    )
                    .map_err(AppError::from)
                })
                .expect("episode count");
            if episodes == 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        crate::security::keyring::delete_tmdb_key_for_subject(&subject)
            .expect("cleanup subject key");
        assert_eq!(
            episodes, 2,
            "the subject's own key must drive the background season cache"
        );
    }

    #[tokio::test]
    async fn pstream_args_are_validated_without_running_code() {
        let service = service();
        let file = TempPackage::new(&package_zip(&pstream_manifest(), PSTREAM_CODE, &[]));
        let installed = install_current(&service, &file).await;
        for args in [
            serde_json::json!({ "type": "movie" }),
            serde_json::json!({ "tmdbId": 0, "type": "movie" }),
            serde_json::json!({ "tmdbId": 550, "type": "clip" }),
            serde_json::json!({ "tmdbId": 550, "type": "series" }),
            serde_json::json!({ "tmdbId": 550, "type": "movie", "imdbId": "bad" }),
        ] {
            let error = service
                .run(
                    installed.id.clone(),
                    "pstream.resolve".to_string(),
                    Some(args),
                )
                .await
                .expect_err("invalid args");
            assert_eq!(error.code.as_str(), "VALIDATION");
        }
    }

    #[test]
    fn pstream_episode_numbers_allow_long_running_anime() {
        let series = |episode: i64| {
            serde_json::json!({
                "tmdbId": 550,
                "type": "series",
                "season": 23,
                "episode": episode,
            })
        };
        // Detective Conan is past 1156 and the bound itself stays valid.
        normalize_pstream_args(&series(1156)).expect("1156 is a real episode number");
        normalize_pstream_args(&series(MAX_EPISODE_NUMBER)).expect("the upper bound is accepted");
        // Zero, negative numbers and anything past the bound stay rejected.
        for rejected in [0, -1, MAX_EPISODE_NUMBER + 1] {
            let error = normalize_pstream_args(&series(rejected)).expect_err("rejected");
            assert_eq!(error.code.as_str(), "VALIDATION");
        }
    }

    /// Echoes the season, episode and flat episode the pack received, plus
    /// the sorted argument keys, as the row label.
    const ARGS_ECHO_PSTREAM_CODE: &str = r#"
globalThis.marquee = {
  "pstream.resolve"(args) {
    var media = args || {};
    var flat = media.absoluteEpisode === undefined ? "none" : String(media.absoluteEpisode);
    var label = [String(media.season), String(media.episode), flat].join("/");
    return {
      streams: [{ url: "https://example.com/video.mp4", kind: "mp4", sourceLabel: label }],
      embeds: []
    };
  }
};
"#;

    const ARGS_KEYS_PSTREAM_CODE: &str = r#"
globalThis.marquee = {
  "pstream.resolve"(args) {
    var media = args || {};
    var keys = [];
    for (var key in media) keys.push(key);
    keys.sort();
    return {
      streams: [{ url: "https://example.com/video.mp4", kind: "mp4", sourceLabel: keys.join(",") }],
      embeds: []
    };
  }
};
"#;

    /// Echoes the flat and AniList fields the pack received, as the row label.
    const ARGS_MAP_PSTREAM_CODE: &str = r#"
globalThis.marquee = {
  "pstream.resolve"(args) {
    var media = args || {};
    var part = function (key) {
      return media[key] === undefined ? "none" : String(media[key]);
    };
    var label = [
      String(media.season),
      String(media.episode),
      part("absoluteEpisode"),
      part("anilistId"),
      part("anilistEntryEpisode"),
      part("anilistFlatEpisode")
    ].join("/");
    return {
      streams: [{ url: "https://example.com/video.mp4", kind: "mp4", sourceLabel: label }],
      embeds: []
    };
  }
};
"#;

    #[allow(clippy::too_many_arguments)]
    async fn seed_title(
        service: &ExtensionService,
        tmdb_id: i64,
        kind: &str,
        title: &str,
        year: i64,
        language: Option<&str>,
        genres: &[&str],
        seasons: &[(i64, i64)],
        episodes: &[(i64, i64)],
    ) {
        let metadata = if genres.is_empty() {
            None
        } else {
            Some(serde_json::json!({ "genres": genres }).to_string())
        };
        service
            .db
            .with_conn(move |conn| {
                let now = crate::db::now_secs();
                conn.execute(
                    "INSERT INTO titles
                       (kind, title, sort_title, year, original_language, metadata_json,
                        fetched_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
                    rusqlite::params![
                        kind,
                        title,
                        title.to_lowercase(),
                        year,
                        language,
                        metadata,
                        now
                    ],
                )?;
                let title_id = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO external_ids
                       (title_id, source, external_id, kind, is_primary, confidence,
                        season_offset, episode_offset, updated_at)
                     VALUES (?1, 'tmdb', ?2, ?3, 1, 1.0, 0, 0, ?4)",
                    rusqlite::params![
                        title_id,
                        tmdb_id.to_string(),
                        if kind == "movie" { "movie" } else { "tv" },
                        now
                    ],
                )?;
                for (number, count) in seasons {
                    conn.execute(
                        "INSERT INTO seasons (title_id, season_number, episode_count)
                         VALUES (?1, ?2, ?3)",
                        rusqlite::params![title_id, number, count],
                    )?;
                }
                for (season, episode) in episodes {
                    conn.execute(
                        "INSERT INTO episodes
                           (title_id, season_number, episode_number, updated_at)
                         VALUES (?1, ?2, ?3, ?4)",
                        rusqlite::params![title_id, season, episode, now],
                    )?;
                }
                Ok::<_, AppError>(())
            })
            .expect("seed title");
    }

    /// Cache a validated AniList map for one local title. Rows are
    /// (anilist_id, flat_start, flat_end) in chain order.
    fn seed_anime_map(service: &ExtensionService, tmdb_id: i64, rows: &[(i64, i64, i64)]) {
        service
            .db
            .with_conn(|conn| {
                let title_id: i64 = conn.query_row(
                    "SELECT title_id FROM external_ids
                      WHERE source = 'tmdb' AND external_id = ?1 LIMIT 1",
                    [tmdb_id.to_string()],
                    |row| row.get(0),
                )?;
                let entries: Vec<crate::anilist::resolver::AnimeEntry> = rows
                    .iter()
                    .enumerate()
                    .map(|(index, (anilist_id, flat_start, flat_end))| {
                        crate::anilist::resolver::AnimeEntry {
                            entry_order: index as i64 + 1,
                            anilist_id: *anilist_id,
                            flat_start: *flat_start,
                            flat_end: *flat_end,
                            title_english: Some(format!("Entry {anilist_id}")),
                            title_romaji: None,
                            title_native: None,
                            synonyms: Vec::new(),
                            episodes: Some(flat_end - flat_start + 1),
                            season_year: Some(2004),
                        }
                    })
                    .collect();
                crate::db::anime_map::store(conn, title_id, &entries, crate::db::now_secs())?;
                Ok::<_, AppError>(())
            })
            .expect("seed anime map");
    }

    fn numbered(from: i64, to: i64) -> Vec<i64> {
        (from..=to).collect()
    }

    #[tokio::test]
    async fn pstream_later_anime_seasons_receive_the_flat_episode() {
        let service = service();
        // Naruto Shippuden: 19 relative seasons, then season 20 stores the
        // running absolute numbers 414 to 500.
        let shippuden_counts = [
            32, 21, 18, 17, 24, 31, 8, 24, 21, 25, 21, 33, 20, 25, 28, 13, 11, 21, 20, 87,
        ];
        let shippuden_seasons: Vec<(i64, i64)> = shippuden_counts
            .iter()
            .enumerate()
            .map(|(index, count)| (index as i64 + 1, *count))
            .collect();
        let shippuden_rows: Vec<(i64, i64)> =
            numbered(414, 500).into_iter().map(|ep| (20, ep)).collect();
        seed_title(
            &service,
            31910,
            "anime",
            "Naruto Shippuden",
            2007,
            Some("ja"),
            &["Animation"],
            &shippuden_seasons,
            &shippuden_rows,
        )
        .await;
        // Bleach: season 1 has 366 episodes and season 2 restarts at 1.
        let bleach_rows: Vec<(i64, i64)> = numbered(1, 50).into_iter().map(|ep| (2, ep)).collect();
        seed_title(
            &service,
            30984,
            "anime",
            "Bleach",
            2004,
            Some("ja"),
            &["Animation"],
            &[(0, 4), (1, 366), (2, 50)],
            &bleach_rows,
        )
        .await;
        // Hunter x Hunter: season 3 stores the running absolute numbers.
        let hunter_rows: Vec<(i64, i64)> =
            numbered(137, 148).into_iter().map(|ep| (3, ep)).collect();
        seed_title(
            &service,
            46298,
            "series",
            "Hunter x Hunter",
            2011,
            Some("ja"),
            &["Animation"],
            &[(1, 62), (2, 74), (3, 12)],
            &hunter_rows,
        )
        .await;
        // Detective Conan: season 1 is the flat list, including episode 1222.
        seed_title(
            &service,
            30983,
            "anime",
            "Detective Conan",
            1996,
            Some("ja"),
            &["Animation"],
            &[(1, 1225)],
            &[(1, 1222)],
        )
        .await;

        let file = TempPackage::new(&package_zip(
            &pstream_manifest(),
            ARGS_ECHO_PSTREAM_CODE,
            &[],
        ));
        let installed = install_current(&service, &file).await;
        for (tmdb_id, season, episode, expected) in [
            (31910, 20, 414, "20/414/414"),
            (30984, 2, 1, "2/1/367"),
            (46298, 3, 1, "3/1/none"),
            (46298, 3, 137, "3/137/137"),
            (46298, 3, 138, "3/138/138"),
            (30983, 1, 1222, "1/1222/none"),
        ] {
            let run = service
                .run(
                    installed.id.clone(),
                    "pstream.resolve".to_string(),
                    Some(serde_json::json!({
                        "tmdbId": tmdb_id,
                        "type": "series",
                        "season": season,
                        "episode": episode,
                    })),
                )
                .await
                .expect("run");
            assert_eq!(
                run.pstreams[0].source_label.as_deref(),
                Some(expected),
                "tmdb {tmdb_id} S{season} E{episode}"
            );
        }
    }

    #[tokio::test]
    async fn flat_episode_refuses_what_it_cannot_prove() {
        let service = service();
        seed_title(
            &service,
            900,
            "series",
            "Uncached Show",
            2024,
            Some("ja"),
            &["Animation"],
            &[(1, 12), (2, 12)],
            &[],
        )
        .await;
        service
            .db
            .with_conn(|conn| {
                let title_id: i64 = conn.query_row(
                    "SELECT title_id FROM external_ids WHERE external_id = '900'",
                    [],
                    |row| row.get(0),
                )?;
                // No cached rows: a number inside the season could be
                // relative or absolute, so it is refused.
                assert_eq!(flat_episode_for(conn, title_id, 2, 1, None)?, None);
                // Past the season count it cannot be relative, so it is
                // passed through as an absolute number.
                assert_eq!(flat_episode_for(conn, title_id, 2, 13, None)?, Some(13));
                // A season the title does not have is refused.
                assert_eq!(flat_episode_for(conn, title_id, 9, 1, None)?, None);
                Ok::<_, AppError>(())
            })
            .expect("mapping");
    }

    #[tokio::test]
    async fn flat_episode_uses_the_anilist_total_to_disambiguate() {
        let service = service();
        // Hunter x Hunter 2011: 62 + 74 + 12 = 148, and season 2 has no
        // cached rows, so both readings are possible without the total.
        seed_title(
            &service,
            46298,
            "series",
            "Hunter x Hunter",
            2011,
            Some("ja"),
            &["Animation"],
            &[(1, 62), (2, 74), (3, 12)],
            &[],
        )
        .await;
        // A title where both readings still fit even with a total.
        seed_title(
            &service,
            901,
            "series",
            "Ambiguous",
            2024,
            Some("ja"),
            &["Animation"],
            &[(1, 10), (2, 100)],
            &[],
        )
        .await;
        service
            .db
            .with_conn(|conn| {
                let hxh: i64 = conn.query_row(
                    "SELECT title_id FROM external_ids WHERE external_id = '46298'",
                    [],
                    |row| row.get(0),
                )?;
                // AniList 11061 ends at 148: S2E1 is the relative 63, not
                // the absolute 1.
                assert_eq!(flat_episode_for(conn, hxh, 2, 1, Some(148))?, Some(63));
                // A chain that ends before season 2 cannot contain it.
                assert_eq!(flat_episode_for(conn, hxh, 2, 1, Some(62))?, None);

                let ambiguous: i64 = conn.query_row(
                    "SELECT title_id FROM external_ids WHERE external_id = '901'",
                    [],
                    |row| row.get(0),
                )?;
                // prior 10: relative 60 and absolute 50 both fit.
                assert_eq!(flat_episode_for(conn, ambiguous, 2, 50, Some(200))?, None);
                // Episode 101 cannot be relative to a 100 episode season,
                // so only the absolute reading is left.
                assert_eq!(
                    flat_episode_for(conn, ambiguous, 2, 101, Some(200))?,
                    Some(101)
                );
                Ok::<_, AppError>(())
            })
            .expect("mapping");
    }

    #[tokio::test]
    async fn pstream_anilist_map_splits_the_bleach_chain() {
        let service = service();
        seed_title(
            &service,
            30984,
            "anime",
            "Bleach",
            2004,
            Some("ja"),
            &["Animation"],
            &[(0, 4), (1, 366), (2, 50)],
            &numbered(1, 50)
                .into_iter()
                .map(|ep| (2, ep))
                .collect::<Vec<_>>(),
        )
        .await;
        seed_anime_map(
            &service,
            30984,
            &[
                (269, 1, 366),
                (116674, 367, 379),
                (159322, 380, 392),
                (169755, 393, 406),
                (185874, 407, 416),
            ],
        );

        let file = TempPackage::new(&package_zip(
            &pstream_manifest(),
            ARGS_MAP_PSTREAM_CODE,
            &[],
        ));
        let installed = install_current(&service, &file).await;
        for (season, episode, expected) in [
            (2, 1, "2/1/367/116674/1/367"),
            (2, 13, "2/13/379/116674/13/379"),
            (2, 14, "2/14/380/159322/1/380"),
            (2, 27, "2/27/393/169755/1/393"),
            (2, 50, "2/50/416/185874/10/416"),
        ] {
            let run = service
                .run(
                    installed.id.clone(),
                    "pstream.resolve".to_string(),
                    Some(serde_json::json!({
                        "tmdbId": 30984,
                        "type": "series",
                        "season": season,
                        "episode": episode,
                    })),
                )
                .await
                .expect("run");
            assert_eq!(
                run.pstreams[0].source_label.as_deref(),
                Some(expected),
                "Bleach S{season} E{episode}"
            );
        }
    }

    #[tokio::test]
    async fn pstream_anilist_map_merges_hxh_and_leaves_season_one_alone() {
        let service = service();
        seed_title(
            &service,
            46298,
            "series",
            "Hunter x Hunter",
            2011,
            Some("ja"),
            &["Animation"],
            &[(1, 62), (2, 74), (3, 12)],
            &numbered(137, 148)
                .into_iter()
                .map(|ep| (3, ep))
                .collect::<Vec<_>>(),
        )
        .await;
        seed_anime_map(&service, 46298, &[(11061, 1, 148)]);
        seed_title(
            &service,
            30983,
            "anime",
            "Detective Conan",
            1996,
            Some("ja"),
            &["Animation"],
            &[(1, 1225)],
            &[(1, 1222)],
        )
        .await;
        // Even a cached Conan map must not change the season 1 request.
        seed_anime_map(&service, 30983, &[(235, 1, 1225)]);

        let file = TempPackage::new(&package_zip(
            &pstream_manifest(),
            ARGS_MAP_PSTREAM_CODE,
            &[],
        ));
        let installed = install_current(&service, &file).await;
        for (tmdb_id, season, episode, expected) in [
            // Season 2 has no rows: the AniList total 148 proves flat 63.
            (46298, 2, 1, "2/1/63/11061/63/63"),
            (46298, 3, 137, "3/137/137/11061/137/137"),
            // Season 1 keeps the old shape: no flat, no AniList fields.
            (30983, 1, 1222, "1/1222/none/none/none/none"),
        ] {
            let run = service
                .run(
                    installed.id.clone(),
                    "pstream.resolve".to_string(),
                    Some(serde_json::json!({
                        "tmdbId": tmdb_id,
                        "type": "series",
                        "season": season,
                        "episode": episode,
                    })),
                )
                .await
                .expect("run");
            assert_eq!(
                run.pstreams[0].source_label.as_deref(),
                Some(expected),
                "tmdb {tmdb_id} S{season} E{episode}"
            );
        }
    }

    #[tokio::test]
    async fn pstream_without_a_map_keeps_the_flat_only_shape() {
        let service = service();
        seed_title(
            &service,
            30984,
            "anime",
            "Bleach",
            2004,
            Some("ja"),
            &["Animation"],
            &[(1, 366), (2, 50)],
            &numbered(1, 50)
                .into_iter()
                .map(|ep| (2, ep))
                .collect::<Vec<_>>(),
        )
        .await;
        let file = TempPackage::new(&package_zip(
            &pstream_manifest(),
            ARGS_MAP_PSTREAM_CODE,
            &[],
        ));
        let installed = install_current(&service, &file).await;
        let run = service
            .run(
                installed.id,
                "pstream.resolve".to_string(),
                Some(serde_json::json!({
                    "tmdbId": 30984,
                    "type": "series",
                    "season": 2,
                    "episode": 1,
                })),
            )
            .await
            .expect("run");
        assert_eq!(
            run.pstreams[0].source_label.as_deref(),
            Some("2/1/367/none/none/none")
        );
    }

    #[tokio::test]
    async fn anime_later_season_request_adds_only_the_metadata_keys() {
        let service = service();
        seed_title(
            &service,
            30984,
            "anime",
            "Bleach",
            2004,
            Some("ja"),
            &["Animation"],
            &[(1, 366), (2, 50)],
            &numbered(1, 50)
                .into_iter()
                .map(|ep| (2, ep))
                .collect::<Vec<_>>(),
        )
        .await;
        seed_anime_map(
            &service,
            30984,
            &[
                (269, 1, 366),
                (116674, 367, 379),
                (159322, 380, 392),
                (169755, 393, 406),
                (185874, 407, 416),
            ],
        );
        let file = TempPackage::new(&package_zip(
            &pstream_manifest(),
            ARGS_KEYS_PSTREAM_CODE,
            &[],
        ));
        let installed = install_current(&service, &file).await;
        let run = service
            .run(
                installed.id,
                "pstream.resolve".to_string(),
                Some(serde_json::json!({
                    "tmdbId": 30984,
                    "type": "series",
                    "season": 2,
                    "episode": 1,
                })),
            )
            .await
            .expect("run");
        assert_eq!(
            run.pstreams[0].source_label.as_deref(),
            Some(
                "absoluteEpisode,anilistEntryEpisode,anilistEntryTitle,anilistEntryYear,anilistFlatEpisode,anilistId,episode,season,title,tmdbId,type,year"
            )
        );
    }

    #[tokio::test]
    async fn vixsrc_movie_and_show_requests_keep_their_shape() {
        let service = service();
        seed_title(
            &service,
            550,
            "movie",
            "A Film",
            2024,
            Some("en"),
            &[],
            &[],
            &[],
        )
        .await;
        seed_title(
            &service,
            900,
            "series",
            "A Show",
            2024,
            Some("en"),
            &["Drama"],
            &[(1, 10), (2, 10)],
            &numbered(1, 10)
                .into_iter()
                .map(|ep| (2, ep))
                .collect::<Vec<_>>(),
        )
        .await;
        let mut vixsrc = pstream_manifest();
        vixsrc.id = "app.marquee.vixsrc".to_string();
        vixsrc.name = "VixSrc".to_string();
        let file = TempPackage::new(&package_zip(&vixsrc, ARGS_KEYS_PSTREAM_CODE, &[]));
        let vixsrc_id = install_current(&service, &file).await.id;
        let mut other = pstream_manifest();
        other.id = "app.marquee.other".to_string();
        other.name = "Other".to_string();
        let other_file = TempPackage::new(&package_zip(&other, PSTREAM_CODE, &[]));
        install_current(&service, &other_file).await;

        let movie = service
            .run(
                vixsrc_id.clone(),
                "pstream.resolve".to_string(),
                Some(serde_json::json!({ "tmdbId": 550, "type": "movie" })),
            )
            .await
            .expect("movie run");
        assert_eq!(
            movie.pstreams[0].source_label.as_deref(),
            Some("title,tmdbId,type,year")
        );
        let show = service
            .run(
                vixsrc_id,
                "pstream.resolve".to_string(),
                Some(serde_json::json!({
                    "tmdbId": 900,
                    "type": "series",
                    "season": 2,
                    "episode": 1,
                })),
            )
            .await
            .expect("show run");
        assert_eq!(
            show.pstreams[0].source_label.as_deref(),
            Some("episode,season,title,tmdbId,type,year")
        );
        let list = service.list().await.expect("list");
        let vixsrc_position = list
            .iter()
            .position(|entry| entry.id == "app.marquee.vixsrc")
            .expect("vixsrc row");
        let other_position = list
            .iter()
            .position(|entry| entry.id == "app.marquee.other")
            .expect("other row");
        assert!(vixsrc_position < other_position, "VixSrc stays first");
    }

    #[tokio::test]
    async fn pstream_run_drops_bad_rows_and_logs_warnings() {
        let service = service();
        let file = TempPackage::new(&package_zip(&pstream_manifest(), PSTREAM_CODE, &[]));
        let installed = install_current(&service, &file).await;
        let run = service
            .run(
                installed.id.clone(),
                "pstream.resolve".to_string(),
                Some(serde_json::json!({ "tmdbId": 550, "type": "movie", "imdbId": "tt0137523" })),
            )
            .await
            .expect("pstream run");
        assert_eq!(run.pstreams.len(), 1);
        assert_eq!(run.embeds.len(), 1);
        assert_eq!(run.dropped, 2);
        assert!(run.pstreams[0].needs_proxy);
        let logs = service
            .logs_scoped(Scope::maintenance(), installed.id.clone(), Some(50))
            .await
            .expect("logs");
        assert!(logs
            .iter()
            .any(|entry| entry.message.contains("dropped pstream")));
    }

    const PSTREAM_EMBED_CODE: &str = r#"
globalThis.marquee = {
  "pstream.resolve"(args) {
    return {
      streams: [{ url: "https://example.com/direct.mp4", kind: "mp4" }],
      embeds: ["https://example.com/embed/1", "http://bad.example/"]
    };
  },
  "pstream.embed"(args) {
    if (!args || typeof args.url !== "string") return { streams: [], embeds: [] };
    return {
      streams: [
        { url: "https://example.com/embedded.mp4", kind: "mp4" },
        { url: "http://192.168.50.20/leak.mp4", kind: "mp4" }
      ],
      embeds: []
    };
  }
};
"#;

    #[tokio::test]
    async fn pstream_embed_resolves_a_link_into_playable_streams() {
        let service = service();
        let file = TempPackage::new(&package_zip(&pstream_manifest(), PSTREAM_EMBED_CODE, &[]));
        let installed = install_current(&service, &file).await;
        assert!(
            installed.embed_resolver,
            "the stored code defines pstream.embed"
        );

        let run = service
            .run(
                installed.id.clone(),
                "pstream.embed".to_string(),
                Some(serde_json::json!({
                    "url": "https://example.com/embed/1",
                    "tmdbId": 550,
                    "type": "movie"
                })),
            )
            .await
            .expect("embed run");

        assert_eq!(run.pstreams.len(), 1, "the private row must be dropped");
        assert_eq!(run.pstreams[0].url, "https://example.com/embedded.mp4");
        assert_eq!(run.pstreams[0].kind, crate::ext::manifest::StreamKind::Mp4);
    }

    #[tokio::test]
    async fn pstream_embed_refuses_a_link_that_is_not_public_https() {
        let service = service();
        let file = TempPackage::new(&package_zip(&pstream_manifest(), PSTREAM_EMBED_CODE, &[]));
        let installed = install_current(&service, &file).await;
        for url in [
            "",
            "http://example.com/embed/1",
            "https://192.168.50.20/embed/1",
            "https://user:secret@example.com/embed/1",
        ] {
            let error = service
                .run(
                    installed.id.clone(),
                    "pstream.embed".to_string(),
                    Some(serde_json::json!({
                        "url": url,
                        "tmdbId": 550,
                        "type": "movie"
                    })),
                )
                .await
                .expect_err("bad link");
            assert_eq!(error.code.as_str(), "VALIDATION", "{url}");
        }
    }

    #[tokio::test]
    async fn a_package_without_an_embed_resolver_is_reported_honestly() {
        let service = service();
        let file = TempPackage::new(&package_zip(&pstream_manifest(), PSTREAM_CODE, &[]));
        let installed = install_current(&service, &file).await;
        assert!(
            !installed.embed_resolver,
            "resolve only is not an embed resolver"
        );
        assert!(
            defines_embed_resolver(b"globalThis.marquee = { \"pstream.embed\"() {} };"),
            "a literal pstream.embed key counts as a resolver"
        );
        assert!(
            !defines_embed_resolver(b"globalThis.marquee = {};"),
            "code without the key is not a resolver"
        );
    }

    #[tokio::test]
    async fn pstream_open_validates_a_handoff_url() {
        let service = service();
        let file = TempPackage::new(&package_zip(&pstream_manifest(), PSTREAM_CODE, &[]));
        let installed = install_current(&service, &file).await;
        let opened = service
            .open(
                installed.id.clone(),
                "https://example.com/embed/1".to_string(),
            )
            .await
            .expect("open");
        assert_eq!(opened.display_host, "example.com");
        let error = service
            .open(installed.id.clone(), "http://192.168.50.20/x".to_string())
            .await
            .expect_err("private");
        assert_eq!(error.code.as_str(), "EXT_DENIED");
    }

    #[tokio::test]
    async fn aether_pack_import_installs_disabled_and_drops_bad_entries() {
        let service = service();
        let dir = std::env::temp_dir().join("marquee-aether-tests");
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("pack.json");
        let pack = serde_json::json!({
            "version": "1.0.0",
            "sources": [
                {
                    "id": "app.marquee.aether-example",
                    "name": "Example Scraper",
                    "version": "1.0.0",
                    "hosts": ["https://media.example.com"],
                    "code": "globalThis.marquee = { \"pstream.resolve\"() { return { streams: [{ url: \"https://media.example.com/video.mp4\", kind: \"mp4\" }] }; } };",
                    "meta": { "fourK": true, "dualAudio": true, "subtitles": true, "ads": false }
                },
                {
                    "id": "app.marquee.aether-paid",
                    "name": "Paid Scraper",
                    "version": "1.0.0",
                    "hosts": ["https://netflix.com"],
                    "code": "globalThis.marquee = { \"pstream.resolve\"() { return { streams: [] }; } };"
                }
            ]
        });
        std::fs::write(&path, pack.to_string()).expect("write pack");
        let result = service
            .aether_import(path.to_string_lossy().into_owned(), "test".to_string())
            .await
            .expect("import");
        assert_eq!(
            result.installed,
            vec!["app.marquee.aether-example".to_string()]
        );
        assert_eq!(result.dropped, 1);
        assert_eq!(result.warnings.len(), 1);
        let list = service.list().await.expect("list");
        let row = list
            .iter()
            .find(|entry| entry.id == "app.marquee.aether-example")
            .expect("installed row");
        assert_eq!(row.trust, "community");
        assert!(!row.enabled);
        assert_eq!(row.api_version, "1.1");
        assert!(row.capabilities.contains(&"pstream".to_string()));
        let meta = row.aether.as_ref().expect("meta");
        assert!(meta.four_k);
        assert!(meta.subtitles);
        let run = service
            .run(
                "app.marquee.aether-example".to_string(),
                "pstream.resolve".to_string(),
                Some(serde_json::json!({ "tmdbId": 550, "type": "movie" })),
            )
            .await
            .expect_err("disabled");
        assert_eq!(run.code.as_str(), "EXT_DISABLED");
        service
            .toggle_scoped(
                Scope::maintenance(),
                "app.marquee.aether-example".to_string(),
                true,
            )
            .await
            .expect("enable");
        let run = service
            .run(
                "app.marquee.aether-example".to_string(),
                "pstream.resolve".to_string(),
                Some(serde_json::json!({ "tmdbId": 550, "type": "movie" })),
            )
            .await
            .expect("enabled run");
        assert_eq!(run.pstreams.len(), 1);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn aether_pack_malformed_is_invalid() {
        let service = service();
        let dir = std::env::temp_dir().join("marquee-aether-tests");
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("bad-pack.json");
        std::fs::write(&path, r#"{"sources": "nope"}"#).expect("write pack");
        let error = service
            .aether_import(path.to_string_lossy().into_owned(), "test".to_string())
            .await
            .expect_err("malformed");
        assert_eq!(error.code.as_str(), "EXT_INVALID");
        let _ = std::fs::remove_file(&path);
    }

    fn verify_target(
        index: usize,
        url: Url,
        headers: Vec<(String, String)>,
        needs_proxy: bool,
        probe_kind: ProbeKind,
    ) -> ProbeTarget {
        ProbeTarget {
            index,
            kind: match probe_kind {
                ProbeKind::Hls => "hls".to_string(),
                ProbeKind::Mp4 => "mp4".to_string(),
            },
            url: Some(url),
            headers,
            needs_proxy,
            probe_kind,
        }
    }

    fn mock_url(mock: &crate::jellyfin::mock::MockJellyfin, suffix: &str) -> Url {
        Url::parse(&format!(
            "{}/{suffix}",
            mock.base_url().as_str().trim_end_matches('/')
        ))
        .expect("mock url")
    }

    /// A headered HLS row is probed through the same loopback proxy the player
    /// uses. A 404 here is a dead server the picker must not offer first.
    #[tokio::test]
    async fn verify_reports_a_proxied_404_row_dead() {
        use crate::jellyfin::mock::{MockJellyfin, Reply};

        let mock = MockJellyfin::start(|_| Reply::status(404));
        let target = verify_target(
            0,
            mock_url(&mock, "master.m3u8"),
            vec![("referer".to_string(), "https://example.com/".to_string())],
            true,
            ProbeKind::Hls,
        );
        let result = verify_targets(
            &Mutex::new(HashMap::new()),
            (
                MAINTENANCE_TENANT_ID,
                "app.marquee.verify".to_string(),
                550,
                "movie".to_string(),
                0,
                0,
            ),
            &Arc::new(PstreamProxy::new()),
            vec![target],
            Duration::from_secs(2),
            Duration::from_secs(5),
            4,
        )
        .await;
        assert_eq!(result.results.len(), 1);
        assert_eq!(verify_state(&result.results[0]), VerifyState::Dead);
        assert_eq!(result.results[0].detail.as_deref(), Some("status 404"));
        assert_eq!(mock.requests().len(), 1, "the proxy path is checked once");
    }

    /// A proxied row that answers a playlist stays alive.
    #[tokio::test]
    async fn verify_keeps_a_proxied_hls_row_alive() {
        use crate::jellyfin::mock::{MockJellyfin, Reply};

        let mock = MockJellyfin::start(|_| {
            Reply::bytes(200, "application/vnd.apple.mpegurl", b"#EXTM3U\n".to_vec())
        });
        let target = verify_target(
            0,
            mock_url(&mock, "master.m3u8"),
            vec![("referer".to_string(), "https://example.com/".to_string())],
            true,
            ProbeKind::Hls,
        );
        let result = verify_targets(
            &Mutex::new(HashMap::new()),
            (
                MAINTENANCE_TENANT_ID,
                "app.marquee.verify".to_string(),
                550,
                "movie".to_string(),
                0,
                0,
            ),
            &Arc::new(PstreamProxy::new()),
            vec![target],
            Duration::from_secs(2),
            Duration::from_secs(5),
            4,
        )
        .await;
        assert_eq!(result.results.len(), 1);
        assert_eq!(verify_state(&result.results[0]), VerifyState::Alive);
        assert_eq!(result.results[0].kind, "hls");
        assert_eq!(mock.requests().len(), 1);
    }

    /// A proxied 500 can be a rate limit or a challenge. It stays unknown so
    /// the player may still try it; only a 404 is proven dead.
    #[tokio::test]
    async fn verify_leaves_a_proxied_500_row_unknown() {
        use crate::jellyfin::mock::{MockJellyfin, Reply};

        let mock = MockJellyfin::start(|_| Reply::status(500));
        let target = verify_target(
            0,
            mock_url(&mock, "master.m3u8"),
            vec![("referer".to_string(), "https://example.com/".to_string())],
            true,
            ProbeKind::Hls,
        );
        let result = verify_targets(
            &Mutex::new(HashMap::new()),
            (
                MAINTENANCE_TENANT_ID,
                "app.marquee.verify".to_string(),
                550,
                "movie".to_string(),
                0,
                0,
            ),
            &Arc::new(PstreamProxy::new()),
            vec![target],
            Duration::from_secs(2),
            Duration::from_secs(5),
            4,
        )
        .await;
        assert_eq!(result.results.len(), 1);
        assert_eq!(verify_state(&result.results[0]), VerifyState::Unknown);
        assert_eq!(mock.requests().len(), 1);
    }

    #[tokio::test]
    async fn verify_reports_a_404_playlist_dead() {
        use crate::jellyfin::mock::{MockJellyfin, Reply};

        let mock = MockJellyfin::start(|_| Reply::status(404));
        let target = verify_target(
            0,
            mock_url(&mock, "missing.m3u8"),
            Vec::new(),
            false,
            ProbeKind::Hls,
        );
        let result = verify_targets(
            &Mutex::new(HashMap::new()),
            (
                MAINTENANCE_TENANT_ID,
                "app.marquee.verify".to_string(),
                550,
                "movie".to_string(),
                0,
                0,
            ),
            &Arc::new(PstreamProxy::new()),
            vec![target],
            Duration::from_secs(2),
            Duration::from_secs(5),
            4,
        )
        .await;
        assert_eq!(verify_state(&result.results[0]), VerifyState::Dead);
        assert_eq!(result.results[0].detail.as_deref(), Some("status 404"));
    }

    #[tokio::test]
    async fn verify_reports_a_slow_probe_unknown_not_dead() {
        use crate::jellyfin::mock::{MockJellyfin, Reply};

        let mock = MockJellyfin::start(|_| {
            std::thread::sleep(Duration::from_millis(900));
            Reply::bytes(200, "application/vnd.apple.mpegurl", b"#EXTM3U\n".to_vec())
        });
        let target = verify_target(
            0,
            mock_url(&mock, "slow.m3u8"),
            Vec::new(),
            false,
            ProbeKind::Hls,
        );
        let result = verify_targets(
            &Mutex::new(HashMap::new()),
            (
                MAINTENANCE_TENANT_ID,
                "app.marquee.verify".to_string(),
                550,
                "movie".to_string(),
                0,
                0,
            ),
            &Arc::new(PstreamProxy::new()),
            vec![target],
            Duration::from_millis(150),
            Duration::from_secs(3),
            4,
        )
        .await;
        assert_eq!(verify_state(&result.results[0]), VerifyState::Unknown);
        assert_eq!(result.results[0].detail.as_deref(), Some("unverified"));
    }

    /// A host that rejects a one byte Range with 403 serves the same file to a
    /// plain GET. The probe must fall back and keep the row alive.
    #[tokio::test]
    async fn verify_range_hostile_mp4_falls_back_to_a_plain_get() {
        use crate::jellyfin::mock::{MockJellyfin, Reply};

        let mock = MockJellyfin::start(|request| {
            if request.headers.contains_key("range") {
                Reply::status(403)
            } else {
                Reply::bytes(200, "video/mp4", vec![0, 1, 2, 3])
            }
        });
        let target = verify_target(
            0,
            mock_url(&mock, "film.mp4"),
            Vec::new(),
            false,
            ProbeKind::Mp4,
        );
        let result = verify_targets(
            &Mutex::new(HashMap::new()),
            (
                MAINTENANCE_TENANT_ID,
                "app.marquee.verify".to_string(),
                550,
                "movie".to_string(),
                0,
                0,
            ),
            &Arc::new(PstreamProxy::new()),
            vec![target],
            Duration::from_secs(2),
            Duration::from_secs(5),
            4,
        )
        .await;
        assert_eq!(verify_state(&result.results[0]), VerifyState::Alive);
        let requests = mock.requests();
        assert!(requests.iter().any(|r| r.headers.contains_key("range")));
        assert!(requests.iter().any(|r| !r.headers.contains_key("range")));
    }

    /// Eight slow rows with four workers: the peak in-flight count must stay
    /// at four, and all rows still finish inside the total budget.
    #[tokio::test]
    async fn verify_caps_concurrency_at_four() {
        use crate::jellyfin::mock::{MockJellyfin, Reply};

        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let mock_active = Arc::clone(&active);
        let mock_peak = Arc::clone(&peak);
        let mock = MockJellyfin::start(move |_| {
            let now = mock_active.fetch_add(1, Ordering::SeqCst) + 1;
            mock_peak.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(180));
            mock_active.fetch_sub(1, Ordering::SeqCst);
            Reply::bytes(200, "video/mp4", vec![0, 1, 2, 3])
        });
        let targets = (0..8)
            .map(|index| {
                verify_target(
                    index,
                    mock_url(&mock, &format!("film-{index}.mp4")),
                    Vec::new(),
                    false,
                    ProbeKind::Mp4,
                )
            })
            .collect();
        let result = verify_targets(
            &Mutex::new(HashMap::new()),
            (
                MAINTENANCE_TENANT_ID,
                "app.marquee.verify".to_string(),
                550,
                "movie".to_string(),
                0,
                0,
            ),
            &Arc::new(PstreamProxy::new()),
            targets,
            Duration::from_secs(2),
            Duration::from_secs(5),
            VERIFY_CONCURRENCY,
        )
        .await;
        assert!(result.results.iter().all(|row| row.alive));
        assert!(
            peak.load(Ordering::SeqCst) <= 4,
            "peak: {}",
            peak.load(Ordering::SeqCst)
        );
        assert!(peak.load(Ordering::SeqCst) > 1, "probes did not overlap");
    }

    /// The total budget stops new probes but keeps every answer it already
    /// has. The first wave finishes alive; the queued wave reports unknown.
    /// No row is flipped to dead by the budget boundary.
    #[tokio::test]
    async fn verify_budget_never_flips_rows_to_dead() {
        use crate::jellyfin::mock::{MockJellyfin, Reply};

        let mock = MockJellyfin::start(|_| {
            std::thread::sleep(Duration::from_millis(500));
            Reply::bytes(200, "video/mp4", vec![0, 1])
        });
        let targets = (0..8)
            .map(|index| {
                verify_target(
                    index,
                    mock_url(&mock, &format!("film-{index}.mp4")),
                    Vec::new(),
                    false,
                    ProbeKind::Mp4,
                )
            })
            .collect();
        let result = verify_targets(
            &Mutex::new(HashMap::new()),
            (
                MAINTENANCE_TENANT_ID,
                "app.marquee.verify".to_string(),
                550,
                "movie".to_string(),
                0,
                0,
            ),
            &Arc::new(PstreamProxy::new()),
            targets,
            Duration::from_secs(3),
            Duration::from_millis(300),
            VERIFY_CONCURRENCY,
        )
        .await;
        assert_eq!(result.results.len(), 8);
        let alive = result
            .results
            .iter()
            .filter(|row| verify_state(row) == VerifyState::Alive)
            .count();
        let unknown = result
            .results
            .iter()
            .filter(|row| verify_state(row) == VerifyState::Unknown)
            .count();
        let dead = result
            .results
            .iter()
            .filter(|row| verify_state(row) == VerifyState::Dead)
            .count();
        assert_eq!(alive, 4, "the finished wave must stay alive");
        assert_eq!(unknown, 4, "the queued wave must end unknown");
        assert_eq!(dead, 0, "the budget must never prove a row dead");
    }

    /// Autoplay picks the first alive row, then the first unknown row. A dead
    /// row is never chosen while either of the others exists.
    #[cfg(test)]
    fn first_playable(states: &[VerifyState]) -> Option<usize> {
        states
            .iter()
            .position(|state| *state == VerifyState::Alive)
            .or_else(|| {
                states
                    .iter()
                    .position(|state| *state == VerifyState::Unknown)
            })
    }

    #[test]
    fn autoplay_pick_prefers_alive_then_unknown() {
        assert_eq!(first_playable(&[]), None);
        assert_eq!(first_playable(&[VerifyState::Dead]), None);
        assert_eq!(
            first_playable(&[VerifyState::Dead, VerifyState::Unknown, VerifyState::Alive,]),
            Some(2)
        );
        assert_eq!(
            first_playable(&[VerifyState::Dead, VerifyState::Unknown]),
            Some(1)
        );
    }

    /// The list order from `extension_list` is VixSrc, Aether, AniKoto,
    /// HiAnime, AniFlow. Anime must still try AniKoto first, then HiAnime,
    /// even when VixSrc answered alive first.
    #[test]
    fn anime_autoplay_tries_anikoto_then_hianime_before_any_other_package() {
        let rows = [
            AutoplayCandidate {
                extension_id: "app.marquee.vixsrc",
                index: 0,
                state: VerifyState::Alive,
                proxied: false,
                embed_only: false,
            },
            AutoplayCandidate {
                extension_id: "app.marquee.aether",
                index: 0,
                state: VerifyState::Alive,
                proxied: false,
                embed_only: false,
            },
            AutoplayCandidate {
                extension_id: "app.marquee.anikoto",
                index: 1,
                state: VerifyState::Alive,
                proxied: true,
                embed_only: false,
            },
            AutoplayCandidate {
                extension_id: "app.marquee.hianime",
                index: 0,
                state: VerifyState::Alive,
                proxied: true,
                embed_only: false,
            },
            AutoplayCandidate {
                extension_id: "app.marquee.aniflow",
                index: 0,
                state: VerifyState::Alive,
                proxied: true,
                embed_only: false,
            },
        ];
        let first = autoplay_pick(&rows, true).expect("an anime candidate");
        assert_eq!(first.extension_id, "app.marquee.anikoto");
        assert_eq!(first.index, 1);
        let rest: Vec<_> = rows
            .iter()
            .filter(|row| row.extension_id != first.extension_id)
            .copied()
            .collect();
        let second = autoplay_pick(&rest, true).expect("a second anime candidate");
        assert_eq!(second.extension_id, "app.marquee.hianime");
    }

    /// Shows and films keep the old byte for byte order: VixSrc, then Aether,
    /// then the rest. Installing anime packs changes nothing for them.
    #[test]
    fn show_and_movie_autoplay_order_stays_vixsrc_then_aether() {
        let rows = [
            AutoplayCandidate {
                extension_id: "app.marquee.anikoto",
                index: 0,
                state: VerifyState::Alive,
                proxied: false,
                embed_only: false,
            },
            AutoplayCandidate {
                extension_id: "app.marquee.hianime",
                index: 0,
                state: VerifyState::Alive,
                proxied: false,
                embed_only: false,
            },
            AutoplayCandidate {
                extension_id: "app.marquee.aether",
                index: 2,
                state: VerifyState::Unknown,
                proxied: false,
                embed_only: false,
            },
            AutoplayCandidate {
                extension_id: "app.marquee.vixsrc",
                index: 1,
                state: VerifyState::Unknown,
                proxied: false,
                embed_only: false,
            },
        ];
        let first = autoplay_pick(&rows, false).expect("a show candidate");
        assert_eq!(first.extension_id, "app.marquee.vixsrc");
        assert_eq!(first.index, 1);
        let rest: Vec<_> = rows
            .iter()
            .filter(|row| row.extension_id != first.extension_id)
            .copied()
            .collect();
        assert_eq!(
            autoplay_pick(&rest, false).map(|row| row.extension_id),
            Some("app.marquee.aether")
        );
    }

    /// An embed link and an unchecked proxied row from another package stay
    /// listed, but neither jumps ahead of the two trusted anime sources.
    #[test]
    fn dubious_rows_wait_until_preferred_sources_are_exhausted() {
        let rows = [
            AutoplayCandidate {
                extension_id: "app.marquee.aniflow",
                index: 0,
                state: VerifyState::Alive,
                proxied: true,
                embed_only: true,
            },
            AutoplayCandidate {
                extension_id: "app.marquee.aniflow",
                index: 1,
                state: VerifyState::Unknown,
                proxied: true,
                embed_only: false,
            },
            AutoplayCandidate {
                extension_id: "app.marquee.anikoto",
                index: 3,
                state: VerifyState::Unknown,
                proxied: true,
                embed_only: false,
            },
        ];
        let first = autoplay_pick(&rows, true).expect("a trusted anime candidate");
        assert_eq!(first.extension_id, "app.marquee.anikoto");
        let rest: Vec<_> = rows
            .iter()
            .filter(|row| row.extension_id != first.extension_id)
            .copied()
            .collect();
        // Once the preferred source is gone, the ordinary row comes before the
        // embed. Nothing is hidden and nothing is proved dead by the budget.
        assert_eq!(autoplay_pick(&rest, true).map(|row| row.index), Some(1));
        let only_embed: Vec<_> = rest.iter().filter(|row| row.embed_only).copied().collect();
        assert_eq!(
            autoplay_pick(&only_embed, true).map(|row| row.index),
            Some(0)
        );
    }

    /// The six AniFlow rows name servers, not qualities. One 1080p option is
    /// the honest menu; no server name belongs in it.
    #[test]
    fn aniflow_server_labels_share_one_honest_quality() {
        let labels = [
            "1080p · Kitty (Sub)",
            "1080p · Katana",
            "1080p · Flow",
            "1080p · Yuri",
            "1080p · Zuri",
            "1080p · Buzz",
        ];
        let tokens: Vec<_> = labels
            .iter()
            .map(|label| honest_quality_label(label))
            .collect();
        assert!(tokens.iter().all(|token| token.as_deref() == Some("1080P")));
        assert_eq!(distinct_quality_count(&labels), 1);
        assert_eq!(honest_quality_label("Katana"), None);
        assert_eq!(honest_quality_label(""), None);
        assert_eq!(honest_quality_label("1920x1080").as_deref(), Some("1080P"));
    }

    /// A caption choice is identified by language and label, never by the
    /// file or the quality that delivered it. Changing 1080p to 720p must not
    /// drop English, even when the caption URLs change with the new plan.
    #[test]
    fn subtitle_selection_carries_across_a_quality_change() {
        let before = ["en|English", "it|Italian", "de|German"];
        let after = [
            "en|English (proxied)",
            "ar|Arabic",
            "it|Italian",
            "de|German",
        ];
        assert_eq!(
            subtitle_carries_over(&before, &after, "it|Italian"),
            Some(2)
        );
        let reordered = ["de|German", "it|Italian", "en|English"];
        assert_eq!(
            subtitle_carries_over(&before, &reordered, "en|English"),
            Some(2)
        );
        assert_eq!(subtitle_carries_over(&before, &reordered, "off"), None);
        assert_eq!(
            subtitle_carries_over(&before, &["fr|French"], "it|Italian"),
            None
        );
    }

    #[tokio::test]
    async fn verify_caches_results_for_the_ttl() {
        use crate::jellyfin::mock::{MockJellyfin, Reply};

        let requests = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&requests);
        let mock = MockJellyfin::start(move |_| {
            counted.fetch_add(1, Ordering::SeqCst);
            Reply::bytes(200, "video/mp4", vec![0, 1])
        });
        let target = || {
            verify_target(
                0,
                mock_url(&mock, "film.mp4"),
                Vec::new(),
                false,
                ProbeKind::Mp4,
            )
        };
        let cache = Mutex::new(HashMap::new());
        let key = (
            MAINTENANCE_TENANT_ID,
            "app.marquee.verify".to_string(),
            550,
            "movie".to_string(),
            0,
            0,
        );
        let first = verify_targets(
            &cache,
            key.clone(),
            &Arc::new(PstreamProxy::new()),
            vec![target()],
            Duration::from_secs(2),
            Duration::from_secs(5),
            4,
        )
        .await;
        let second = verify_targets(
            &cache,
            key,
            &Arc::new(PstreamProxy::new()),
            vec![target()],
            Duration::from_secs(2),
            Duration::from_secs(5),
            4,
        )
        .await;
        assert!(first.results[0].alive && second.results[0].alive);
        assert_eq!(requests.load(Ordering::SeqCst), 1, "the cache was not used");
        assert_eq!(first.verified_at, second.verified_at);
    }

    #[tokio::test]
    async fn verify_refuses_unknown_and_disabled_packages() {
        let service = service();
        let input = || ExtVerifyInput {
            extension_id: "app.marquee.not-installed".to_string(),
            tmdb_id: 550,
            media_type: "movie".to_string(),
            season: None,
            episode: None,
            imdb_id: None,
        };
        let error = service
            .verify(Arc::new(PstreamProxy::new()), input())
            .await
            .expect_err("unknown");
        assert_eq!(error.code.as_str(), "NOT_FOUND");

        let file = TempPackage::new(&package_zip(&pstream_manifest(), PSTREAM_CODE, &[]));
        let installed = install_current(&service, &file).await;
        service
            .toggle_scoped(Scope::maintenance(), installed.id.clone(), false)
            .await
            .expect("disable");
        let error = service
            .verify(
                Arc::new(PstreamProxy::new()),
                ExtVerifyInput {
                    extension_id: installed.id,
                    tmdb_id: 550,
                    media_type: "movie".to_string(),
                    season: None,
                    episode: None,
                    imdb_id: None,
                },
            )
            .await
            .expect_err("disabled");
        assert_eq!(error.code.as_str(), "EXT_DISABLED");
    }
}
