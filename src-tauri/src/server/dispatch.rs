// Command dispatch for POST /api/invoke. The headless server implements the
// bootstrap, settings, library read and per-user state write commands against
// the copied core. Every other command name returns the structured
// NOT_IMPLEMENTED error so callers can tell an unimplemented route from a
// failure.
//
// Identity comes only from the Remote-User subject that the front proxy
// middleware verified. It is resolved to one user and tenant before any
// command runs, and all user-owned data access goes through db::scoped.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use futures_util::stream::{self, StreamExt};

use crate::db::catalog;
use crate::db::now_secs;
use crate::db::scoped::{self, Scope};
use crate::db::settings::{AppSettings, SettingsPatch};
use crate::domain::{
    Bootstrap, BrowseInput, BrowsePage, CalendarInput, CalendarPayload, ContinueListInput,
    ExtVerifyInput, ExtVerifyResult, HistoryClearResult, HistoryListInput, HomePayload,
    LibraryEntryDto, LibraryListInput, LibraryUpsertInput, MediaServerSummary, ProgressSetInput,
    ProgressSummary, ProviderDto, SearchInput, SearchPage, SeasonDetailDto, SeasonDetailInput,
    Section, SourceState, TitleDetail, TitleDetailInput, TitleSummary, TmdbKeyStatus,
    TmdbTestResult,
};
use crate::error::{AppError, AppResult, ErrorCode};
use crate::ext::install::ExtensionInspect;
use crate::ext::pstream::{valid_extension_id, PstreamPlanInput, PstreamProgressInput};
use crate::ext::service::{ExtensionHealth, ExtensionInfo, ExtensionLogEntry, ExtensionRunResult};
use crate::player::PlaybackPlan;
use crate::security::keyring::{
    delete_server_tmdb_key, delete_tmdb_key_for_subject, write_server_tmdb_key,
    write_tmdb_key_for_subject, Credential,
};
use crate::state::AppState;
use crate::tmdb::normalize::NormalizedTitle;

use super::browser_check as browser_check_dispatch;
use super::external_open;
use super::media;
use super::stremio as stremio_dispatch;

const CALENDAR_REQUESTS_AT_ONCE: usize = 8;

