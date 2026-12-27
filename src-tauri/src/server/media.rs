// Media server command dispatch for POST /api/invoke.
//
// This adapts the desktop media commands (marquee/src-tauri/src/commands/media.rs
// and media_server_open.rs) to the self-hosted server. The copied media
// services, clients and proxy core are reused unchanged. The differences are
// the web edges only:
//
// - Identity and tenant come from the verified Remote-User subject, resolved
//   to a Scope by dispatch before any handler here runs. No handler reads a
//   tenant, user or subject from the request body.
// - Server rows and playback rows are read and written through db::scoped
//   with the caller's tenant bound in the same statement. A cross-tenant
//   server id answers exactly like an unknown one.
// - Credentials live in the encrypted secret store under APP_SECRET_KEY,
//   keyed by tenant, kind and server id, so one tenant cannot read, replace
//   or clear another tenant's token. A token never reaches a response, a
//   log line or a URL the browser sees.
// - Playback plans are built with the same-origin proxy base
//   (/media/{server_id}), so every stream, subtitle and poster URL is an
//   authenticated same-origin route. The plan source page is cleared: the
//   item page on the media server is reached through media_playback_open,
//   which returns a validated token-free URL on demand instead.
// - External opens return a validated URL for the browser to open. The
//   server opens nothing itself; there is no desktop opener here.
// - Quick Connect pendings and Plex PINs are bound to the tenant that
//   started them. Another tenant polling, canceling or completing them gets
//   the same typed refusal as an unknown handle.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::db::media::{self, MediaPlaybackRecord, MediaServerRecord};
use crate::db::scoped::{self, Scope};
use crate::db::Db;
use crate::domain::{
    media_server_summary, new_media_server_id, parse_media_item_id_for, JellyfinQuickConnectPoll,
    JellyfinQuickConnectStart, JellyfinQuickConnectStartInput, MediaContinueEntryDto,
    MediaContinueListInput, MediaItemPage, MediaProgressInput, MediaProgressResult,
    MediaServerAddInput, MediaServerBrowseInput, MediaServerHealth, MediaServerSummary,
};
use crate::error::{AppError, AppResult};
use crate::jellyfin::client::{
    ClientIdentity, JellyfinClient, PlaybackReport, PlaybackReportEvent,
};
use crate::jellyfin::service::{
    complete_jellyfin_sign_in, jellyfin_transcode_session_ids, jellyfin_web_url, page_items,
    rewrite_item_image_urls, rewrite_page_image_urls, JellyfinSessionStore, JellyfinSignInContext,
};
use crate::player::{PlaybackDecoder, PlaybackKind, PlaybackPlan, PlaybackSourceLink};
use crate::plex::auth::{best_connection, first_owned_server};
use crate::plex::client::{plex_web_url, safe_burn_in_stream_id, PlexClient};
use crate::plex::service::{
    rewrite_item_image_urls as rewrite_plex_item_image_urls,
    rewrite_page_image_urls as rewrite_plex_image_urls, PlexPlaybackOptions,
};
use crate::security::keyring;
use crate::state::AppState;

/// The owner key Quick Connect and Plex PIN pendings are registered under.
/// It is built only from the resolved tenant scope, never from the body.
fn tenant_owner(scope: Scope) -> String {
    format!("tenant:{}", scope.tenant_id)
}

fn strict_input<T>(args: &Value) -> AppResult<T>
where
    T: serde::de::DeserializeOwned,
{
    serde_json::from_value(args.clone()).map_err(|_| {
        AppError::validation(
            "The media server arguments are invalid. Only the documented fields are accepted.",
        )
    })
}

async fn scoped_server(
    state: &AppState,
    scope: Scope,
    server_id: &str,
) -> AppResult<Option<MediaServerRecord>> {
    let id = server_id.trim().to_string();
    state
        .db
        .run(move |conn| scoped::media_server(conn, scope, &id))
        .await
}

async fn read_token_scoped(scope: Scope, kind: &str, server_id: &str) -> AppResult<String> {
    let kind = kind.to_string();
    let id = server_id.to_string();
    let tenant_id = scope.tenant_id;
    let token = tokio::task::spawn_blocking(move || {
        keyring::read_media_server_token_scoped(tenant_id, &kind, &id)
    })
    .await
    .map_err(|_| AppError::keyring_unavailable())??;
    token.ok_or_else(|| {
        AppError::media_server_auth("No media server token is stored. Connect the server again.")
    })
}

fn summary_scoped(scope: Scope, row: &MediaServerRecord) -> MediaServerSummary {
    let present = keyring::media_server_token_present_scoped(scope.tenant_id, &row.kind, &row.id);
    media_server_summary(row, present)
}

pub async fn list_summaries(state: &AppState, scope: Scope) -> AppResult<Vec<MediaServerSummary>> {
    let rows = state
        .db
        .run(move |conn| scoped::list_media_servers(conn, scope))
        .await?;
    tokio::task::spawn_blocking(move || rows.iter().map(|row| summary_scoped(scope, row)).collect())
        .await
        .map_err(|_| AppError::internal("The media server list worker stopped unexpectedly."))
}

/// The Jellyfin sign-in store for one tenant. Quick Connect approval and
/// password sign-in both land here: the token write, the reconnect rule and
/// the row insert are all bound to the caller's tenant.
struct ScopedJellyfinStore {
    db: Db,
    scope: Scope,
}

impl JellyfinSessionStore for ScopedJellyfinStore {
    fn find_server(&self, base_url: &str, user_id: &str) -> AppResult<Option<MediaServerRecord>> {
        let scope = self.scope;
        self.db.with_conn(|conn| {
            match scoped::find_media_server_id(conn, scope, base_url, user_id)? {
                Some(id) => scoped::media_server(conn, scope, &id),
                None => Ok(None),
            }
        })
    }

    fn write_token(&self, server_id: &str, token: &str) -> AppResult<()> {
        keyring::write_media_server_token_scoped(self.scope.tenant_id, "jellyfin", server_id, token)
    }

    fn delete_token(&self, server_id: &str) -> AppResult<()> {
        keyring::delete_media_server_token_scoped(self.scope.tenant_id, "jellyfin", server_id)
    }

    fn insert_server(&self, record: &MediaServerRecord) -> AppResult<()> {
        let scope = self.scope;
        self.db
            .with_conn(|conn| scoped::insert_media_server(conn, scope, record))
    }
}

fn client_identity(state: &AppState, scope: Scope, base_url: &str) -> AppResult<ClientIdentity> {
    ClientIdentity::derive(state.version, scope.tenant_id, base_url)
}