#[derive(Debug, Clone, Deserialize)]
pub struct InvokeRequest {
    pub command: String,
    #[serde(default)]
    pub args: Value,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppInfo {
    pub name: &'static str,
    pub version: &'static str,
    pub platform: &'static str,
    pub arch: &'static str,
    pub demo: bool,
    pub schema_version: i64,
    pub tmdb_key_present: bool,
}

pub async fn dispatch(state: &AppState, subject: &str, request: InvokeRequest) -> AppResult<Value> {
    let args = normalize_args(request.args);
    let subject = subject.to_string();
    let subject_for_scope = subject.clone();
    let scope: Scope = state
        .db
        .run(move |conn| scoped::resolve_or_claim(conn, &subject_for_scope))
        .await?;
    match request.command.as_str() {
        "app_info" => to_value(app_info(state, &subject)),
        "bootstrap" => to_value(bootstrap(state, scope, &subject).await?),
        "settings_get" => to_value(settings_get(state, scope).await?),
        "settings_update" => to_value(settings_update(state, scope, &args).await?),
        "tmdb_set_key" => to_value(tmdb_set_key(state, scope, &subject, &args).await?),
        "tmdb_test_key" => to_value(tmdb_test_key(state, &subject, &args).await?),
        "tmdb_clear_key" => to_value(tmdb_clear_key(state, scope, &subject, &args).await?),
        "library_list" => to_value(library_list(state, scope, &args).await?),
        "library_upsert" => to_value(library_upsert(state, scope, &args).await?),
        "library_remove" => to_value(library_remove(state, scope, &args).await?),
        "continue_list" => to_value(continue_list(state, scope, &args).await?),
        "progress_set" => to_value(progress_set(state, scope, &args).await?),
        "history_list" => to_value(history_list(state, scope, &args).await?),
        "history_clear" => to_value(history_clear(state, scope).await?),
        "catalog_home" => to_value(catalog_home(state, scope, &subject).await?),
        "catalog_search" => to_value(catalog_search(state, scope, &subject, &args).await?),
        "catalog_browse" => to_value(catalog_browse(state, scope, &subject, &args).await?),
        "calendar" => to_value(calendar(state, scope, &subject, &args).await?),
        "providers_list" => to_value(providers_list(state, scope).await?),
        "title_detail" => to_value(title_detail(state, scope, &subject, &args).await?),
        "season_detail" => to_value(season_detail(state, scope, &subject, &args).await?),
        "player_source" => to_value(player_source(state, scope, &subject, &args).await?),
        "player_native_close" => to_value(player_native_close(state, &subject, &args).await?),
        "extension_list" => to_value(extension_list(state, scope).await?),
        "extension_plan" => to_value(extension_plan(state, scope, &subject, &args).await?),
        "extension_run" => to_value(extension_run(state, scope, &args).await?),
        "extension_inspect" => to_value(extension_inspect(state, scope, &subject, &args).await?),
        "extension_install" => to_value(extension_install(state, scope, &subject, &args).await?),
        "extension_remove" => to_value(extension_remove(state, scope, &args).await?),
        "extension_toggle" => to_value(extension_toggle(state, scope, &args).await?),
        "extension_health" => to_value(extension_health(state, scope, &args).await?),
        "extension_logs" => to_value(extension_logs(state, scope, &args).await?),
        "extension_verify" => to_value(extension_verify(state, scope, &args).await?),
        // The bundled frontend calls extension_progress. Both names reach the
        // same tenant-bound handler; the _set name stays for compatibility.
        "extension_progress" | "extension_progress_set" => {
            to_value(extension_progress_set(state, scope, &subject, &args).await?)
        }
        "aether_pack_import" => to_value(aether_pack_import(state, scope, &args).await?),
        "browser_check_probe" => to_value(
            browser_check_dispatch::browser_check_probe(state, scope, &subject, &args).await?,
        ),
        "browser_check_open" => {
            to_value(browser_check_dispatch::browser_check_open(state, scope, &args).await?)
        }
        "browser_check_poll" => {
            to_value(browser_check_dispatch::browser_check_poll(state, scope, &args).await?)
        }
        "browser_check_cancel" => {
            to_value(browser_check_dispatch::browser_check_cancel(state, scope, &args).await?)
        }
        "media_server_list" => to_value(media::media_server_list(state, scope, &args).await?),
        "media_server_add" => to_value(media::media_server_add(state, scope, &args).await?),
        "jellyfin_quick_connect_start" => {
            to_value(media::jellyfin_quick_connect_start(state, scope, &args).await?)
        }
        "jellyfin_quick_connect_poll" => {
            to_value(media::jellyfin_quick_connect_poll(state, scope, &args).await?)
        }
        "jellyfin_quick_connect_cancel" => {
            to_value(media::jellyfin_quick_connect_cancel(state, scope, &args).await?)
        }
        "plex_pin_start" => to_value(media::plex_pin_start(state, scope, &args).await?),
        "plex_pin_complete" => to_value(media::plex_pin_complete(state, scope, &args).await?),
        "plex_open_link" => to_value(media::plex_open_link(&args).await?),
        "media_server_test" => to_value(media::media_server_test(state, scope, &args).await?),
        "media_server_remove" => to_value(media::media_server_remove(state, scope, &args).await?),
        "media_server_browse" => to_value(media::media_server_browse(state, scope, &args).await?),
        "media_playback_plan" => to_value(media::media_playback_plan(state, scope, &args).await?),
        "media_transcode_stop" => to_value(media::media_transcode_stop(state, scope, &args).await?),
        "media_progress_set" => to_value(media::media_progress_set(state, scope, &args).await?),
        "media_continue_list" => to_value(media::media_continue_list(state, scope, &args).await?),
        "media_playback_open" => to_value(media::media_playback_open(state, scope, &args).await?),
        "media_server_open" => to_value(media::media_server_open(state, scope, &args).await?),
        "stremio_addon_add" => {
            to_value(stremio_dispatch::stremio_addon_add(state, scope, &args).await?)
        }
        "stremio_addon_list" => {
            to_value(stremio_dispatch::stremio_addon_list(state, scope, &args).await?)
        }
        "stremio_addon_remove" => {
            to_value(stremio_dispatch::stremio_addon_remove(state, scope, &args).await?)
        }
        "stremio_addon_toggle" => {
            to_value(stremio_dispatch::stremio_addon_toggle(state, scope, &args).await?)
        }
        "stremio_addon_streams" => {
            to_value(stremio_dispatch::stremio_addon_streams(state, scope, &args).await?)
        }
        "stremio_addon_health" => {
            to_value(stremio_dispatch::stremio_addon_health(state, scope, &args).await?)
        }
        "stremio_addon_open" => {
            to_value(stremio_dispatch::stremio_addon_open(state, scope, &args).await?)
        }
        "stremio_addon_plan" => {
            to_value(stremio_dispatch::stremio_addon_plan(state, scope, &args).await?)
        }
        "stremio_addon_progress_set" => {
            to_value(stremio_dispatch::stremio_addon_progress_set(state, scope, &args).await?)
        }
        "extension_open" => to_value(external_open::extension_open(state, scope, &args).await?),
        "player_source_open" => {
            to_value(external_open::player_source_open(state, scope, &args).await?)
        }
        "offer_open" => to_value(external_open::offer_open(state, scope, &args).await?),
        _ => Err(AppError::not_implemented()),
    }
}

fn normalize_args(args: Value) -> Value {
    match args {
        Value::Null => Value::Object(serde_json::Map::new()),
        other => other,
    }
}

fn to_value<T: Serialize>(value: T) -> AppResult<Value> {
    serde_json::to_value(value).map_err(AppError::from)
}

fn optional_input<T>(args: &Value, key: &str) -> AppResult<Option<T>>
where
    T: serde::de::DeserializeOwned,
{
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|_| AppError::validation(format!("The {key} argument is invalid."))),
    }
}

fn app_info(state: &AppState, subject: &str) -> AppInfo {
    let tmdb_key = state.tmdb_key_status(subject);
    AppInfo {
        name: "Marquee Self-Hosted",
        version: state.version,
        platform: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        demo: tmdb_key.source.is_none(),
        schema_version: state.db.schema_version(),
        tmdb_key_present: tmdb_key.source.is_some(),
    }
}

async fn list_summaries(state: &AppState, scope: Scope) -> AppResult<Vec<MediaServerSummary>> {
    media::list_summaries(state, scope).await
}

async fn bootstrap(state: &AppState, scope: Scope, subject: &str) -> AppResult<Bootstrap> {
    let settings = state
        .db
        .run(move |conn| scoped::settings_get(conn, scope))
        .await?;
    let subscribed = settings.subscribed_providers.clone();
    let providers = state
        .db
        .run(move |conn| catalog::providers_list(conn, &subscribed))
        .await?;
    let media_servers = list_summaries(state, scope).await?;
    let tmdb_key = state.tmdb_key_status(subject);

    Ok(Bootstrap {
        app_version: state.version.to_string(),
        schema_version: state.db.schema_version(),
        demo_mode: tmdb_key.source.is_none(),
        region: settings.region.clone(),
        language: settings.language.clone(),
        theme: settings.theme.clone(),
        onboarding_complete: settings.onboarding_complete,
        sources: SourceState {
            tmdb_enabled: tmdb_key.source.is_some(),
            subscribed_providers: settings.subscribed_providers.clone(),
            local_servers: settings.local_servers.clone(),
        },
        is_owner: is_owner(state, scope).await?,
        tmdb_key,
        settings,
        providers,
        media_servers,
    })
}

async fn settings_get(state: &AppState, scope: Scope) -> AppResult<AppSettings> {
    state
        .db
        .run(move |conn| scoped::settings_get(conn, scope))
        .await
}