fn jellyfin_store(state: &AppState, scope: Scope) -> Arc<dyn JellyfinSessionStore> {
    Arc::new(ScopedJellyfinStore {
        db: state.db.clone(),
        scope,
    })
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MediaAddArgs {
    input: MediaServerAddInput,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MediaServerIdArgs {
    server_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MediaBrowseArgs {
    input: MediaServerBrowseInput,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MediaPlaybackPlanArgs {
    server_id: String,
    item_id: String,
    #[serde(default)]
    subtitle_stream_id: Option<String>,
    #[serde(default)]
    start_position_sec: Option<i64>,
    #[serde(default)]
    force_transcode: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MediaTranscodeStopArgs {
    server_id: String,
    session_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MediaProgressArgs {
    input: MediaProgressInput,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MediaContinueArgs {
    #[serde(default)]
    input: Option<MediaContinueListInput>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MediaPlaybackOpenArgs {
    server_id: String,
    item_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct QuickConnectStartArgs {
    input: JellyfinQuickConnectStartInput,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct QuickConnectHandleArgs {
    handle: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PlexPinCompleteArgs {
    pin_id: String,
    #[serde(default)]
    allow_private_network: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EmptyArgs {}

pub async fn media_server_list(
    state: &AppState,
    scope: Scope,
    args: &Value,
) -> AppResult<Vec<MediaServerSummary>> {
    let _: EmptyArgs = strict_input(args)?;
    list_summaries(state, scope).await
}

pub async fn media_server_add(
    state: &AppState,
    scope: Scope,
    args: &Value,
) -> AppResult<MediaServerSummary> {
    let input: MediaAddArgs = strict_input(args)?;
    match server_kind(input.input.kind.as_deref())? {
        "jellyfin" => add_jellyfin(state, scope, input.input).await,
        "plex" => add_plex(state, scope, input.input).await,
        _ => Err(AppError::media_server_invalid(
            "Media server kind must be jellyfin or plex.",
        )),
    }
}

fn server_kind(value: Option<&str>) -> AppResult<&'static str> {
    match value
        .unwrap_or("jellyfin")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "" | "jellyfin" => Ok("jellyfin"),
        "plex" => Ok("plex"),
        _ => Err(AppError::media_server_invalid(
            "Media server kind must be jellyfin or plex.",
        )),
    }
}

async fn add_jellyfin(
    state: &AppState,
    scope: Scope,
    input: MediaServerAddInput,
) -> AppResult<MediaServerSummary> {
    let username = input.username.trim();
    if username.is_empty() {
        return Err(AppError::media_server_invalid(
            "Enter the Jellyfin username.",
        ));
    }
    if username.len() > 256 {
        return Err(AppError::media_server_invalid(
            "That Jellyfin username is too long.",
        ));
    }
    if input.password.is_empty() {
        return Err(AppError::media_server_invalid(
            "Enter the Jellyfin password.",
        ));
    }
    if input.password.len() > 4096 {
        return Err(AppError::media_server_invalid(
            "That Jellyfin password is too long.",
        ));
    }

    let normalized =
        crate::jellyfin::url::normalize_server_url(&input.base_url, input.allow_private_network)?;
    let client = JellyfinClient::new(
        normalized.url.clone(),
        &client_identity(state, scope, &normalized.display)?,
    )?;
    let public = client.public_info().await?;
    let session = client.authenticate(username, &input.password).await?;

    let base_url = normalized.display.clone();
    let server_name = public.server_name.clone();
    let version = public.version.clone();
    let requested_name = input.name.clone();
    let host = host_label(&base_url);
    let private_network = normalized.is_private;
    let insecure_http = normalized.insecure_http;
    let store = jellyfin_store(state, scope);
    let summary = tokio::task::spawn_blocking(move || {
        complete_jellyfin_sign_in(
            store.as_ref(),
            session,
            JellyfinSignInContext {
                base_url: &base_url,
                server_name: &server_name,
                version: &version,
                requested_name: requested_name.as_deref(),
            },
        )
    })
    .await
    .map_err(|_| AppError::internal("The Jellyfin sign-in worker stopped unexpectedly."))??;

    state.jellyfin.invalidate(&summary.id);
    state.plex.invalidate(&summary.id);
    tracing::info!(
        server_id = %summary.id,
        host = %host,
        private_network = private_network,
        insecure_http = insecure_http,
        "Jellyfin server connected"
    );

    Ok(summary)
}

async fn add_plex(
    state: &AppState,
    scope: Scope,
    input: MediaServerAddInput,
) -> AppResult<MediaServerSummary> {
    let token = crate::plex::url::validate_plex_token(input.token.as_deref().unwrap_or_default())?;
    let normalized =
        crate::plex::url::normalize_plex_url(&input.base_url, input.allow_private_network)?;
    let client = PlexClient::new(normalized.url.clone(), state.version)?;
    let info = client.server_info(&token).await?;
    let sections = client.sections(&token).await?;
    let movie_libraries = sections
        .iter()
        .filter(|section| section.section_type == "movie")
        .count() as i64;
    let show_libraries = sections
        .iter()
        .filter(|section| section.section_type == "show")
        .count() as i64;

    let duplicate = state
        .db
        .run({
            let base_url = normalized.display.clone();
            let user_id = info.machine_id.clone();
            move |conn| scoped::find_media_server_id(conn, scope, &base_url, &user_id)
        })
        .await?;
    if let Some(existing) = duplicate {
        return Err(AppError::media_server_invalid(format!(
            "That Plex server is already connected as {existing}."
        )));
    }

    let id = new_media_server_id("plex", &normalized.display, &info.machine_id);
    let name = crate::domain::media_server_display_name(input.name.as_deref(), &info.name, "Plex");
    let now = crate::db::now_secs();
    let record = MediaServerRecord {
        id: id.clone(),
        kind: "plex".to_string(),
        name,
        base_url: normalized.display.clone(),
        user_id: info.machine_id,
        user_name: None,
        server_version: Some(info.version.clone()).filter(|value| !value.is_empty()),
        movie_libraries: Some(movie_libraries),
        show_libraries: Some(show_libraries),
        created_at: now,
        last_seen_at: Some(now),
    };

    store_server_scoped(state, scope, &record, "plex", &token).await?;

    tracing::info!(
        server_id = %id,
        host = %host_label(&normalized.display),
        private_network = normalized.is_private,
        insecure_http = normalized.insecure_http,
        "Plex server connected"
    );

    Ok(media_server_summary(&record, true))
}

async fn store_server_scoped(
    state: &AppState,
    scope: Scope,
    record: &MediaServerRecord,
    kind: &str,
    token: &str,
) -> AppResult<()> {
    let tenant_id = scope.tenant_id;
    let keyring_kind = kind.to_string();
    let keyring_id = record.id.clone();
    let token = token.to_string();
    tokio::task::spawn_blocking(move || {
        keyring::write_media_server_token_scoped(tenant_id, &keyring_kind, &keyring_id, &token)
    })
    .await
    .map_err(|_| AppError::keyring_unavailable())??;

    let inserted = state
        .db
        .run({
            let record = record.clone();
            move |conn| scoped::insert_media_server(conn, scope, &record)
        })
        .await;
    if let Err(error) = inserted {
        let keyring_kind = kind.to_string();
        let keyring_id = record.id.clone();
        let _ = tokio::task::spawn_blocking(move || {
            keyring::delete_media_server_token_scoped(tenant_id, &keyring_kind, &keyring_id)
        })
        .await;
        return Err(error);
    }
    state.jellyfin.invalidate(&record.id);
    state.plex.invalidate(&record.id);
    Ok(())
}

pub async fn jellyfin_quick_connect_start(
    state: &AppState,
    scope: Scope,
    args: &Value,
) -> AppResult<JellyfinQuickConnectStart> {
    let input: QuickConnectStartArgs = strict_input(args)?;
    let normalized = crate::jellyfin::url::normalize_server_url(
        &input.input.base_url,
        input.input.allow_private_network,
    )?;
    let identity = client_identity(state, scope, &normalized.display)?;
    let client = JellyfinClient::new(normalized.url.clone(), &identity)?;
    let public = client.public_info().await?;
    let initiate = client.quick_connect_initiate().await?;
    state.jellyfin.start_quick_connect(
        &tenant_owner(scope),
        &normalized,
        &public,
        &identity,
        initiate,
    )
}

pub async fn jellyfin_quick_connect_poll(
    state: &AppState,
    scope: Scope,
    args: &Value,
) -> AppResult<JellyfinQuickConnectPoll> {
    let input: QuickConnectHandleArgs = strict_input(args)?;
    let store = jellyfin_store(state, scope);
    let outcome = state
        .jellyfin
        .poll_quick_connect(&tenant_owner(scope), &input.handle, store)
        .await?;
    if let JellyfinQuickConnectPoll::Approved { server } = &outcome {
        state.jellyfin.invalidate(&server.id);
        state.plex.invalidate(&server.id);
    }
    Ok(outcome)
}

pub async fn jellyfin_quick_connect_cancel(
    state: &AppState,
    scope: Scope,
    args: &Value,
) -> AppResult<()> {
    let input: QuickConnectHandleArgs = strict_input(args)?;
    state
        .jellyfin
        .cancel_quick_connect(&tenant_owner(scope), &input.handle)
        .await
}

pub async fn plex_pin_start(
    state: &AppState,
    scope: Scope,
    args: &Value,
) -> AppResult<crate::plex::auth::PlexPinStart> {
    let _: EmptyArgs = strict_input(args)?;
    let pin = state.plex.auth_client(state.version)?.start_pin().await?;
    state.plex.register_pin(&tenant_owner(scope), &pin.id);
    Ok(pin)
}

pub async fn plex_pin_complete(
    state: &AppState,
    scope: Scope,
    args: &Value,
) -> AppResult<MediaServerSummary> {
    let input: PlexPinCompleteArgs = strict_input(args)?;
    let pin = input.pin_id.trim();
    if pin.is_empty() || pin.len() > 32 || !pin.chars().all(|character| character.is_ascii_digit())
    {
        return Err(AppError::media_server_auth(
            "The Plex sign-in code is not valid.",
        ));
    }
    // One completion attempt per started PIN, spent by its owning tenant
    // only. The wait below can hold this request while the user authorizes
    // on plex.tv, exactly as the desktop command does.
    if !state.plex.consume_pin(&tenant_owner(scope), pin) {
        return Err(AppError::media_server_auth(
            "The Plex sign-in code is not valid.",
        ));
    }
    let auth = state.plex.auth_client(state.version)?;
    let token = auth.wait_for_pin(pin, Duration::from_secs(300)).await?;
    let servers = auth.resources(&token).await?;
    let server = first_owned_server(&servers)?;
    let connection = best_connection(server, input.allow_private_network)?;
    let add_input = MediaServerAddInput {
        base_url: connection.uri.clone(),
        kind: Some("plex".to_string()),
        username: String::new(),
        password: String::new(),
        token: Some(server.access_token.clone()),
        name: Some(server.name.clone()),
        allow_private_network: input.allow_private_network,
    };
    add_plex(state, scope, add_input).await
}

/// A validated external link for the browser to open. The web surface never
/// opens anything itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaOpenLink {
    pub url: String,
    pub display_host: String,
}

fn plex_link_url() -> AppResult<Url> {
    let url = Url::parse("https://plex.tv/link")
        .map_err(|_| AppError::internal("The Plex sign-in address is invalid."))?;
    validate_open_url(&url, true)?;
    Ok(url)
}

pub async fn plex_open_link(args: &Value) -> AppResult<MediaOpenLink> {
    let _: EmptyArgs = strict_input(args)?;
    let url = plex_link_url()?;
    Ok(MediaOpenLink {
        display_host: display_host(&url),
        url: url.as_str().to_string(),
    })
}

pub async fn media_server_test(
    state: &AppState,
    scope: Scope,
    args: &Value,
) -> AppResult<MediaServerHealth> {
    let input: MediaServerIdArgs = strict_input(args)?;
    let row = scoped_server(state, scope, &input.server_id)
        .await?
        .ok_or_else(|| AppError::not_found("That media server is not connected."))?;

    match row.kind.as_str() {
        "jellyfin" => test_jellyfin(state, scope, &row).await,
        "plex" => test_plex(state, scope, &row).await,
        _ => Err(AppError::media_server_invalid(
            "That media server kind is not supported.",
        )),
    }
}

async fn test_jellyfin(
    state: &AppState,
    scope: Scope,
    row: &MediaServerRecord,
) -> AppResult<MediaServerHealth> {
    let token = read_token_scoped(scope, &row.kind, &row.id).await?;
    let health = state
        .jellyfin
        .test_connection(row, &token, &client_identity(state, scope, &row.base_url)?)
        .await?;
    state
        .db
        .run({
            let id = row.id.clone();
            let version = health.version.clone();
            let checked_at = health.checked_at;
            move |conn| {
                scoped::update_media_server_health(
                    conn,
                    scope,
                    &id,
                    None,
                    Some(&version),
                    None,
                    None,
                    checked_at,
                )
            }
        })
        .await?;
    state.jellyfin.invalidate(&row.id);

    Ok(MediaServerHealth {
        server_id: row.id.clone(),
        kind: row.kind.clone(),
        ok: true,
        server_name: health.server_name,
        version: health.version,
        user_name: health.user_name,
        movie_libraries: None,
        show_libraries: None,
        checked_at: health.checked_at,
        message: "Jellyfin accepted the stored access token.".to_string(),
    })
}

async fn test_plex(
    state: &AppState,
    scope: Scope,
    row: &MediaServerRecord,
) -> AppResult<MediaServerHealth> {
    let token = read_token_scoped(scope, &row.kind, &row.id).await?;
    let health = state
        .plex
        .test_connection(row, &token, state.version)
        .await?;
    state
        .db
        .run({
            let id = row.id.clone();
            let version = health.version.clone();
            let checked_at = health.checked_at;
            let movie_libraries = health.movie_libraries;
            let show_libraries = health.show_libraries;
            move |conn| {
                scoped::update_media_server_health(
                    conn,
                    scope,
                    &id,
                    None,
                    Some(&version),
                    Some(movie_libraries),
                    Some(show_libraries),
                    checked_at,
                )
            }
        })
        .await?;
    state.plex.invalidate(&row.id);

    Ok(MediaServerHealth {
        server_id: row.id.clone(),
        kind: row.kind.clone(),
        ok: true,
        server_name: health.server_name,
        version: health.version,
        user_name: String::new(),
        movie_libraries: Some(health.movie_libraries),
        show_libraries: Some(health.show_libraries),
        checked_at: health.checked_at,
        message: format!(
            "Plex accepted the stored token. {} and {}.",
            library_label(health.movie_libraries, "movie library", "movie libraries"),
            library_label(health.show_libraries, "show library", "show libraries")
        ),
    })
}

fn library_label(count: i64, singular: &str, plural: &str) -> String {
    if count == 1 {
        format!("1 {singular}")
    } else {
        format!("{count} {plural}")
    }
}

pub async fn media_server_remove(state: &AppState, scope: Scope, args: &Value) -> AppResult<()> {
    let input: MediaServerIdArgs = strict_input(args)?;
    let row = scoped_server(state, scope, &input.server_id)
        .await?
        .ok_or_else(|| AppError::not_found("That media server is not connected."))?;

    let tenant_id = scope.tenant_id;
    let keyring_kind = row.kind.clone();
    let keyring_id = row.id.clone();
    tokio::task::spawn_blocking(move || {
        keyring::delete_media_server_token_scoped(tenant_id, &keyring_kind, &keyring_id)
    })
    .await
    .map_err(|_| AppError::keyring_unavailable())??;

    let removed = state
        .db
        .run({
            let id = row.id.clone();
            move |conn| scoped::delete_media_server(conn, scope, &id)
        })
        .await?;
    if !removed {
        return Err(AppError::not_found("That media server is not connected."));
    }
    state.proxy.shutdown(&row.id);
    state.jellyfin.invalidate(&row.id);
    state.plex.invalidate(&row.id);
    tracing::info!(server_id = %row.id, kind = %row.kind, "media server removed");
    Ok(())
}

pub async fn media_server_browse(
    state: &AppState,
    scope: Scope,
    args: &Value,
) -> AppResult<MediaItemPage> {
    let input: MediaBrowseArgs = strict_input(args)?;
    let input = input.input;
    if input.server_id.trim().is_empty() {
        return Err(AppError::media_server_invalid(
            "Choose a media server first.",
        ));
    }
    let row = scoped_server(state, scope, &input.server_id)
        .await?
        .ok_or_else(|| AppError::not_found("That media server is not connected."))?;

    let token = read_token_scoped(scope, &row.kind, &row.id).await?;
    let mut page = match row.kind.as_str() {
        "jellyfin" => {
            state
                .jellyfin
                .browse(
                    &row,
                    &token,
                    &input,
                    &client_identity(state, scope, &row.base_url)?,
                )
                .await?
        }
        "plex" => {
            state
                .plex
                .browse(&row, &token, &input, state.version)
                .await?
        }
        _ => {
            return Err(AppError::media_server_invalid(
                "That media server kind is not supported.",
            ))
        }
    };

    let (movie_libraries, show_libraries) = if row.kind == "plex" && input.parent_id.is_none() {
        (
            Some(
                page.items
                    .iter()
                    .filter(|item| item.library_type.as_deref() == Some("movie"))
                    .count() as i64,
            ),
            Some(
                page.items
                    .iter()
                    .filter(|item| item.library_type.as_deref() == Some("show"))
                    .count() as i64,
            ),
        )
    } else {
        (None, None)
    };
    let cached = page_items(&page);
    let server_id = row.id.clone();
    let fetched_at = page.fetched_at;
    state
        .db
        .run(move |conn| {
            media::upsert_items(conn, &server_id, &cached, fetched_at)?;
            scoped::update_media_server_health(
                conn,
                scope,
                &server_id,
                None,
                None,
                movie_libraries,
                show_libraries,
                fetched_at,
            )
        })
        .await?;

    // Direct URLs are stored first; the response carries same-origin proxy
    // URLs so an authenticated image loads without a token in its query.
    match (
        Url::parse(&row.base_url),
        state
            .proxy
            .ensure(
                &row.id,
                &row.base_url,
                &token,
                &row.kind,
                &client_identity(state, scope, &row.base_url)?,
            )
            .await,
    ) {
        (Ok(base), Ok(proxy_base)) => {
            if row.kind == "plex" {
                rewrite_plex_image_urls(&mut page, &base, &proxy_base);
            } else {
                rewrite_page_image_urls(&mut page, &base, &proxy_base);
            }
        }
        (Err(_), _) => {}
        (_, Err(error)) => {
            tracing::warn!(code = error.code.as_str(), "media image proxy unavailable");
        }
    }

    Ok(page)
}

async fn connected_server(
    state: &AppState,
    scope: Scope,
    server_id: &str,
) -> AppResult<MediaServerRecord> {
    let id = server_id.trim();
    if id.is_empty() {
        return Err(AppError::media_playback_rejected(
            "Choose a connected media server first.",
        ));
    }
    let row = scoped_server(state, scope, id)
        .await?
        .ok_or_else(|| AppError::not_found("That media server is not connected."))?;
    if row.kind != "jellyfin" && row.kind != "plex" {
        return Err(AppError::media_playback_rejected(
            "Only a Jellyfin or Plex library can play in this player.",
        ));
    }
    Ok(row)
}

async fn load_playback(
    state: &AppState,
    scope: Scope,
    server_id: &str,
    item_id: &str,
) -> AppResult<Option<MediaPlaybackRecord>> {
    let server_id = server_id.to_string();
    let item_id = item_id.to_string();
    state
        .db
        .run(move |conn| scoped::media_playback(conn, scope, &server_id, &item_id))
        .await
}

/// Web adaptation of the desktop native-session attach step. A Plex
/// direct-play variant asks for the desktop native decoder; in the browser
/// a browser-playable container goes straight to the web decoder on the
/// same-origin proxy URL. MKV and other native-only containers stay native:
/// the player shows its unavailable panel and offers the one-time Plex
/// transcode fallback, which is the honest web path for those files.
fn adapt_native_variants(plan: &mut PlaybackPlan) {
    for variant in &mut plan.variants {
        if variant.decoder != PlaybackDecoder::Native {
            continue;
        }
        let container = variant
            .format
            .as_ref()
            .and_then(|format| format.container.as_deref());
        let playable_container = match container {
            None => true,
            Some(container) => matches!(container, "mp4" | "m4v" | "webm" | "mov"),
        };
        let playable_kind = matches!(plan.kind, PlaybackKind::Mp4 | PlaybackKind::Webm);
        if playable_container && playable_kind {
            variant.decoder = PlaybackDecoder::Web;
        }
    }
}

/// Scrub a service-built error so no upstream web URL rides the envelope.
/// The item page stays reachable through media_playback_open.
fn scrub_external_url(error: AppError) -> AppError {
    let mut error = error;
    error.external_url = None;
    error
}

pub async fn media_playback_plan(
    state: &AppState,
    scope: Scope,
    args: &Value,
) -> AppResult<PlaybackPlan> {
    let input: MediaPlaybackPlanArgs = strict_input(args)?;
    let item_id = input.item_id.trim();
    if item_id.is_empty() || item_id.len() > 200 {
        return Err(AppError::media_playback_rejected(
            "Choose a media server item to play.",
        ));
    }
    let row = connected_server(state, scope, &input.server_id).await?;
    let item_id = parse_media_item_id_for(&row.kind, &row.id, item_id).to_string();
    let (subtitle_stream_id, start_position_sec) = validate_playback_options(
        &row.kind,
        input.subtitle_stream_id.as_deref(),
        input.start_position_sec,
    )?;
    if input.force_transcode.unwrap_or(false) && row.kind != "plex" {
        return Err(AppError::media_playback_rejected(
            "The server fallback is only available for Plex.",
        ));
    }
    let options = PlexPlaybackOptions {
        burn_in_stream_id: subtitle_stream_id.as_deref(),
        start_position_sec,
        force_transcode: input.force_transcode.unwrap_or(false),
    };
    let token = read_token_scoped(scope, &row.kind, &row.id).await?;
    let proxy_base = state
        .proxy
        .ensure(
            &row.id,
            &row.base_url,
            &token,
            &row.kind,
            &client_identity(state, scope, &row.base_url)?,
        )
        .await?;
    let local = load_playback(state, scope, &row.id, &item_id).await?;
    let default_quality = state
        .db
        .run(move |conn| scoped::settings_get(conn, scope))
        .await?
        .default_quality;
    let plan_result = match row.kind.as_str() {
        "jellyfin" => {
            state
                .jellyfin
                .playback_plan(
                    &row,
                    &token,
                    &item_id,
                    &proxy_base,
                    local.as_ref(),
                    &default_quality,
                    &client_identity(state, scope, &row.base_url)?,
                )
                .await
        }
        "plex" => {
            state
                .plex
                .playback_plan(
                    &row,
                    &token,
                    &item_id,
                    &proxy_base,
                    local.as_ref(),
                    &default_quality,
                    state.version,
                    options,
                )
                .await
        }
        _ => Err(AppError::media_playback_rejected(
            "Only a Jellyfin or Plex library can play in this player.",
        )),
    };
    let mut plan = plan_result.map_err(scrub_external_url)?;
    // The browser never receives the upstream item page URL inside a plan.
    // Opening the item in its own server UI goes through
    // media_playback_open, which validates the URL before returning it.
    plan.source_page = String::new();
    adapt_native_variants(&mut plan);
    match row.kind.as_str() {
        "jellyfin" if plan.kind == PlaybackKind::Hls => {
            let session_id = plan.play_session_id.as_deref().ok_or_else(|| {
                AppError::jellyfin_transcode_required(
                    "The Jellyfin transcode plan has no session id. Open the item in Jellyfin instead.",
                    String::new(),
                )
            })?;
            let proxied_item_id = plan.item_id.as_deref().unwrap_or(&item_id).to_string();
            let session_ids = jellyfin_transcode_session_ids(session_id);
            if let Err(error) =
                state
                    .proxy
                    .register_jellyfin_transcodes(&row.id, &session_ids, &proxied_item_id)
            {
                tracing::warn!(
                    code = error.code.as_str(),
                    "Jellyfin transcode proxy session was not registered"
                );
                let client = JellyfinClient::new(
                    Url::parse(&row.base_url).map_err(|_| {
                        AppError::media_server_invalid("The stored Jellyfin address is invalid.")
                    })?,
                    &client_identity(state, scope, &row.base_url)?,
                )?;
                for id in &session_ids {
                    let _ = client.stop_transcode(&token, id).await;
                }
                return Err(AppError::jellyfin_transcode_required(
                    "The Jellyfin transcode proxy could not start. Open the item in Jellyfin instead.",
                    String::new(),
                ));
            }
            Ok(plan)
        }
        "plex" if plan.kind == PlaybackKind::Hls => {
            let session_id = plan.play_session_id.as_deref().ok_or_else(|| {
                AppError::plex_transcode_failed(
                    "The Plex transcode plan has no session id. Open the item in Plex instead.",
                    String::new(),
                )
            })?;
            if let Err(error) = state.proxy.register_plex_transcode(&row.id, session_id) {
                tracing::warn!(
                    code = error.code.as_str(),
                    "Plex transcode proxy session was not registered"
                );
                let _ = state
                    .plex
                    .stop_transcode(&row, &token, session_id, state.version)
                    .await;
                return Err(AppError::plex_transcode_failed(
                    "The Plex transcode proxy could not start. Open the item in Plex instead.",
                    String::new(),
                ));
            }
            Ok(plan)
        }
        _ => Ok(plan),
    }
}

/// Optional plan overrides are Plex-only. The subtitle stream id must be a
/// numeric Plex stream id and the start position is bounded like progress.
fn validate_playback_options(
    kind: &str,
    subtitle_stream_id: Option<&str>,
    start_position_sec: Option<i64>,
) -> AppResult<(Option<String>, Option<i64>)> {
    let subtitle_stream_id = subtitle_stream_id
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if kind != "plex" && (subtitle_stream_id.is_some() || start_position_sec.is_some()) {
        return Err(AppError::media_playback_rejected(
            "Playback replanning is only available for Plex.",
        ));
    }
    if let Some(stream_id) = subtitle_stream_id {
        if !safe_burn_in_stream_id(stream_id) {
            return Err(AppError::media_playback_rejected(
                "The Plex subtitle stream id is not valid.",
            ));
        }
    }
    Ok((
        subtitle_stream_id.map(str::to_string),
        start_position_sec.map(|position| position.clamp(0, 100 * 60 * 60)),
    ))
}

pub async fn media_transcode_stop(state: &AppState, scope: Scope, args: &Value) -> AppResult<()> {
    let input: MediaTranscodeStopArgs = strict_input(args)?;
    let row = connected_server(state, scope, &input.server_id).await?;
    let session_id = input.session_id.trim();
    if session_id.is_empty()
        || session_id.len() > 128
        || !session_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(AppError::media_playback_rejected(
            "The transcode session id is not valid.",
        ));
    }
    let token = read_token_scoped(scope, &row.kind, &row.id).await?;
    match row.kind.as_str() {
        "jellyfin" => {
            JellyfinClient::new(
                Url::parse(&row.base_url).map_err(|_| {
                    AppError::media_server_invalid("The stored Jellyfin address is invalid.")
                })?,
                &client_identity(state, scope, &row.base_url)?,
            )?
            .stop_transcode(&token, session_id)
            .await
        }
        "plex" => {
            if !crate::plex::client::safe_transcode_session(session_id) {
                return Err(AppError::media_playback_rejected(
                    "The Plex transcode session id is not valid.",
                ));
            }
            let outcome = state
                .plex
                .stop_transcode(&row, &token, session_id, state.version)
                .await;
            state.proxy.clear_plex_transcode(&row.id);
            outcome
        }
        _ => Err(AppError::media_playback_rejected(
            "Only a Jellyfin or Plex transcode can be stopped.",
        )),
    }
}

pub async fn media_progress_set(
    state: &AppState,
    scope: Scope,
    args: &Value,
) -> AppResult<MediaProgressResult> {
    let input: MediaProgressArgs = strict_input(args)?;
    let input = input.input;
    let event = match input.event.trim() {
        "playing" => PlaybackReportEvent::Playing,
        "progress" => PlaybackReportEvent::Progress,
        "stopped" => PlaybackReportEvent::Stopped,
        _ => {
            return Err(AppError::media_playback_rejected(
                "The playback event must be playing, progress or stopped.",
            ))
        }
    };
    let row = connected_server(state, scope, &input.server_id).await?;
    let item_id = parse_media_item_id_for(&row.kind, &row.id, input.item_id.trim()).to_string();
    if item_id.is_empty() || item_id.len() > 128 {
        return Err(AppError::media_playback_rejected(
            "The media server item id is not valid.",
        ));
    }
    let duration_sec = input.duration_sec.clamp(0, 100 * 60 * 60);
    let position_sec = if duration_sec > 0 {
        input.position_sec.clamp(0, duration_sec)
    } else {
        input.position_sec.clamp(0, 100 * 60 * 60)
    };
    let played = input.played.unwrap_or(false)
        || (duration_sec > 0
            && position_sec.saturating_mul(100) >= duration_sec.saturating_mul(90));
    let now = crate::db::now_secs();
    let record = MediaPlaybackRecord {
        server_id: row.id.clone(),
        item_id: item_id.clone(),
        position_sec,
        duration_sec,
        played,
        play_session_id: input.play_session_id.clone(),
        updated_at: now,
    };
    state
        .db
        .run({
            let record = record.clone();
            move |conn| scoped::save_media_playback(conn, scope, &record)
        })
        .await?;

    let token = read_token_scoped(scope, &row.kind, &row.id).await?;
    // The proxy holds the live Jellyfin HLS session. Direct play reports keep
    // the direct-play method, and the browser cannot set this flag.
    let transcode = input
        .play_session_id
        .as_deref()
        .is_some_and(|session| state.proxy.jellyfin_transcode_has_session(&row.id, session));
    let report = PlaybackReport {
        item_id: &item_id,
        media_source_id: input.media_source_id.as_deref(),
        play_session_id: input.play_session_id.as_deref(),
        position_sec,
        paused: input.paused && event != PlaybackReportEvent::Stopped,
        transcode,
    };
    let result = match row.kind.as_str() {
        "jellyfin" => {
            state
                .jellyfin
                .report_progress(
                    &row,
                    &token,
                    event,
                    &report,
                    transcode,
                    &client_identity(state, scope, &row.base_url)?,
                )
                .await
        }
        "plex" => {
            state
                .plex
                .report_progress(
                    &row,
                    &token,
                    event,
                    &item_id,
                    position_sec,
                    duration_sec,
                    played,
                    input.paused && event != PlaybackReportEvent::Stopped,
                    state.version,
                )
                .await
        }
        _ => Err(AppError::media_playback_rejected(
            "Only a Jellyfin or Plex library can report progress.",
        )),
    };
    let reported = match result {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(
                code = error.code.as_str(),
                event = event.as_str(),
                server_kind = %row.kind,
                "media server progress report failed"
            );
            false
        }
    };

    Ok(MediaProgressResult {
        server_id: row.id,
        item_id,
        position_sec,
        duration_sec,
        played,
        reported,
        message: if reported {
            None
        } else {
            Some(
                "Playback continues; the media server did not acknowledge the last progress report."
                    .to_string(),
            )
        },
    })
}

/// Saved media-server positions for the caller's Continue watching rail.
///
/// The rows are read through [`scoped::media_continue_list`], so both the
/// playback row and its server row must belong to the caller's tenant. Only
/// cached item metadata is returned, with artwork rewritten to the same-origin
/// authenticated proxy. No token, upstream URL or other tenant's row can reach
/// the response; artwork that cannot be proxied is dropped instead.
pub async fn media_continue_list(
    state: &AppState,
    scope: Scope,
    args: &Value,
) -> AppResult<Vec<MediaContinueEntryDto>> {
    let input: MediaContinueArgs = strict_input(args)?;
    let limit = input
        .input
        .unwrap_or_default()
        .limit
        .unwrap_or(20)
        .clamp(1, 50) as i64;
    let rows = state
        .db
        .run(move |conn| scoped::media_continue_list(conn, scope, limit))
        .await?;
    let mut proxies: HashMap<String, Option<String>> = HashMap::new();
    let mut entries = Vec::with_capacity(rows.len());
    for row in rows {
        let crate::db::media::MediaContinueRecord {
            server_id,
            server_kind,
            server_name,
            server_base_url,
            item,
            position_sec,
            duration_sec,
            updated_at,
        } = row;
        let proxy = match proxies.get(&server_id) {
            Some(value) => value.clone(),
            None => {
                let value = match read_token_scoped(scope, &server_kind, &server_id).await {
                    Ok(token) => state
                        .proxy
                        .ensure(
                            &server_id,
                            &server_base_url,
                            &token,
                            &server_kind,
                            &client_identity(state, scope, &server_base_url)?,
                        )
                        .await
                        .ok(),
                    Err(_) => None,
                };
                proxies.insert(server_id.clone(), value.clone());
                value
            }
        };
        let mut item = item;
        match (Url::parse(&server_base_url), proxy) {
            (Ok(base), Some(proxy_base)) if server_kind == "plex" => {
                rewrite_plex_item_image_urls(&mut item, &base, &proxy_base);
            }
            (Ok(base), Some(proxy_base)) => {
                rewrite_item_image_urls(&mut item, &base, &proxy_base);
            }
            _ => {
                item.poster_url = None;
                item.backdrop_url = None;
            }
        }
        entries.push(MediaContinueEntryDto {
            id: item.id.clone(),
            server_id,
            server_kind,
            server_name,
            item,
            position_sec,
            duration_sec,
            percent: crate::domain::percent(position_sec, duration_sec),
            updated_at,
        });
    }
    Ok(entries)
}

/// Validate a URL the browser is about to open. Only http or https, a host,
/// no userinfo, and no token-carrying query name survives. The fixed Plex
/// link additionally requires https.
fn validate_open_url(url: &Url, https_only: bool) -> AppResult<()> {
    let scheme_ok = if https_only {
        url.scheme() == "https"
    } else {
        url.scheme() == "http" || url.scheme() == "https"
    };
    if !scheme_ok {
        return Err(AppError::media_server_invalid(
            "The media server address must use http or https.",
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(AppError::media_server_invalid(
            "The media server address must not contain a user name or password.",
        ));
    }
    if url.host_str().is_none() {
        return Err(AppError::media_server_invalid(
            "The stored media server address has no host.",
        ));
    }
    // A token can hide in the fragment just as well as in the query: web
    // app item links carry their parameters after the '#'. Scan both.
    let mut segments: Vec<&str> = Vec::new();
    if let Some(query) = url.query() {
        segments.push(query);
    }
    if let Some(fragment) = url.fragment() {
        segments.push(fragment.rsplit('?').next().unwrap_or(fragment));
        segments.push(fragment);
    }
    for segment in segments {
        for (name, _) in url::form_urlencoded::parse(segment.as_bytes()) {
            let name = name.to_ascii_lowercase();
            if matches!(
                name.as_str(),
                "api_key" | "apikey" | "token" | "access_token" | "x-plex-token" | "x-emby-token"
            ) {
                return Err(AppError::media_server_invalid(
                    "The media server address must not carry a token.",
                ));
            }
        }
        // Raw key scan for fragment shapes form parsing misses, such as a
        // leading path segment before the first '='.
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
                return Err(AppError::media_server_invalid(
                    "The media server address must not carry a token.",
                ));
            }
        }
    }
    Ok(())
}

fn display_host(url: &Url) -> String {
    url.host_str().unwrap_or("unknown-host").to_string()
}

pub async fn media_playback_open(
    state: &AppState,
    scope: Scope,
    args: &Value,
) -> AppResult<PlaybackSourceLink> {
    let input: MediaPlaybackOpenArgs = strict_input(args)?;
    let row = connected_server(state, scope, &input.server_id).await?;
    let item_id = parse_media_item_id_for(&row.kind, &row.id, input.item_id.trim());
    let raw_url = match row.kind.as_str() {
        "plex" => plex_web_url(&row.base_url, &row.user_id, item_id)?,
        _ => jellyfin_web_url(&row.base_url, item_id)?,
    };
    let url = Url::parse(&raw_url).map_err(|_| {
        AppError::media_server_invalid("The stored media server address is invalid.")
    })?;
    validate_open_url(
        &url,
        url.scheme() == "https" && url.host_str() == Some("plex.tv"),
    )?;
    let display_host = display_host(&url);
    tracing::info!(server_id = %row.id, kind = %row.kind, "opened the media server web item page");
    Ok(PlaybackSourceLink {
        url: url.as_str().to_string(),
        display_host,
    })
}

/// What the page receives when it asks to open a server web interface. The
/// desktop build opens the URL itself and returns only the host; the web
/// build returns the validated token-free URL so the browser opens it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaServerOpenWebResult {
    pub url: String,
    pub display_host: String,
}

fn validate_media_server_id(value: &str) -> AppResult<&str> {
    let id = value.trim();
    if id.is_empty() {
        return Err(AppError::media_server_invalid(
            "Choose a connected media server first.",
        ));
    }
    if id.len() > 200 {
        return Err(AppError::media_server_invalid(
            "That media server id is too long.",
        ));
    }
    if id.chars().any(char::is_control) {
        return Err(AppError::media_server_invalid(
            "That media server id is not valid.",
        ));
    }
    Ok(id)
}

/// Build the token-free web root for a stored server. The stored base
/// address is the only input: a query or fragment is dropped and userinfo
/// is refused, so a credential saved by mistake cannot ride into the browser.
fn media_server_web_url(kind: &str, base_url: &str) -> AppResult<Url> {
    if kind != "jellyfin" && kind != "plex" {
        return Err(AppError::media_server_invalid(
            "Only a Jellyfin or Plex server can be opened.",
        ));
    }
    let mut url = Url::parse(base_url.trim()).map_err(|_| {
        AppError::media_server_invalid("The stored media server address is invalid.")
    })?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err(AppError::media_server_invalid(
            "The stored media server address must use http or https.",
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(AppError::media_server_invalid(
            "The stored media server address must not contain a user name or password.",
        ));
    }
    if url.host_str().is_none() {
        return Err(AppError::media_server_invalid(
            "The stored media server address has no host.",
        ));
    }

    let prefix = url.path().trim_end_matches('/').to_string();
    let path = if kind == "jellyfin" {
        format!("{prefix}/web/")
    } else {
        format!("{prefix}/web/index.html")
    };
    url.set_path(&path);
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

pub async fn media_server_open(
    state: &AppState,
    scope: Scope,
    args: &Value,
) -> AppResult<MediaServerOpenWebResult> {
    let input: MediaServerIdArgs = strict_input(args)?;
    let id = validate_media_server_id(&input.server_id)?;
    let row = scoped_server(state, scope, id)
        .await?
        .ok_or_else(|| AppError::not_found("That media server is not connected."))?;
    let url = media_server_web_url(&row.kind, &row.base_url)?;
    validate_open_url(&url, false)?;
    let display_host = display_host(&url);
    tracing::info!(
        server_id = %row.id,
        kind = %row.kind,
        host = %display_host,
        "opened the media server web page"
    );
    Ok(MediaServerOpenWebResult {
        url: url.as_str().to_string(),
        display_host,
    })
}

fn host_label(base_url: &str) -> String {
    Url::parse(base_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .unwrap_or_else(|| "unknown-host".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;

    #[test]
    fn jellyfin_and_plex_web_urls_keep_the_base_path() {
        assert_eq!(
            media_server_web_url("jellyfin", "http://192.168.1.20:8096")
                .expect("jellyfin")
                .as_str(),
            "http://192.168.1.20:8096/web/"
        );
        assert_eq!(
            media_server_web_url("plex", "http://192.168.1.30:32400")
                .expect("plex")
                .as_str(),
            "http://192.168.1.30:32400/web/index.html"
        );
    }

    #[test]
    fn web_urls_carry_no_token_query_or_fragment() {
        let token = "eyJ0eXAiOiJKV1QiLCJhbGciOiJIUzI1NiJ9.secret";
        for kind in ["jellyfin", "plex"] {
            let base = format!(
                "http://192.168.1.20:8096/?X-Emby-Token={token}&X-Plex-Token={token}#/details?id=x"
            );
            let url = media_server_web_url(kind, &base).expect("builds");
            assert!(url.query().is_none());
            assert!(url.fragment().is_none());
            assert!(!url.as_str().contains(token));
        }

        let userinfo = format!("http://user:{token}@192.168.1.20:8096");
        let error = media_server_web_url("jellyfin", &userinfo).expect_err("userinfo refused");
        assert_eq!(error.code, ErrorCode::MediaServerInvalid);
        assert!(!error.message.contains(token));
    }

    #[test]
    fn open_url_validation_refuses_tokens_and_userinfo() {
        let token = "token-value-that-must-not-leak";
        for raw in [
            format!("http://192.168.1.20:8096/web/?api_key={token}"),
            format!("https://media.example.com/web/#x?access_token={token}"),
            format!("http://user:{token}@192.168.1.20:8096/web/"),
            "file:///D:/media".to_string(),
        ] {
            let url = Url::parse(&raw).expect("parse");
            let error = validate_open_url(&url, false).expect_err("refused");
            assert_eq!(error.code, ErrorCode::MediaServerInvalid, "{raw}");
            assert!(!error.message.contains(token), "{raw}");
        }
        let good = Url::parse("http://192.168.1.20:8096/web/#/details?id=movie-1").expect("parse");
        assert!(validate_open_url(&good, false).is_ok());
        assert!(
            validate_open_url(&good, true).is_err(),
            "https only refuses http"
        );
    }

    #[test]
    fn plex_link_is_the_fixed_https_address() {
        let url = plex_link_url().expect("plex link");
        assert_eq!(url.as_str(), "https://plex.tv/link");
        assert_eq!(url.host_str(), Some("plex.tv"));
        assert!(url.query().is_none());
    }

    #[test]
    fn media_server_ids_are_checked_as_text() {
        assert_eq!(
            validate_media_server_id("  jf_abc  ").expect("trimmed"),
            "jf_abc"
        );
        for bad in ["", "   ", &"a".repeat(201)] {
            assert_eq!(
                validate_media_server_id(bad).expect_err("bad id").code,
                ErrorCode::MediaServerInvalid
            );
        }
        assert_eq!(
            validate_media_server_id("jf_\n_abc")
                .expect_err("control")
                .code,
            ErrorCode::MediaServerInvalid
        );
    }

    #[test]
    fn playback_options_are_optional_and_plex_only() {
        assert_eq!(
            validate_playback_options("plex", None, None).expect("defaults"),
            (None, None)
        );
        assert_eq!(
            validate_playback_options("plex", Some(" 52 "), Some(-5)).expect("burn-in"),
            (Some("52".to_string()), Some(0))
        );
        assert!(validate_playback_options("plex", Some("abc"), None).is_err());
        assert!(validate_playback_options("jellyfin", Some("52"), None).is_err());
        assert!(validate_playback_options("jellyfin", None, Some(30)).is_err());
    }

    #[test]
    fn native_variants_adapt_only_for_browser_playable_containers() {
        let mut plan = sample_plan(PlaybackKind::Mp4, Some("mp4"));
        adapt_native_variants(&mut plan);
        assert_eq!(plan.variants[0].decoder, PlaybackDecoder::Web);

        let mut plan = sample_plan(PlaybackKind::Mkv, Some("mkv"));
        adapt_native_variants(&mut plan);
        assert_eq!(plan.variants[0].decoder, PlaybackDecoder::Native);

        let mut plan = sample_plan(PlaybackKind::Mp4, Some("mkv"));
        adapt_native_variants(&mut plan);
        assert_eq!(
            plan.variants[0].decoder,
            PlaybackDecoder::Native,
            "an mkv container behind an mp4 kind still stays native"
        );
    }

    fn sample_plan(kind: PlaybackKind, container: Option<&str>) -> PlaybackPlan {
        PlaybackPlan {
            title_id: "plex:px_1:1001".to_string(),
            title: "A Film".to_string(),
            year: 2024,
            url: "/media/px_1/library/parts/22/film.mp4".to_string(),
            kind,
            variants: vec![crate::player::PlaybackVariant {
                id: "22".to_string(),
                label: "Source".to_string(),
                url: "/media/px_1/library/parts/22/film.mp4".to_string(),
                kind,
                decoder: PlaybackDecoder::Native,
                format: container.map(|container| crate::player::PlaybackFormatHint {
                    container: Some(container.to_string()),
                    video_codec: Some("h264".to_string()),
                    audio_codec: Some("aac".to_string()),
                    confidence: crate::player::FormatConfidence::Known,
                }),
                native_session_id: None,
                height: Some(1080),
                bitrate: Some(8000),
            }],
            default_variant_id: "22".to_string(),
            duration_sec: 7200,
            poster: "/media/px_1/library/metadata/1001/thumb".to_string(),
            subtitles: Vec::new(),
            headers: Vec::new(),
            license_label: "Native play".to_string(),
            license_url: String::new(),
            source_page: "http://192.168.1.20:32400/web/index.html".to_string(),
            source_name: "Plex".to_string(),
            play_session_id: None,
            media_source_id: None,
            item_id: Some("1001".to_string()),
            server_id: Some("px_1".to_string()),
            resume_position_sec: None,
        }
    }
}

#[cfg(test)]
mod integration_tests {
    use super::*;
    use crate::jellyfin::mock::{MockJellyfin, Reply};
    use crate::server::front_proxy::{FrontProxyConfig, PROOF_HEADER, REMOTE_USER_HEADER};
    use axum::body::Body as TestBody;
    use axum::http::{header, Method};
    use axum::Router;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Once;
    use tower::ServiceExt;

    const TEST_PROOF: &str = "test-proxy-proof-value";
    const JELLYFIN_TOKEN: &str = "jellyfin-token-123";
    const PLEX_TOKEN: &str = "plex-token-456";

    static SECRET_STORE: Once = Once::new();

    fn ensure_secret_store() {
        SECRET_STORE.call_once(|| {
            let dir = std::env::temp_dir().join(format!(
                "marquee-media-dispatch-tests-{}",
                std::process::id()
            ));
            let _ = std::fs::create_dir_all(&dir);
            keyring::init_secret_store_path(dir.join("marquee-secret-store.json"));
        });
    }

    struct MediaTestServer {
        router: Router,
        #[allow(dead_code)]
        root: PathBuf,
        app: Arc<AppState>,
    }

    impl Drop for MediaTestServer {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn build_test_server(name: &str, plex_auth_base: Option<Url>) -> MediaTestServer {
        ensure_secret_store();
        let root = std::env::temp_dir().join(format!(
            "marquee-media-dispatch-test-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let dist = root.join("dist");
        std::fs::create_dir_all(&dist).expect("dist dir");
        std::fs::write(dist.join("index.html"), "<html>shell</html>").expect("index");

        let db = crate::db::Db::open_in_memory().expect("memory db");
        let images =
            crate::image_cache::ImageCache::new(root.join("images"), "0.1.0").expect("images");
        let app_state = crate::state::AppState::new(db, images, "0.1.0").expect("app state");
        if let Some(base) = plex_auth_base {
            app_state.plex.set_auth_base_for_test(base);
        }
        let app = Arc::new(app_state);
        let state = crate::server::ServerState {
            app: Arc::clone(&app),
            dist_dir: dist,
        };
        let router = crate::server::router(
            state,
            FrontProxyConfig::from_secret(Some(TEST_PROOF.to_string())),
        );
        MediaTestServer { router, root, app }
    }

    /// Seed one server row and its tenant-scoped credential for a subject.
    fn seed_server(
        server: &MediaTestServer,
        subject: &str,
        id: &str,
        kind: &str,
        base_url: &str,
        user_id: &str,
        token: &str,
    ) {
        let scope = server
            .app
            .db
            .with_conn(|conn| scoped::resolve_or_claim(conn, subject))
            .expect("seed scope");
        let record = MediaServerRecord {
            id: id.to_string(),
            kind: kind.to_string(),
            name: "Seeded Server".to_string(),
            base_url: base_url.to_string(),
            user_id: user_id.to_string(),
            user_name: (kind == "jellyfin").then_some("alex".to_string()),
            server_version: Some("1.0.0".to_string()),
            movie_libraries: None,
            show_libraries: None,
            created_at: 100,
            last_seen_at: Some(100),
        };
        server
            .app
            .db
            .with_conn(|conn| scoped::insert_media_server(conn, scope, &record))
            .expect("seed row");
        keyring::write_media_server_token_scoped(scope.tenant_id, kind, id, token)
            .expect("seed token");
    }

    async fn invoke(
        server: &MediaTestServer,
        subject: &str,
        payload: &str,
    ) -> (axum::http::StatusCode, Value, String) {
        let request = axum::http::Request::builder()
            .method(Method::POST)
            .uri("/api/invoke")
            .header(header::CONTENT_TYPE, "application/json")
            .header(PROOF_HEADER, TEST_PROOF)
            .header(REMOTE_USER_HEADER, subject)
            .body(TestBody::from(payload.to_string()))
            .expect("request");
        let response = server
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let text = String::from_utf8_lossy(bytes.as_ref()).to_string();
        let value =
            serde_json::from_str(&text).unwrap_or_else(|_| serde_json::json!({ "raw": text }));
        (status, value, text)
    }

    async fn invoke_cmd(
        server: &MediaTestServer,
        subject: &str,
        command: &str,
        args: &str,
    ) -> (axum::http::StatusCode, Value, String) {
        let payload = format!(r#"{{"command":"{command}","args":{args}}}"#);
        invoke(server, subject, &payload).await
    }

    fn assert_no_leak(text: &str, needles: &[&str]) {
        for needle in needles {
            assert!(
                !text.contains(needle),
                "browser payload must not contain {needle:?}: {text}"
            );
        }
    }

    fn jellyfin_mock() -> MockJellyfin {
        MockJellyfin::start(|request| {
            if request.path == "/System/Info/Public" {
                Reply::json(200, r#"{"ServerName":"Living Room","Version":"10.10.7"}"#)
            } else if request.path == "/Users/AuthenticateByName" {
                Reply::json(
                    200,
                    r#"{"AccessToken":"jellyfin-token-123","ServerId":"srv-1","User":{"Id":"user-1","Name":"alex"}}"#,
                )
            } else if request.path == "/Users/Me" {
                Reply::json(200, r#"{"Id":"user-1","Name":"alex"}"#)
            } else if request.path == "/Users/user-1/Views" {
                Reply::json(
                    200,
                    r#"{"Items":[{"Id":"view-movies","Name":"Movies","Type":"CollectionFolder","CollectionType":"movies","ImageTags":{"Primary":"view-tag"}}],"TotalRecordCount":1}"#,
                )
            } else if request.path.starts_with("/Users/user-1/Items/movie-1") {
                Reply::json(
                    200,
                    r#"{"Id":"movie-1","Name":"A Film","Type":"Movie","ProductionYear":2024,"RunTimeTicks":72000000000,"ImageTags":{"Primary":"poster-tag"},"UserData":{"PlayedPercentage":0,"PlaybackPositionTicks":0}}"#,
                )
            } else if request.path.starts_with("/Users/user-1/Items?") {
                Reply::json(
                    200,
                    r#"{"Items":[{"Id":"movie-1","Name":"A Film","Type":"Movie","ProductionYear":2024,"RunTimeTicks":72000000000,"ImageTags":{"Primary":"poster-tag"},"UserData":{"PlayedPercentage":0,"PlaybackPositionTicks":0}}],"TotalRecordCount":1}"#,
                )
            } else if request.path == "/Users/user-1/Items/view-movies" {
                Reply::json(
                    200,
                    r#"{"Id":"view-movies","Name":"Movies","Type":"CollectionFolder","CollectionType":"movies","ImageTags":{"Primary":"view-tag"}}"#,
                )
            } else if request.path.starts_with("/Items/movie-1/PlaybackInfo") {
                Reply::json(
                    200,
                    r#"{"PlaySessionId":"play-session-1","MediaSources":[{"Id":"source-1","Container":"mov,mp4,m4a,3gp,3g2,mj2","RunTimeTicks":72000000000,"SupportsDirectPlay":true,"MediaStreams":[{"Type":"Video","Codec":"h264","Index":0},{"Type":"Audio","Codec":"aac","Index":1,"Language":"eng"},{"Type":"Subtitle","Codec":"srt","Index":3,"Language":"en","DisplayTitle":"English"}]}]}"#,
                )
            } else if request.path.starts_with("/Sessions/Playing")
                || request.path.starts_with("/Videos/ActiveEncodings")
            {
                Reply::status(204)
            } else {
                Reply::status(404)
            }
        })
    }

    fn jellyfin_qc_mock() -> MockJellyfin {
        let connect_calls = Arc::new(AtomicUsize::new(0));
        MockJellyfin::start(move |request| {
            if request.path == "/System/Info/Public" {
                Reply::json(200, r#"{"ServerName":"Living Room","Version":"10.10.7"}"#)
            } else if request.path == "/QuickConnect/Initiate" {
                Reply::json(
                    200,
                    r#"{"Secret":"qc-secret-999","Code":"ABC123","Authenticated":false}"#,
                )
            } else if request.path.starts_with("/QuickConnect/Connect") {
                let call = connect_calls.fetch_add(1, Ordering::Relaxed);
                Reply::json(
                    200,
                    format!(
                        r#"{{"Secret":"qc-secret-999","Code":"ABC123","Authenticated":{}}}"#,
                        call >= 1
                    ),
                )
            } else if request.path == "/Users/AuthenticateWithQuickConnect" {
                Reply::json(
                    200,
                    r#"{"AccessToken":"jellyfin-qc-token-777","ServerId":"srv-1","User":{"Id":"user-1","Name":"alex"}}"#,
                )
            } else if request.path.starts_with("/QuickConnect/Cancel") {
                Reply::status(204)
            } else {
                Reply::status(404)
            }
        })
    }

    const PLEX_METADATA: &str = r#"{"MediaContainer":{"size":1,"Video":[{
        "ratingKey":"1001","type":"movie","title":"A Film","year":2024,
        "duration":7200000,"viewOffset":0,"thumb":"/library/metadata/1001/thumb",
        "librarySectionID":"1",
        "Media":[{
          "id":12,"container":"mp4","duration":7200000,"bitrate":8000,
          "height":1080,"videoCodec":"h264","audioCodec":"aac",
          "Part":[{"id":22,"key":"/library/parts/22/1700000000/film.mp4",
                   "container":"mp4","duration":7200000,
                   "Stream":[
                     {"streamType":1,"codec":"h264","height":1080,"bitrate":8000},
                     {"streamType":2,"codec":"aac","language":"en"},
                     {"id":51,"streamType":3,"codec":"srt","language":"English",
                      "languageTag":"en","displayTitle":"English",
                      "key":"/library/streams/51"}
                   ]}]
        }]
    }]}}"#;

    fn plex_mock() -> MockJellyfin {
        MockJellyfin::start(|request| {
            if request.path == "/" {
                Reply::json(
                    200,
                    r#"{"MediaContainer":{"friendlyName":"Living Room Plex","version":"1.41.4","machineIdentifier":"machine-1"}}"#,
                )
            } else if request.path == "/library/sections" {
                Reply::json(
                    200,
                    r#"{"MediaContainer":{"size":2,"Directory":[{"key":"1","type":"movie","title":"Films"},{"key":"2","type":"show","title":"Shows"}]}}"#,
                )
            } else if request.path == "/library/metadata/1001" {
                Reply::json(200, PLEX_METADATA)
            } else if request.path.starts_with("/:/timeline")
                || request.path.starts_with("/:/scrobble")
                || request
                    .path
                    .starts_with("/video/:/transcode/universal/stop")
            {
                Reply::json(200, "{}")
            } else {
                Reply::status(404)
            }
        })
    }

    fn plex_auth_mock(plex_base: String) -> MockJellyfin {
        MockJellyfin::start(move |request| {
            if request.path == "/api/v2/pins?strong=false" {
                Reply::json(
                    200,
                    r#"{"id":4242,"code":"PINX42","expiresAt":"2999-01-01T00:00:00Z"}"#,
                )
            } else if request.path == "/api/v2/pins/4242" {
                Reply::json(200, r#"{"id":4242,"authToken":"plex-account-token-999"}"#)
            } else if request.path == "/api/v2/resources" {
                Reply::json(
                    200,
                    format!(
                        r#"[{{"name":"Living Room Plex","provides":"server","owned":true,"accessToken":"plex-server-token-999","clientIdentifier":"machine-1","connections":[{{"uri":"{plex_base}","local":true,"relay":false}}]}}]"#
                    ),
                )
            } else {
                Reply::status(404)
            }
        })
    }

    #[tokio::test]
    async fn all_seventeen_media_commands_refuse_a_missing_or_reserved_subject() {
        let server = build_test_server("subject", None);
        let calls: Vec<String> = vec![
            r#"{"command":"media_server_list","args":{}}"#.to_string(),
            r#"{"command":"media_server_add","args":{"input":{"baseUrl":"https://media.example.com","kind":"jellyfin","username":"alex","password":"pw"}}}"#.to_string(),
            r#"{"command":"jellyfin_quick_connect_start","args":{"input":{"baseUrl":"https://media.example.com","allowPrivateNetwork":true}}}"#.to_string(),
            format!(r#"{{"command":"jellyfin_quick_connect_poll","args":{{"handle":"{}"}}}}"#, "0".repeat(32)),
            format!(r#"{{"command":"jellyfin_quick_connect_cancel","args":{{"handle":"{}"}}}}"#, "0".repeat(32)),
            r#"{"command":"plex_pin_start","args":{}}"#.to_string(),
            r#"{"command":"plex_pin_complete","args":{"pinId":"1234","allowPrivateNetwork":true}}"#.to_string(),
            r#"{"command":"plex_open_link","args":{}}"#.to_string(),
            r#"{"command":"media_server_test","args":{"serverId":"jf_x"}}"#.to_string(),
            r#"{"command":"media_server_remove","args":{"serverId":"jf_x"}}"#.to_string(),
            r#"{"command":"media_server_browse","args":{"input":{"serverId":"jf_x"}}}"#.to_string(),
            r#"{"command":"media_playback_plan","args":{"serverId":"jf_x","itemId":"m1"}}"#.to_string(),
            r#"{"command":"media_transcode_stop","args":{"serverId":"jf_x","sessionId":"s1"}}"#.to_string(),
            r#"{"command":"media_progress_set","args":{"input":{"serverId":"jf_x","itemId":"m1","event":"progress","positionSec":1,"durationSec":10}}}"#.to_string(),
            r#"{"command":"media_continue_list","args":{}}"#.to_string(),
            r#"{"command":"media_playback_open","args":{"serverId":"jf_x","itemId":"m1"}}"#.to_string(),
            r#"{"command":"media_server_open","args":{"serverId":"jf_x"}}"#.to_string(),
        ];
        assert_eq!(calls.len(), 17);
        for subject in ["   ", crate::db::scoped::MAINTENANCE_SUBJECT] {
            for payload in &calls {
                let (status, value, _) = invoke(&server, subject, payload).await;
                assert_eq!(
                    status,
                    axum::http::StatusCode::UNAUTHORIZED,
                    "subject {subject:?} must be refused for {payload}: {value}"
                );
                assert_eq!(value["code"], serde_json::json!("UNAUTHORIZED"));
            }
        }
    }

    /// A tenant or user id smuggled into a nested input or beside the
    /// documented arguments is refused as a validation error before any
    /// handler logic runs. Identity comes only from the verified subject.
    #[tokio::test]
    async fn smuggled_tenant_fields_are_refused_as_validation() {
        let server = build_test_server("smuggled-fields", None);
        let calls = [
            r#"{"command":"media_server_add","args":{"input":{"baseUrl":"https://media.example.com","kind":"jellyfin","username":"alex","password":"pw","tenantId":999}}}"#,
            r#"{"command":"jellyfin_quick_connect_start","args":{"input":{"baseUrl":"https://media.example.com","allowPrivateNetwork":true,"tenantId":999}}}"#,
            r#"{"command":"media_server_browse","args":{"input":{"serverId":"jf_x","tenantId":999}}}"#,
            r#"{"command":"media_progress_set","args":{"input":{"serverId":"jf_x","itemId":"m1","event":"progress","positionSec":1,"durationSec":10,"tenantId":999}}}"#,
            r#"{"command":"media_continue_list","args":{"input":{"tenantId":999}}}"#,
            r#"{"command":"media_server_open","args":{"serverId":"jf_x","tenantId":999}}"#,
            r#"{"command":"media_server_list","args":{"tenantId":999}}"#,
            r#"{"command":"plex_pin_start","args":{"tenantId":999}}"#,
        ];
        for payload in calls {
            let (status, value, _) = invoke(&server, "alice", payload).await;
            assert_eq!(
                status,
                axum::http::StatusCode::BAD_REQUEST,
                "smuggled field must be refused for {payload}: {value}"
            );
            assert_eq!(value["code"], serde_json::json!("VALIDATION"));
        }
    }

    #[tokio::test]
    async fn jellyfin_add_test_browse_plan_progress_stop_and_remove() {
        let upstream = jellyfin_mock();
        let base = upstream
            .base_url()
            .as_str()
            .trim_end_matches('/')
            .to_string();
        let server = build_test_server("jellyfin-flow", None);

        let add_args = format!(
            r#"{{"input":{{"kind":"jellyfin","baseUrl":"{base}","username":"alex","password":"hunter2-secret","allowPrivateNetwork":true}}}}"#
        );
        let (status, summary, text) =
            invoke_cmd(&server, "alice", "media_server_add", &add_args).await;
        assert_eq!(
            status,
            axum::http::StatusCode::OK,
            "unexpected body: {summary}"
        );
        assert_eq!(summary["kind"], serde_json::json!("jellyfin"));
        assert_eq!(summary["tokenPresent"], serde_json::json!(true));
        assert_no_leak(&text, &[JELLYFIN_TOKEN, "hunter2-secret"]);
        let server_id = summary["id"].as_str().expect("server id").to_string();

        let (_status, list, _) = invoke_cmd(&server, "alice", "media_server_list", "{}").await;
        assert_eq!(list.as_array().expect("list").len(), 1);
        let (_status, bob_list, _) = invoke_cmd(&server, "bob", "media_server_list", "{}").await;
        assert_eq!(
            bob_list.as_array().expect("bob list").len(),
            0,
            "bob must not see alice's server"
        );

        let (status, health, text) = invoke_cmd(
            &server,
            "alice",
            "media_server_test",
            &format!(r#"{{"serverId":"{server_id}"}}"#),
        )
        .await;
        assert_eq!(
            status,
            axum::http::StatusCode::OK,
            "unexpected body: {health}"
        );
        assert_eq!(health["ok"], serde_json::json!(true));
        assert_eq!(health["userName"], serde_json::json!("alex"));
        assert_no_leak(&text, &[JELLYFIN_TOKEN]);

        let (status, page, text) = invoke_cmd(
            &server,
            "alice",
            "media_server_browse",
            &format!(r#"{{"input":{{"serverId":"{server_id}"}}}}"#),
        )
        .await;
        assert_eq!(
            status,
            axum::http::StatusCode::OK,
            "unexpected body: {page}"
        );
        assert_eq!(page["items"].as_array().expect("items").len(), 1);
        assert_no_leak(&text, &[JELLYFIN_TOKEN, &base]);

        // Browse the library once so the item metadata is cached, as the
        // product UI does before it plays an item.
        let (status, library, text) = invoke_cmd(
            &server,
            "alice",
            "media_server_browse",
            &format!(r#"{{"input":{{"serverId":"{server_id}","parentId":"view-movies"}}}}"#),
        )
        .await;
        assert_eq!(
            status,
            axum::http::StatusCode::OK,
            "unexpected body: {library}"
        );
        assert_eq!(library["items"].as_array().expect("library items").len(), 1);
        assert_eq!(library["items"][0]["itemId"], serde_json::json!("movie-1"));
        assert_no_leak(&text, &[JELLYFIN_TOKEN, &base]);

        let (status, plan, text) = invoke_cmd(
            &server,
            "alice",
            "media_playback_plan",
            &format!(r#"{{"serverId":"{server_id}","itemId":"movie-1"}}"#),
        )
        .await;
        assert_eq!(
            status,
            axum::http::StatusCode::OK,
            "unexpected body: {plan}"
        );
        let prefix = format!("/media/{server_id}/");
        let url = plan["url"].as_str().expect("plan url");
        assert!(
            url.starts_with(&prefix),
            "plan url must be same origin: {url}"
        );
        assert_eq!(plan["sourcePage"], serde_json::json!(""));
        assert_eq!(plan["headers"].as_array().expect("headers").len(), 0);
        for variant in plan["variants"].as_array().expect("variants") {
            assert!(variant["url"]
                .as_str()
                .expect("variant url")
                .starts_with(&prefix));
        }
        assert!(plan["poster"]
            .as_str()
            .expect("poster")
            .starts_with(&prefix));
        assert_no_leak(&text, &[JELLYFIN_TOKEN, &base, "api_key"]);

        let (status, progress, text) = invoke_cmd(
            &server,
            "alice",
            "media_progress_set",
            &format!(
                r#"{{"input":{{"serverId":"{server_id}","itemId":"movie-1","event":"progress","positionSec":120,"durationSec":7200}}}}"#
            ),
        )
        .await;
        assert_eq!(
            status,
            axum::http::StatusCode::OK,
            "unexpected body: {progress}"
        );
        assert_eq!(progress["reported"], serde_json::json!(true));
        assert_eq!(progress["positionSec"], serde_json::json!(120));
        assert_no_leak(&text, &[JELLYFIN_TOKEN]);

        // The saved position is the caller's own: a fresh plan resumes there.
        let (_status, plan, _) = invoke_cmd(
            &server,
            "alice",
            "media_playback_plan",
            &format!(r#"{{"serverId":"{server_id}","itemId":"movie-1"}}"#),
        )
        .await;
        assert_eq!(plan["resumePositionSec"], serde_json::json!(120));

        // The Continue watching companion sees the saved position for the
        // tenant that owns the server, and never for another tenant.
        let (status, entries, text) =
            invoke_cmd(&server, "alice", "media_continue_list", "{}").await;
        assert_eq!(
            status,
            axum::http::StatusCode::OK,
            "unexpected body: {entries}"
        );
        let entries = entries.as_array().expect("media continue entries");
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0]["id"],
            serde_json::json!(format!("jellyfin:{server_id}:movie-1"))
        );
        assert_eq!(entries[0]["serverId"], serde_json::json!(server_id));
        assert_eq!(entries[0]["serverKind"], serde_json::json!("jellyfin"));
        assert_eq!(entries[0]["item"]["itemId"], serde_json::json!("movie-1"));
        assert_eq!(entries[0]["positionSec"], serde_json::json!(120));
        assert_eq!(entries[0]["durationSec"], serde_json::json!(7200));
        assert_no_leak(&text, &[JELLYFIN_TOKEN, &base]);
        let (status, bob_entries, _) =
            invoke_cmd(&server, "bob", "media_continue_list", "{}").await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(
            bob_entries.as_array().expect("bob entries").len(),
            0,
            "bob must not see alice's saved media position"
        );

        let (status, _, _) = invoke_cmd(
            &server,
            "alice",
            "media_transcode_stop",
            &format!(r#"{{"serverId":"{server_id}","sessionId":"session-1"}}"#),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);

        let (status, _, text) = invoke_cmd(
            &server,
            "alice",
            "media_server_remove",
            &format!(r#"{{"serverId":"{server_id}"}}"#),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_no_leak(&text, &[JELLYFIN_TOKEN]);
        let (_status, list, _) = invoke_cmd(&server, "alice", "media_server_list", "{}").await;
        assert_eq!(list.as_array().expect("list").len(), 0);

        let (status, value, _) = invoke_cmd(
            &server,
            "alice",
            "media_server_test",
            &format!(r#"{{"serverId":"{server_id}"}}"#),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND);
        assert_eq!(value["code"], serde_json::json!("NOT_FOUND"));
    }

    #[tokio::test]
    async fn quick_connect_is_bound_to_the_starting_tenant_and_stores_scoped() {
        let upstream = jellyfin_qc_mock();
        let base = upstream
            .base_url()
            .as_str()
            .trim_end_matches('/')
            .to_string();
        let server = build_test_server("qc-flow", None);

        let (status, started, text) = invoke_cmd(
            &server,
            "alice",
            "jellyfin_quick_connect_start",
            &format!(r#"{{"input":{{"baseUrl":"{base}","allowPrivateNetwork":true}}}}"#),
        )
        .await;
        assert_eq!(
            status,
            axum::http::StatusCode::OK,
            "unexpected body: {started}"
        );
        assert_eq!(started["code"], serde_json::json!("ABC123"));
        assert_no_leak(&text, &["qc-secret-999"]);
        let handle = started["handle"].as_str().expect("handle").to_string();

        // Bob cannot poll or cancel Alice's pending request.
        let (status, value, _) = invoke_cmd(
            &server,
            "bob",
            "jellyfin_quick_connect_poll",
            &format!(r#"{{"handle":"{handle}"}}"#),
        )
        .await;
        assert_eq!(
            status,
            axum::http::StatusCode::NOT_FOUND,
            "unexpected body: {value}"
        );
        assert_eq!(value["code"], serde_json::json!("NOT_FOUND"));
        let (status, _, _) = invoke_cmd(
            &server,
            "bob",
            "jellyfin_quick_connect_cancel",
            &format!(r#"{{"handle":"{handle}"}}"#),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND);

        let (status, waiting, _) = invoke_cmd(
            &server,
            "alice",
            "jellyfin_quick_connect_poll",
            &format!(r#"{{"handle":"{handle}"}}"#),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(waiting["status"], serde_json::json!("waiting"));

        let (status, approved, text) = invoke_cmd(
            &server,
            "alice",
            "jellyfin_quick_connect_poll",
            &format!(r#"{{"handle":"{handle}"}}"#),
        )
        .await;
        assert_eq!(
            status,
            axum::http::StatusCode::OK,
            "unexpected body: {approved}"
        );
        assert_eq!(approved["status"], serde_json::json!("approved"));
        assert_no_leak(&text, &["jellyfin-qc-token-777", "qc-secret-999"]);
        let server_id = approved["server"]["id"]
            .as_str()
            .expect("server id")
            .to_string();

        let (_status, bob_list, _) = invoke_cmd(&server, "bob", "media_server_list", "{}").await;
        assert_eq!(bob_list.as_array().expect("bob list").len(), 0);
        let (_status, alice_list, _) =
            invoke_cmd(&server, "alice", "media_server_list", "{}").await;
        assert_eq!(alice_list.as_array().expect("alice list").len(), 1);

        // The handle is spent: a replay answers not found.
        let (status, _, _) = invoke_cmd(
            &server,
            "alice",
            "jellyfin_quick_connect_poll",
            &format!(r#"{{"handle":"{handle}"}}"#),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND);

        // Cancel drops a fresh pending request before approval.
        let (_status, started2, _) = invoke_cmd(
            &server,
            "alice",
            "jellyfin_quick_connect_start",
            &format!(r#"{{"input":{{"baseUrl":"{base}","allowPrivateNetwork":true}}}}"#),
        )
        .await;
        let handle2 = started2["handle"].as_str().expect("handle2").to_string();
        let (status, _, _) = invoke_cmd(
            &server,
            "alice",
            "jellyfin_quick_connect_cancel",
            &format!(r#"{{"handle":"{handle2}"}}"#),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let (status, _, _) = invoke_cmd(
            &server,
            "alice",
            "jellyfin_quick_connect_poll",
            &format!(r#"{{"handle":"{handle2}"}}"#),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND);
        let _ = server_id;
    }

    #[tokio::test]
    async fn plex_add_test_browse_plan_progress_stop_and_remove() {
        let upstream = plex_mock();
        let base = upstream
            .base_url()
            .as_str()
            .trim_end_matches('/')
            .to_string();
        let server = build_test_server("plex-flow", None);

        let (status, summary, text) = invoke_cmd(
            &server,
            "alice",
            "media_server_add",
            &format!(
                r#"{{"input":{{"kind":"plex","baseUrl":"{base}","token":"{PLEX_TOKEN}","allowPrivateNetwork":true}}}}"#
            ),
        )
        .await;
        assert_eq!(
            status,
            axum::http::StatusCode::OK,
            "unexpected body: {summary}"
        );
        assert_eq!(summary["kind"], serde_json::json!("plex"));
        assert_eq!(summary["movieLibraries"], serde_json::json!(1));
        assert_eq!(summary["showLibraries"], serde_json::json!(1));
        assert_no_leak(&text, &[PLEX_TOKEN]);
        let server_id = summary["id"].as_str().expect("server id").to_string();

        let (status, health, text) = invoke_cmd(
            &server,
            "alice",
            "media_server_test",
            &format!(r#"{{"serverId":"{server_id}"}}"#),
        )
        .await;
        assert_eq!(
            status,
            axum::http::StatusCode::OK,
            "unexpected body: {health}"
        );
        assert_eq!(health["movieLibraries"], serde_json::json!(1));
        assert_no_leak(&text, &[PLEX_TOKEN]);

        let (status, page, text) = invoke_cmd(
            &server,
            "alice",
            "media_server_browse",
            &format!(r#"{{"input":{{"serverId":"{server_id}"}}}}"#),
        )
        .await;
        assert_eq!(
            status,
            axum::http::StatusCode::OK,
            "unexpected body: {page}"
        );
        assert_eq!(page["items"].as_array().expect("items").len(), 2);
        assert_no_leak(&text, &[PLEX_TOKEN, &base]);

        let (status, plan, text) = invoke_cmd(
            &server,
            "alice",
            "media_playback_plan",
            &format!(r#"{{"serverId":"{server_id}","itemId":"1001"}}"#),
        )
        .await;
        assert_eq!(
            status,
            axum::http::StatusCode::OK,
            "unexpected body: {plan}"
        );
        let prefix = format!("/media/{server_id}/");
        let url = plan["url"].as_str().expect("plan url");
        assert!(
            url.starts_with(&prefix),
            "plan url must be same origin: {url}"
        );
        // The mp4 direct part is adapted from the desktop native decoder to
        // the web decoder on the same-origin proxy URL.
        let variant = &plan["variants"][0];
        assert_eq!(variant["decoder"], serde_json::json!("web"));
        assert_eq!(plan["sourcePage"], serde_json::json!(""));
        assert_no_leak(&text, &[PLEX_TOKEN, &base]);

        let (status, progress, text) = invoke_cmd(
            &server,
            "alice",
            "media_progress_set",
            &format!(
                r#"{{"input":{{"serverId":"{server_id}","itemId":"1001","event":"progress","positionSec":60,"durationSec":7200}}}}"#
            ),
        )
        .await;
        assert_eq!(
            status,
            axum::http::StatusCode::OK,
            "unexpected body: {progress}"
        );
        assert_eq!(progress["reported"], serde_json::json!(true));
        assert_no_leak(&text, &[PLEX_TOKEN]);

        let (status, _, _) = invoke_cmd(
            &server,
            "alice",
            "media_transcode_stop",
            &format!(
                r#"{{"serverId":"{server_id}","sessionId":"0123456789abcdef0123456789abcdef"}}"#
            ),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);

        let (status, _, _) = invoke_cmd(
            &server,
            "alice",
            "media_server_remove",
            &format!(r#"{{"serverId":"{server_id}"}}"#),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let (_status, list, _) = invoke_cmd(&server, "alice", "media_server_list", "{}").await;
        assert_eq!(list.as_array().expect("list").len(), 0);
    }

    #[tokio::test]
    async fn plex_pin_is_bound_to_the_starting_tenant_and_spent_once() {
        let plex_upstream = plex_mock();
        let plex_base = plex_upstream
            .base_url()
            .as_str()
            .trim_end_matches('/')
            .to_string();
        let auth_upstream = plex_auth_mock(plex_base);
        let server = build_test_server("plex-pin", Some(auth_upstream.base_url().clone()));

        let (status, pin, text) = invoke_cmd(&server, "alice", "plex_pin_start", "{}").await;
        assert_eq!(status, axum::http::StatusCode::OK, "unexpected body: {pin}");
        assert_eq!(pin["id"], serde_json::json!("4242"));
        assert_eq!(pin["code"], serde_json::json!("PINX42"));
        assert_no_leak(&text, &["plex-account-token-999", "plex-server-token-999"]);

        // Bob cannot spend Alice's PIN.
        let (status, value, _) = invoke_cmd(
            &server,
            "bob",
            "plex_pin_complete",
            r#"{"pinId":"4242","allowPrivateNetwork":true}"#,
        )
        .await;
        assert_ne!(
            status,
            axum::http::StatusCode::OK,
            "unexpected body: {value}"
        );
        assert_eq!(value["code"], serde_json::json!("MEDIA_SERVER_AUTH"));
        let (_status, bob_list, _) = invoke_cmd(&server, "bob", "media_server_list", "{}").await;
        assert_eq!(bob_list.as_array().expect("bob list").len(), 0);

        // Alice completes it; the server lands in her tenant only.
        let (status, summary, text) = invoke_cmd(
            &server,
            "alice",
            "plex_pin_complete",
            r#"{"pinId":"4242","allowPrivateNetwork":true}"#,
        )
        .await;
        assert_eq!(
            status,
            axum::http::StatusCode::OK,
            "unexpected body: {summary}"
        );
        assert_eq!(summary["kind"], serde_json::json!("plex"));
        assert_no_leak(&text, &["plex-account-token-999", "plex-server-token-999"]);
        let (_status, alice_list, _) =
            invoke_cmd(&server, "alice", "media_server_list", "{}").await;
        assert_eq!(alice_list.as_array().expect("alice list").len(), 1);

        // The spent PIN cannot complete again.
        let (status, value, _) = invoke_cmd(
            &server,
            "alice",
            "plex_pin_complete",
            r#"{"pinId":"4242","allowPrivateNetwork":true}"#,
        )
        .await;
        assert_ne!(
            status,
            axum::http::StatusCode::OK,
            "unexpected body: {value}"
        );
        assert_eq!(value["code"], serde_json::json!("MEDIA_SERVER_AUTH"));

        let (status, link, _) = invoke_cmd(&server, "alice", "plex_open_link", "{}").await;
        assert_eq!(
            status,
            axum::http::StatusCode::OK,
            "unexpected body: {link}"
        );
        assert_eq!(link["url"], serde_json::json!("https://plex.tv/link"));
        assert_eq!(link["displayHost"], serde_json::json!("plex.tv"));
    }

    #[tokio::test]
    async fn cross_tenant_server_ids_answer_not_found_for_every_server_command() {
        let upstream = jellyfin_mock();
        let base = upstream
            .base_url()
            .as_str()
            .trim_end_matches('/')
            .to_string();
        let server = build_test_server("cross-tenant", None);
        let alice_id = format!("jf_cross_{}", std::process::id());
        seed_server(
            &server,
            "alice",
            &alice_id,
            "jellyfin",
            &base,
            "user-1",
            JELLYFIN_TOKEN,
        );

        let bob_calls: Vec<String> = vec![
            format!(r#"{{"command":"media_server_test","args":{{"serverId":"{alice_id}"}}}}"#),
            format!(r#"{{"command":"media_server_remove","args":{{"serverId":"{alice_id}"}}}}"#),
            format!(
                r#"{{"command":"media_server_browse","args":{{"input":{{"serverId":"{alice_id}"}}}}}}"#
            ),
            format!(
                r#"{{"command":"media_playback_plan","args":{{"serverId":"{alice_id}","itemId":"movie-1"}}}}"#
            ),
            format!(
                r#"{{"command":"media_transcode_stop","args":{{"serverId":"{alice_id}","sessionId":"session-1"}}}}"#
            ),
            format!(
                r#"{{"command":"media_progress_set","args":{{"input":{{"serverId":"{alice_id}","itemId":"movie-1","event":"progress","positionSec":1,"durationSec":10}}}}}}"#
            ),
            format!(
                r#"{{"command":"media_playback_open","args":{{"serverId":"{alice_id}","itemId":"movie-1"}}}}"#
            ),
            format!(r#"{{"command":"media_server_open","args":{{"serverId":"{alice_id}"}}}}"#),
        ];
        for payload in &bob_calls {
            let (status, value, text) = invoke(&server, "bob", payload).await;
            assert_eq!(
                status,
                axum::http::StatusCode::NOT_FOUND,
                "cross-tenant must answer not found for {payload}: {value}"
            );
            assert_eq!(value["code"], serde_json::json!("NOT_FOUND"));
            assert_no_leak(&text, &[JELLYFIN_TOKEN]);
        }
        // Nothing reached the upstream and Alice's server is untouched.
        assert!(
            upstream.requests().is_empty(),
            "a cross-tenant command must never reach the upstream server"
        );
        let (_status, alice_list, _) =
            invoke_cmd(&server, "alice", "media_server_list", "{}").await;
        assert_eq!(alice_list.as_array().expect("alice list").len(), 1);

        // An unknown id answers the same not found for the owner.
        let unknown = format!("jf_unknown_{}", std::process::id());
        let (status, value, _) = invoke_cmd(
            &server,
            "alice",
            "media_server_test",
            &format!(r#"{{"serverId":"{unknown}"}}"#),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND);
        assert_eq!(value["code"], serde_json::json!("NOT_FOUND"));
    }

    #[tokio::test]
    async fn credentials_are_isolated_when_two_tenants_connect_the_same_server() {
        let upstream = jellyfin_mock();
        let base = upstream
            .base_url()
            .as_str()
            .trim_end_matches('/')
            .to_string();
        let server = build_test_server("credential-isolation", None);
        let alice_id = format!("jf_iso_alice_{}", std::process::id());
        let bob_id = format!("jf_iso_bob_{}", std::process::id());
        seed_server(
            &server,
            "alice",
            &alice_id,
            "jellyfin",
            &base,
            "user-1",
            "alice-token-111",
        );
        seed_server(
            &server,
            "bob",
            &bob_id,
            "jellyfin",
            &base,
            "user-1",
            "bob-token-222",
        );

        for (subject, id) in [("alice", &alice_id), ("bob", &bob_id)] {
            let (status, health, text) = invoke_cmd(
                &server,
                subject,
                "media_server_test",
                &format!(r#"{{"serverId":"{id}"}}"#),
            )
            .await;
            assert_eq!(
                status,
                axum::http::StatusCode::OK,
                "unexpected body: {health}"
            );
            assert_no_leak(&text, &["alice-token-111", "bob-token-222"]);
        }
        let me_tokens: Vec<String> = upstream
            .requests()
            .iter()
            .filter(|request| request.path == "/Users/Me")
            .filter_map(|request| request.jellyfin_token().map(str::to_string))
            .collect();
        assert_eq!(
            me_tokens,
            vec!["alice-token-111".to_string(), "bob-token-222".to_string()],
            "each tenant must present only its own stored token"
        );

        // Removing Alice's connection leaves Bob's credential and row intact.
        let (status, _, _) = invoke_cmd(
            &server,
            "alice",
            "media_server_remove",
            &format!(r#"{{"serverId":"{alice_id}"}}"#),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let (status, _, _) = invoke_cmd(
            &server,
            "bob",
            "media_server_test",
            &format!(r#"{{"serverId":"{bob_id}"}}"#),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let (_status, bob_list, _) = invoke_cmd(&server, "bob", "media_server_list", "{}").await;
        assert_eq!(bob_list.as_array().expect("bob list").len(), 1);
    }

    #[tokio::test]
    async fn open_commands_return_validated_token_free_urls() {
        let server = build_test_server("open-urls", None);
        let with_query = format!("jf_open_query_{}", std::process::id());
        seed_server(
            &server,
            "alice",
            &with_query,
            "jellyfin",
            "http://127.0.0.1:8096/?api_key=stored-secret-1#/details?id=x",
            "user-1",
            JELLYFIN_TOKEN,
        );
        let (status, opened, text) = invoke_cmd(
            &server,
            "alice",
            "media_server_open",
            &format!(r#"{{"serverId":"{with_query}"}}"#),
        )
        .await;
        assert_eq!(
            status,
            axum::http::StatusCode::OK,
            "unexpected body: {opened}"
        );
        assert_eq!(
            opened["url"],
            serde_json::json!("http://127.0.0.1:8096/web/")
        );
        assert_eq!(opened["displayHost"], serde_json::json!("127.0.0.1"));
        assert_no_leak(&text, &["stored-secret-1", JELLYFIN_TOKEN]);

        let userinfo = format!("jf_open_userinfo_{}", std::process::id());
        seed_server(
            &server,
            "alice",
            &userinfo,
            "jellyfin",
            "http://user:pass-secret@127.0.0.1:8096",
            "user-1",
            JELLYFIN_TOKEN,
        );
        let (status, value, text) = invoke_cmd(
            &server,
            "alice",
            "media_server_open",
            &format!(r#"{{"serverId":"{userinfo}"}}"#),
        )
        .await;
        assert_eq!(
            status,
            axum::http::StatusCode::BAD_REQUEST,
            "unexpected body: {value}"
        );
        assert_eq!(value["code"], serde_json::json!("MEDIA_SERVER_INVALID"));
        assert_no_leak(&text, &["pass-secret", JELLYFIN_TOKEN]);

        // The item open builds the Jellyfin web page URL and validates it.
        let (status, opened, text) = invoke_cmd(
            &server,
            "alice",
            "media_playback_open",
            &format!(r#"{{"serverId":"{with_query}","itemId":"movie-1"}}"#),
        )
        .await;
        assert_eq!(
            status,
            axum::http::StatusCode::OK,
            "unexpected body: {opened}"
        );
        assert_eq!(
            opened["url"],
            serde_json::json!("http://127.0.0.1:8096/web/#/details?id=movie-1")
        );
        assert_no_leak(&text, &[JELLYFIN_TOKEN, "stored-secret-1"]);

        // Plex item open keeps the machine id path and carries no token.
        let plex_id = format!("px_open_{}", std::process::id());
        seed_server(
            &server,
            "alice",
            &plex_id,
            "plex",
            "http://127.0.0.1:32400",
            "machine-1",
            PLEX_TOKEN,
        );
        let (status, opened, text) = invoke_cmd(
            &server,
            "alice",
            "media_playback_open",
            &format!(r#"{{"serverId":"{plex_id}","itemId":"1001"}}"#),
        )
        .await;
        assert_eq!(
            status,
            axum::http::StatusCode::OK,
            "unexpected body: {opened}"
        );
        let url = opened["url"].as_str().expect("url");
        assert!(
            url.starts_with("http://127.0.0.1:32400/web/index.html"),
            "unexpected url: {url}"
        );
        assert!(url.contains("machine-1"), "unexpected url: {url}");
        assert_no_leak(&text, &[PLEX_TOKEN]);
    }
}