async fn settings_update(state: &AppState, scope: Scope, args: &Value) -> AppResult<AppSettings> {
    let patch: SettingsPatch = match args.get("patch") {
        Some(Value::Null) | None => {
            return Err(AppError::validation("A settings patch is required."));
        }
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|_| AppError::validation("The patch argument is invalid."))?,
    };
    state
        .db
        .run(move |conn| {
            let mut current = scoped::settings_get(conn, scope)?;
            current.apply(patch)?;
            scoped::settings_save(conn, scope, &current)?;
            Ok(current)
        })
        .await
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TmdbSetKeyArgs {
    key: String,
    #[serde(default, rename = "forEveryone")]
    for_everyone: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TmdbTestKeyArgs {
    #[serde(default)]
    key: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TmdbClearKeyArgs {
    #[serde(default, rename = "forEveryone")]
    for_everyone: bool,
}

async fn tmdb_set_key(
    state: &AppState,
    scope: Scope,
    subject: &str,
    args: &Value,
) -> AppResult<TmdbKeyStatus> {
    let input: TmdbSetKeyArgs = strict_input(args)?;
    if input.for_everyone {
        require_server_key_owner(state, scope).await?;
    }
    let credential = Credential::from_key(&input.key)?;
    check_tmdb_key(&state.tmdb, credential.clone()).await?;
    let secret = credential.secret().to_string();
    let caller = subject.to_string();
    tokio::task::spawn_blocking(move || match input.for_everyone {
        true => write_server_tmdb_key(&secret),
        false => write_tmdb_key_for_subject(&caller, &secret),
    })
    .await
    .map_err(|_| AppError::keyring_unavailable())??;
    Ok(state.tmdb_key_status(subject))
}

async fn require_server_key_owner(state: &AppState, scope: Scope) -> AppResult<()> {
    if is_owner(state, scope).await? {
        return Ok(());
    }
    Err(AppError::new(
        ErrorCode::OwnerOnly,
        "Only the owner can change the TMDB key for everyone.",
    ))
}

/// Test a key that was typed into the page, or the caller's stored key when
/// none is given. A typed key lives only in this call's client view and is
/// never written to the store.
async fn tmdb_test_key(state: &AppState, subject: &str, args: &Value) -> AppResult<TmdbTestResult> {
    let input: TmdbTestKeyArgs = strict_input(args)?;
    let provided = input.key.filter(|value| !value.trim().is_empty());
    let (kind, checked) = match provided.as_deref() {
        Some(value) => {
            let credential = Credential::from_key(value)?;
            let kind = credential.kind();
            let checked = check_tmdb_key(&state.tmdb, credential).await?;
            (kind, checked)
        }
        None => {
            let tmdb = state.tmdb_for(subject)?;
            let kind = tmdb.key_kind();
            let checked = tmdb.test_key(None).await?;
            (kind, checked)
        }
    };
    Ok(TmdbTestResult {
        ok: true,
        key_kind: kind.as_str().to_string(),
        message: "TMDB accepted the key.".to_string(),
        checked_at: checked.fetched_at,
    })
}

/// One live TMDB check for both Test and Save. The credential is only used for
/// the request; nothing is stored here and the key never appears in a result.
async fn check_tmdb_key(
    tmdb: &crate::tmdb::service::TmdbService,
    credential: Credential,
) -> AppResult<crate::tmdb::service::Fetched<()>> {
    tmdb.with_credential(Some(credential)).test_key(None).await
}

async fn tmdb_clear_key(
    state: &AppState,
    scope: Scope,
    subject: &str,
    args: &Value,
) -> AppResult<TmdbKeyStatus> {
    let input: TmdbClearKeyArgs = strict_input(args)?;
    if input.for_everyone {
        require_server_key_owner(state, scope).await?;
    }
    let caller = subject.to_string();
    tokio::task::spawn_blocking(move || match input.for_everyone {
        true => delete_server_tmdb_key(),
        false => delete_tmdb_key_for_subject(&caller),
    })
    .await
    .map_err(|_| AppError::keyring_unavailable())??;
    Ok(state.tmdb_key_status(subject))
}

async fn library_list(
    state: &AppState,
    scope: Scope,
    args: &Value,
) -> AppResult<Vec<crate::domain::LibraryEntryDto>> {
    let settings = state
        .db
        .run(move |conn| scoped::settings_get(conn, scope))
        .await?;
    let input: Option<LibraryListInput> = optional_input(args, "input")?;
    state
        .db
        .run(move |conn| scoped::library_list(conn, scope, &settings, input.unwrap_or_default()))
        .await
}

async fn continue_list(
    state: &AppState,
    scope: Scope,
    args: &Value,
) -> AppResult<Vec<crate::domain::ContinueEntryDto>> {
    let settings = state
        .db
        .run(move |conn| scoped::settings_get(conn, scope))
        .await?;
    let input: Option<ContinueListInput> = optional_input(args, "input")?;
    state
        .db
        .run(move |conn| scoped::continue_list(conn, scope, &settings, input.unwrap_or_default()))
        .await
}

async fn history_list(
    state: &AppState,
    scope: Scope,
    args: &Value,
) -> AppResult<Vec<crate::domain::HistoryEntryDto>> {
    let settings = state
        .db
        .run(move |conn| scoped::settings_get(conn, scope))
        .await?;
    let input: Option<HistoryListInput> = optional_input(args, "input")?;
    state
        .db
        .run(move |conn| scoped::history_list(conn, scope, &settings, input.unwrap_or_default()))
        .await
}

async fn library_upsert(
    state: &AppState,
    scope: Scope,
    args: &Value,
) -> AppResult<LibraryEntryDto> {
    let input: LibraryUpsertInput = required_input(args, "input")?;
    let settings = state
        .db
        .run(move |conn| scoped::settings_get(conn, scope))
        .await?;
    state
        .db
        .run(move |conn| scoped::library_upsert(conn, scope, &settings, input))
        .await
}

async fn library_remove(state: &AppState, scope: Scope, args: &Value) -> AppResult<()> {
    let title_id = required_string(args, "titleId")?;
    state
        .db
        .run(move |conn| scoped::library_remove(conn, scope, &title_id))
        .await
}

async fn progress_set(state: &AppState, scope: Scope, args: &Value) -> AppResult<ProgressSummary> {
    let input: ProgressSetInput = required_input(args, "input")?;
    state
        .db
        .run(move |conn| scoped::progress_set(conn, scope, input))
        .await
}

async fn history_clear(state: &AppState, scope: Scope) -> AppResult<HistoryClearResult> {
    state
        .db
        .run(move |conn| scoped::history_clear(conn, scope))
        .await
}

fn required_string(args: &Value, key: &str) -> AppResult<String> {
    match args.get(key) {
        None | Some(Value::Null) => Err(AppError::validation(format!(
            "The {key} argument is required."
        ))),
        Some(value) => {
            let text: String = serde_json::from_value(value.clone())
                .map_err(|_| AppError::validation(format!("The {key} argument is invalid.")))?;
            if text.trim().is_empty() {
                return Err(AppError::validation(format!(
                    "The {key} argument is required."
                )));
            }
            Ok(text)
        }
    }
}

fn required_input<T>(args: &Value, key: &str) -> AppResult<T>
where
    T: serde::de::DeserializeOwned,
{
    match args.get(key) {
        None | Some(Value::Null) => Err(AppError::validation(format!(
            "The {key} argument is required."
        ))),
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|_| AppError::validation(format!("The {key} argument is invalid."))),
    }
}

fn filter_kind(items: Vec<TitleSummary>, kind: Option<&str>) -> Vec<TitleSummary> {
    let Some(kind) = kind else {
        return items;
    };
    let wanted = if kind == "movie" { "film" } else { kind };
    items
        .into_iter()
        .filter(|item| item.kind == wanted)
        .collect()
}

struct PendingSection {
    id: &'static str,
    title: &'static str,
    items: Vec<NormalizedTitle>,
    stale: bool,
}

async fn catalog_home(state: &AppState, scope: Scope, subject: &str) -> AppResult<HomePayload> {
    let tmdb = state.tmdb_for(subject)?;
    if !tmdb.has_key() {
        return Err(AppError::no_tmdb_key());
    }

    let settings = state
        .db
        .run(move |conn| scoped::settings_get(conn, scope))
        .await?;
    let (today, week, movies, series) = tokio::join!(
        tmdb.trending("all", "day", 1, &settings.language),
        tmdb.trending("all", "week", 1, &settings.language),
        tmdb.discover("movie", 1, &settings.language, "popularity.desc"),
        tmdb.discover("tv", 1, &settings.language, "popularity.desc"),
    );

    let mut pending = Vec::new();
    let mut first_error: Option<AppError> = None;

    match today {
        Ok(fetched) => pending.push(PendingSection {
            id: "trending-today",
            title: "TMDB trending today",
            items: fetched.value,
            stale: fetched.stale,
        }),
        Err(error) => {
            tracing::warn!(code = error.code.as_str(), "home trending section failed");
            first_error.get_or_insert(error);
        }
    }

    match week {
        Ok(fetched) => {
            let mut items = fetched.value;
            items.sort_by(|left, right| right.vote_average.total_cmp(&left.vote_average));
            items.truncate(20);
            pending.push(PendingSection {
                id: "top-rated-week",
                title: "TMDB top rated this week",
                items,
                stale: fetched.stale,
            });
        }
        Err(error) => {
            tracing::warn!(code = error.code.as_str(), "home rated section failed");
            first_error.get_or_insert(error);
        }
    }

    match movies {
        Ok(fetched) => pending.push(PendingSection {
            id: "popular-movies",
            title: "Popular movies",
            items: fetched.value,
            stale: fetched.stale,
        }),
        Err(error) => {
            tracing::warn!(code = error.code.as_str(), "home movie section failed");
            first_error.get_or_insert(error);
        }
    }

    match series {
        Ok(fetched) => pending.push(PendingSection {
            id: "popular-series",
            title: "Popular series",
            items: fetched.value,
            stale: fetched.stale,
        }),
        Err(error) => {
            tracing::warn!(code = error.code.as_str(), "home series section failed");
            first_error.get_or_insert(error);
        }
    }

    pending.retain(|section| !section.items.is_empty());
    let had_error = first_error.is_some();
    if pending.is_empty() {
        return Err(first_error.unwrap_or_else(|| {
            AppError::new(
                crate::error::ErrorCode::TmdbError,
                "TMDB returned no catalogue sections.",
            )
        }));
    }

    let region = settings.region.clone();
    let sections = state
        .db
        .run(move |conn| {
            let mut built = Vec::new();
            for section in pending {
                let mut ids = Vec::new();
                for item in &section.items {
                    ids.push(catalog::upsert_title(conn, item)?);
                }
                let items = scoped::title_summaries(conn, scope, &ids, &region)?;
                if items.is_empty() {
                    continue;
                }
                built.push(Section {
                    id: section.id.to_string(),
                    title: section.title.to_string(),
                    kind: "poster".to_string(),
                    items,
                    stale: section.stale,
                });
            }
            Ok(built)
        })
        .await?;

    let stale = had_error || sections.iter().any(|section| section.stale);
    Ok(HomePayload {
        sections,
        region: settings.region,
        generated_at: now_secs(),
        stale,
        demo: false,
    })
}

async fn catalog_search(
    state: &AppState,
    scope: Scope,
    subject: &str,
    args: &Value,
) -> AppResult<SearchPage> {
    let input: SearchInput = required_input(args, "input")?;
    let query = input.query.trim().to_string();
    let page = input.page.unwrap_or(1).clamp(1, 500);
    let kind = input.kind.filter(|kind| !kind.trim().is_empty());

    if query.is_empty() {
        return Ok(SearchPage {
            query,
            page: 1,
            total_pages: 1,
            total_results: 0,
            items: Vec::new(),
            local_only: false,
            stale: false,
            demo: false,
        });
    }
    if query.len() > 200 {
        return Err(AppError::validation(
            "Search queries are limited to 200 characters.",
        ));
    }
    let tmdb = state.tmdb_for(subject)?;
    if !tmdb.has_key() {
        return Err(AppError::no_tmdb_key());
    }

    let settings = state
        .db
        .run(move |conn| scoped::settings_get(conn, scope))
        .await?;
    let local = state
        .db
        .run({
            let query = query.clone();
            let region = settings.region.clone();
            move |conn| {
                let ids = catalog::search_local_ids(conn, &query, 20)?;
                scoped::title_summaries(conn, scope, &ids, &region)
            }
        })
        .await?;
    let local = filter_kind(local, kind.as_deref());

    let remote = match tmdb.search(&query, page, &settings.language).await {
        Ok(fetched) => fetched,
        Err(error) => {
            if local.is_empty() {
                return Err(error);
            }
            tracing::warn!(
                code = error.code.as_str(),
                "remote search failed; returning local"
            );
            let mut items = local;
            catalog::rank_search_results(&mut items, &query);
            return Ok(SearchPage {
                query,
                page,
                total_pages: 1,
                total_results: items.len() as i64,
                items,
                local_only: true,
                stale: true,
                demo: false,
            });
        }
    };

    let remote_stale = remote.stale;
    let total_pages = remote.value.total_pages;
    let total_results = remote.value.total_results;
    let items = state
        .db
        .run({
            let remote = remote.value.items;
            let region = settings.region.clone();
            move |conn| {
                let mut ids = Vec::new();
                for item in &remote {
                    ids.push(catalog::upsert_title(conn, item)?);
                }
                scoped::title_summaries(conn, scope, &ids, &region)
            }
        })
        .await?;
    let remote = filter_kind(items, kind.as_deref());

    let mut merged = local;
    for item in remote {
        if !merged.iter().any(|existing| existing.id == item.id) {
            merged.push(item);
        }
    }
    catalog::rank_search_results(&mut merged, &query);
    merged.truncate(40);

    Ok(SearchPage {
        query,
        page,
        total_pages,
        total_results,
        items: merged,
        local_only: false,
        stale: remote_stale,
        demo: false,
    })
}

async fn catalog_browse(
    state: &AppState,
    scope: Scope,
    subject: &str,
    args: &Value,
) -> AppResult<BrowsePage> {
    let input: BrowseInput = required_input(args, "input")?;
    let tmdb = state.tmdb_for(subject)?;
    if !tmdb.has_key() {
        return Err(AppError::no_tmdb_key());
    }

    let settings = state
        .db
        .run(move |conn| scoped::settings_get(conn, scope))
        .await?;
    let mut request = crate::browse::validate_browse(&input, &settings.region, &settings.language)?;
    let provider = state
        .db
        .run({
            let service = input.service.clone();
            move |conn| crate::browse::resolve_provider(conn, service.as_deref())
        })
        .await?;
    request.provider_id = provider;

    let fetched = tmdb
        .discover_filtered(
            &request.media_type,
            request.page,
            &request.language,
            &request.region,
            request.provider_id,
            request.genre.as_deref(),
            request.year,
            &request.sort_by,
            request.origin_country.as_deref(),
        )
        .await?;

    let stale = fetched.stale;
    let total_pages = fetched.value.total_pages;
    let total_results = fetched.value.total_results;
    let mut items = fetched.value.items;
    if request.db_kind == "anime" {
        for item in &mut items {
            item.db_kind = "anime".to_string();
        }
    }
    items.truncate(request.per_page as usize);

    let region = request.region.clone();
    let summaries = state
        .db
        .run(move |conn| {
            let mut ids = Vec::new();
            for item in &items {
                ids.push(catalog::upsert_title(conn, item)?);
            }
            scoped::title_summaries(conn, scope, &ids, &region)
        })
        .await?;

    Ok(BrowsePage {
        items: summaries,
        page: request.page,
        total_pages,
        total_results,
        has_next: request.page < total_pages,
        per_page: request.per_page,
        kind: request.kind,
        region: request.region,
        source: request.source,
        stale,
        demo: false,
    })
}

async fn providers_list(state: &AppState, scope: Scope) -> AppResult<Vec<ProviderDto>> {
    let settings = state
        .db
        .run(move |conn| scoped::settings_get(conn, scope))
        .await?;
    let subscribed = settings.subscribed_providers;
    state
        .db
        .run(move |conn| catalog::providers_list(conn, &subscribed))
        .await
}

async fn calendar(
    state: &AppState,
    scope: Scope,
    subject: &str,
    args: &Value,
) -> AppResult<CalendarPayload> {
    let input: CalendarInput = required_input(args, "input")?;
    let tmdb = state.tmdb_for(subject)?;
    if !tmdb.has_key() {
        return Err(AppError::no_tmdb_key());
    }

    let settings = state
        .db
        .run(move |conn| scoped::settings_get(conn, scope))
        .await?;
    let region = crate::db::settings::validate_region(
        input
            .region
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(&settings.region),
    )?;
    let window = crate::calendar::build_window(&input)?;

    let refs = state
        .db
        .run(move |conn| scoped::library_series_refs(conn, scope, 40))
        .await?;

    let mut fetched = Vec::new();
    let mut stale = false;
    let mut first_error: Option<AppError> = None;
    let mut air_dates = stream::iter(refs)
        .map(|(title_id, tmdb_id)| {
            let (tmdb, language) = (&tmdb, &settings.language);
            async move { (title_id, tmdb.air_dates(tmdb_id, language).await) }
        })
        .buffered(CALENDAR_REQUESTS_AT_ONCE);
    while let Some((title_id, outcome)) = air_dates.next().await {
        match outcome {
            Ok(value) => {
                stale |= value.stale;
                fetched.push((title_id, value.value));
            }
            Err(error) => {
                tracing::warn!(
                    code = error.code.as_str(),
                    "calendar air date refresh failed for one title"
                );
                stale = true;
                first_error.get_or_insert(error);
            }
        }
    }

    if fetched.is_empty() {
        if let Some(error) = first_error {
            return Err(error);
        }
        return Ok(CalendarPayload {
            entries: Vec::new(),
            window_start: window.start_utc,
            window_end: window.end_utc,
            from_date: window.from_date,
            to_date: window.to_date,
            region,
            timezone_offset: window.timezone_offset_minutes,
            source: "TMDB".to_string(),
            stale: false,
            demo: false,
        });
    }

    let region_for_load = region.clone();
    let ids = fetched
        .iter()
        .map(|(title_id, _)| *title_id)
        .collect::<Vec<_>>();
    let summaries = state
        .db
        .run(move |conn| scoped::title_summaries(conn, scope, &ids, &region_for_load))
        .await?;

    let titles = summaries
        .into_iter()
        .zip(fetched)
        .map(|(title, (_, air))| (title, air));
    let entries = crate::calendar::build_entries(titles.collect(), &window);

    Ok(CalendarPayload {
        entries,
        window_start: window.start_utc,
        window_end: window.end_utc,
        from_date: window.from_date,
        to_date: window.to_date,
        region,
        timezone_offset: window.timezone_offset_minutes,
        source: "TMDB".to_string(),
        stale,
        demo: false,
    })
}

async fn title_detail(
    state: &AppState,
    scope: Scope,
    subject: &str,
    args: &Value,
) -> AppResult<TitleDetail> {
    let input: TitleDetailInput = required_input(args, "input")?;
    let tmdb = state.tmdb_for(subject)?;
    if !tmdb.has_key() {
        return Err(AppError::no_tmdb_key());
    }

    let settings = state
        .db
        .run(move |conn| scoped::settings_get(conn, scope))
        .await?;
    let existing_id = state
        .db
        .run({
            let id = input.id.clone();
            move |conn| catalog::find_title_id(conn, &id)
        })
        .await?;

    let tmdb_ref = match crate::domain::parse_title_boundary_id(&input.id) {
        Some((kind, id)) => id.parse::<i64>().ok().map(|id| (kind, id)),
        None => match existing_id {
            Some(title_id) => {
                state
                    .db
                    .run(move |conn| catalog::tmdb_ref_for_title(conn, title_id))
                    .await?
            }
            None => None,
        },
    };
    let Some((tmdb_kind, tmdb_id)) = tmdb_ref else {
        return Err(AppError::not_found(
            "That title is not in the local catalogue.",
        ));
    };

    match tmdb
        .detail(&tmdb_kind, tmdb_id, &settings.language, &settings.region)
        .await
    {
        Ok(fetched) => {
            let stale = fetched.stale;
            let detail = fetched.value;
            let settings_for_load = settings.clone();
            let loaded = state
                .db
                .run(move |conn| {
                    let title_id = catalog::upsert_detail(conn, &detail)?;
                    scoped::title_detail(conn, scope, &settings_for_load, title_id)
                })
                .await?
                .ok_or_else(|| AppError::not_found("The title could not be loaded."))?;
            Ok(TitleDetail { stale, ..loaded })
        }
        Err(error) => {
            if let Some(title_id) = existing_id {
                if let Some(mut detail) = state
                    .db
                    .run({
                        let settings = settings.clone();
                        move |conn| scoped::title_detail(conn, scope, &settings, title_id)
                    })
                    .await?
                {
                    tracing::warn!(
                        code = error.code.as_str(),
                        "title refresh failed; serving cached detail"
                    );
                    detail.stale = true;
                    return Ok(detail);
                }
            }
            Err(error)
        }
    }
}

async fn season_detail(
    state: &AppState,
    scope: Scope,
    subject: &str,
    args: &Value,
) -> AppResult<SeasonDetailDto> {
    let input: SeasonDetailInput = required_input(args, "input")?;
    if input.season < 0 {
        return Err(AppError::validation("Season numbers cannot be negative."));
    }
    let tmdb = state.tmdb_for(subject)?;
    if !tmdb.has_key() {
        return Err(AppError::no_tmdb_key());
    }

    let settings = state
        .db
        .run(move |conn| scoped::settings_get(conn, scope))
        .await?;
    let title_id = state
        .db
        .run({
            let id = input.title_id.clone();
            move |conn| catalog::resolve_title_id(conn, &id)
        })
        .await?;
    let tmdb_ref = state
        .db
        .run(move |conn| catalog::tmdb_ref_for_title(conn, title_id))
        .await?;
    let Some((tmdb_kind, tmdb_id)) = tmdb_ref else {
        return Err(AppError::not_found("That title has no TMDB record."));
    };
    if tmdb_kind != "tv" {
        return Err(AppError::validation("Only series have seasons."));
    }

    match tmdb.season(tmdb_id, input.season, &settings.language).await {
        Ok(fetched) => {
            let stale = fetched.stale;
            let season = fetched.value;
            let loaded = state
                .db
                .run(move |conn| {
                    catalog::upsert_season_detail(conn, title_id, &season)?;
                    scoped::season_detail(conn, scope, title_id, input.season)
                })
                .await?
                .ok_or_else(|| AppError::not_found("That season is not available."))?;
            Ok(SeasonDetailDto { stale, ..loaded })
        }
        Err(error) => {
            if let Some(mut detail) = state
                .db
                .run(move |conn| scoped::season_detail(conn, scope, title_id, input.season))
                .await?
            {
                tracing::warn!(
                    code = error.code.as_str(),
                    "season refresh failed; serving cached episodes"
                );
                detail.stale = true;
                return Ok(detail);
            }
            Err(error)
        }
    }
}

/// Resolve a built-in playback plan by title id. The plan itself is shared
/// metadata from the copied core; only the default quality preference is the
/// caller's own scoped setting. The WebView never supplies a URL. A
/// native-routed variant is replaced with a server session and a same-origin
/// HLS playlist URL; the upstream address stays on the server.
async fn player_source(
    state: &AppState,
    scope: Scope,
    subject: &str,
    args: &Value,
) -> AppResult<PlaybackPlan> {
    let title_id = required_string(args, "titleId")?;
    let settings = state
        .db
        .run(move |conn| scoped::settings_get(conn, scope))
        .await?;
    let mut plan =
        crate::player::plan_for_title_with_quality(&title_id, &settings.default_quality)?;
    state.native.prepare_plan(subject, &mut plan)?;
    Ok(plan)
}

/// Stop one native session owned by the caller. The web player relies on the
/// idle reaper, but this command gives a caller an explicit cleanup path.
async fn player_native_close(state: &AppState, subject: &str, args: &Value) -> AppResult<()> {
    let session_id = required_string(args, "sessionId")?;
    state.native.stop_owned(subject, &session_id)
}

/// List the caller's tenant extensions. The body supplies nothing: the scope
/// was resolved from the verified subject before the command match.
async fn extension_list(state: &AppState, scope: Scope) -> AppResult<Vec<ExtensionInfo>> {
    state.extensions.list_scoped(scope).await
}

/// Build a playback plan from one installed extension. The body names ids and
/// indices only; a URL, header, token or path is refused at the boundary. The
/// extension row is resolved in the caller's tenant, and the plan then goes
/// through the same native.prepare_plan step as player_source: a native-routed
/// row becomes a same-origin HLS session and no upstream URL or header
/// survives in the browser plan.
async fn extension_plan(
    state: &AppState,
    scope: Scope,
    subject: &str,
    args: &Value,
) -> AppResult<PlaybackPlan> {
    let object = args
        .as_object()
        .ok_or_else(|| AppError::validation("The extension plan arguments are invalid."))?;
    if object.keys().any(|key| key != "input") {
        return Err(AppError::validation(
            "The extension plan takes only an input argument.",
        ));
    }
    let input: PstreamPlanInput = required_input(args, "input")?;
    let mut plan = state
        .extensions
        .plan_scoped(
            std::sync::Arc::clone(&state.pstream_proxy),
            scope,
            subject,
            input,
        )
        .await?;
    state.native.prepare_plan(subject, &mut plan)?;
    Ok(plan)
}

/// Run one extension operation for the caller. The body names an installed
/// extension, one op and op arguments made of ids, indices and text only. The
/// tenant comes from the verified subject, and the service reduces the answer
/// so no upstream URL, header or token reaches the browser.
async fn extension_run(
    state: &AppState,
    scope: Scope,
    args: &Value,
) -> AppResult<ExtensionRunResult> {
    let input: ExtensionRunArgs = strict_input(args)?;
    let extension_id = input.extension_id.trim().to_string();
    if !valid_extension_id(&extension_id) {
        return Err(AppError::validation("That extension id is not valid."));
    }
    let op = input.op.trim().to_string();
    let run_args = validate_run_args(&op, input.args)?;
    state
        .extensions
        .run_scoped_web(
            std::sync::Arc::clone(&state.pstream_proxy),
            scope,
            extension_id,
            op,
            run_args,
        )
        .await
}

/// Strict argument shapes for the extension management commands. Unknown
/// fields are refused, so a browser cannot smuggle a local path, a tenant id or
/// a trust level into a request.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExtensionInspectArgs {
    /// Base64 of the uploaded package bytes. The decoded bytes are capped by
    /// the package reader; a filesystem path is never part of this shape.
    data: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExtensionInstallArgs {
    token: String,
    #[serde(default)]
    consent: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExtensionTargetArgs {
    extension_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExtensionToggleArgs {
    extension_id: String,
    enabled: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExtensionLogsArgs {
    extension_id: String,
    #[serde(default)]
    limit: Option<u32>,
}

/// Verify and progress take one input object of ids, indices and progress
/// values. The wrapper refuses any other top-level key, and the input types
/// refuse unknown fields, so a URL, header, token or local path can never ride
/// along from the WebView.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExtensionVerifyArgs {
    input: ExtVerifyInput,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExtensionProgressArgs {
    input: PstreamProgressInput,
}

/// One extension run from the page: the package id, the closed op name and an
/// optional argument object. The argument object is checked per op below.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExtensionRunArgs {
    extension_id: String,
    op: String,
    #[serde(default)]
    args: Option<Value>,
}

/// The ops the web surface accepts and the only argument keys each may carry.
/// A URL, header map, token or local path has no place in any of them, so an
/// unknown key is refused before package code runs. The ops that return a
/// stream URL or take an embed URL from the page are left to `extension_plan`,
/// which resolves them server side.
fn validate_run_args(op: &str, args: Option<Value>) -> AppResult<Option<Value>> {
    let Some(args) = args.filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let Value::Object(map) = args else {
        return Err(AppError::validation(
            "Extension arguments must be a JSON object.",
        ));
    };
    let allowed: &[&str] = match op {
        "pstream.resolve" => &["tmdbId", "type", "season", "episode", "imdbId"],
        "catalog.list" => &[],
        "catalog.search" => &["query"],
        "metadata.get" | "availability.list" => &["id"],
        // The service refuses these with a typed reason.
        "pstream.embed" | "stream.resolve" | "health.check" => return Ok(Some(Value::Object(map))),
        // The service refuses an unknown op.
        _ => return Ok(Some(Value::Object(map))),
    };
    if let Some(key) = map.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(AppError::validation(format!(
            "The extension arguments cannot carry {key}."
        )));
    }
    if matches!(op, "metadata.get" | "availability.list") {
        if let Some(id) = map.get("id").and_then(Value::as_str) {
            reject_web_url_or_path(id)?;
        }
    }
    Ok(Some(Value::Object(map)))
}

/// A catalogue id is an opaque package id, never a URL or a filesystem path.
/// Boundary ids such as `tmdb:movie:550` keep their colons.
fn reject_web_url_or_path(raw: &str) -> AppResult<()> {
    let text = raw.trim();
    let bytes = text.as_bytes();
    let windows_drive = bytes.len() >= 3 && bytes[1] == b':' && matches!(bytes[2], b'\\' | b'/');
    if text.contains("://") || text.starts_with('/') || text.starts_with("\\\\") || windows_drive {
        return Err(AppError::validation(
            "That id cannot be a URL or a local path.",
        ));
    }
    Ok(())
}

/// A pack URL import takes one https URL. Uploaded packs arrive on the bounded
/// raw upload route, and a local path is not part of this shape.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AetherImportArgs {
    source: String,
}

fn strict_input<T>(args: &Value) -> AppResult<T>
where
    T: serde::de::DeserializeOwned,
{
    serde_json::from_value(args.clone()).map_err(|_| {
        AppError::validation(
            "The extension arguments are invalid. Only the documented fields are accepted.",
        )
    })
}

fn extension_id_arg(raw: &str) -> AppResult<String> {
    let id = raw.trim();
    if id.is_empty() || id.len() > 128 {
        return Err(AppError::validation("That extension id is not valid."));
    }
    Ok(id.to_string())
}

async fn is_owner(state: &AppState, scope: Scope) -> AppResult<bool> {
    state
        .db
        .run(move |conn| scoped::user_is_owner(conn, scope))
        .await
}

/// Install and remove are owner-only. The role comes from users.role for the
/// resolved scope, never from the request.
async fn require_owner(state: &AppState, scope: Scope) -> AppResult<()> {
    if !is_owner(state, scope).await? {
        return Err(AppError::extension_denied(
            "Only the install owner can install or remove extensions.",
        ));
    }
    Ok(())
}

/// Inspect an uploaded .mqx without running it. The bytes arrive base64 encoded
/// in the command body; the decoded bytes are capped at 4 MB and parsed by the
/// same in-memory package reader as every other path. A `path` field is not
/// part of the accepted shape and is refused as an unknown field.
async fn extension_inspect(
    state: &AppState,
    scope: Scope,
    subject: &str,
    args: &Value,
) -> AppResult<ExtensionInspect> {
    let input: ExtensionInspectArgs = strict_input(args)?;
    let bytes = BASE64
        .decode(input.data.as_bytes())
        .map_err(|_| AppError::validation("The package upload is not valid base64."))?;
    state.extensions.inspect_upload(scope, subject, bytes).await
}

async fn extension_install(
    state: &AppState,
    scope: Scope,
    subject: &str,
    args: &Value,
) -> AppResult<ExtensionInfo> {
    let input: ExtensionInstallArgs = strict_input(args)?;
    require_owner(state, scope).await?;
    state
        .extensions
        .install_scoped(scope, subject, input.token, input.consent)
        .await
}

async fn extension_remove(state: &AppState, scope: Scope, args: &Value) -> AppResult<()> {
    let input: ExtensionTargetArgs = strict_input(args)?;
    require_owner(state, scope).await?;
    state
        .extensions
        .remove_scoped(scope, extension_id_arg(&input.extension_id)?)
        .await
}

async fn extension_toggle(
    state: &AppState,
    scope: Scope,
    args: &Value,
) -> AppResult<ExtensionInfo> {
    let input: ExtensionToggleArgs = strict_input(args)?;
    state
        .extensions
        .toggle_scoped(scope, extension_id_arg(&input.extension_id)?, input.enabled)
        .await
}

async fn extension_health(
    state: &AppState,
    scope: Scope,
    args: &Value,
) -> AppResult<ExtensionHealth> {
    let input: ExtensionTargetArgs = strict_input(args)?;
    state
        .extensions
        .health_scoped(scope, extension_id_arg(&input.extension_id)?)
        .await
}

async fn extension_logs(
    state: &AppState,
    scope: Scope,
    args: &Value,
) -> AppResult<Vec<ExtensionLogEntry>> {
    let input: ExtensionLogsArgs = strict_input(args)?;
    state
        .extensions
        .logs_scoped(scope, extension_id_arg(&input.extension_id)?, input.limit)
        .await
}

/// Verify every source row of one installed extension. The page names ids and
/// indices only; Rust re-resolves the package in the caller's tenant and probes
/// the URLs the package itself returned. The result carries row status and
/// format hints, never code, manifest JSON, storage values or upstream headers.
async fn extension_verify(
    state: &AppState,
    scope: Scope,
    args: &Value,
) -> AppResult<ExtVerifyResult> {
    let input: ExtensionVerifyArgs = strict_input(args)?;
    state
        .extensions
        .verify_scoped(
            std::sync::Arc::clone(&state.pstream_proxy),
            scope,
            input.input,
        )
        .await
}

/// Save extension playback progress for the caller. The extension row and
/// every written playback, history and library row bind the caller's tenant; a
/// cross-tenant extension id answers not found.
async fn extension_progress_set(
    state: &AppState,
    scope: Scope,
    subject: &str,
    args: &Value,
) -> AppResult<ProgressSummary> {
    let input: ExtensionProgressArgs = strict_input(args)?;
    state
        .extensions
        .progress_scoped(scope, subject, input.input)
        .await
}

/// Import an Aether pack from a validated https URL. The owner role is read
/// from users.role for the resolved scope. The service parses the pack with
/// the real Aether parser and installs each entry in the caller tenant,
/// disabled by default, without running package code. Uploaded packs use the
/// bounded raw upload route instead, and a local path is refused by the
/// strict argument shape.
async fn aether_pack_import(
    state: &AppState,
    scope: Scope,
    args: &Value,
) -> AppResult<crate::ext::aether::AetherImportResult> {
    let input: AetherImportArgs = strict_input(args)?;
    state
        .extensions
        .aether_import_scoped(
            scope,
            crate::ext::service::AetherPackSource::Url(input.source),
            state.version.to_string(),
        )
        .await
}
