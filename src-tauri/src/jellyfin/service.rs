use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use url::Url;

use crate::db::media::{MediaPlaybackRecord, MediaServerRecord};
use crate::db::now_secs;
use crate::domain::{
    media_server_display_name, media_server_summary, new_media_server_id, JellyfinQuickConnectPoll,
    JellyfinQuickConnectStart, MediaItemDto, MediaItemPage, MediaServerBrowseInput,
    MediaServerSummary,
};
use crate::error::{AppError, AppResult};
use crate::jellyfin::client::{
    AuthSession, ClientIdentity, JellyfinClient, PlaybackInfo, PlaybackMediaSource, PlaybackReport,
    PlaybackReportEvent, PublicInfo, QuickConnectInitiate, QuickConnectStatus,
};
use crate::media_server_url::NormalizedServerUrl;
use crate::player::{
    pick_default_variant, PlaybackKind, PlaybackPlan, PlaybackSubtitle, PlaybackVariant,
};
use crate::proxy::random_hex;

pub const LIBRARY_PAGE_TTL_SECS: u64 = 30;
const TICKS_PER_SECOND: i64 = 10_000_000;
const DIRECT_CONTAINERS: &[&str] = &["mp4", "m4v", "webm"];
const DIRECT_VIDEO_CODECS: &[&str] = &["h264", "vp9"];
const DIRECT_AUDIO_CODECS: &[&str] = &["aac", "opus"];
/// The three fixed transcode qualities Marquee offers. Each row is height,
/// video bitrate and the stable suffix that makes one PlaySessionId per
/// quality. The server's own "Auto" transcode sits in front of them and keeps
/// the base session and the bitrate Jellyfin chose for this connection.
const TRANSCODE_VARIANTS: &[(i64, i64, &str)] = &[
    (1080, 8_000_000, "h1080"),
    (720, 4_000_000, "h720"),
    (480, 1_500_000, "h480"),
];

fn suffixed_session_id(base: &str, suffix: &str) -> String {
    let room = 128usize.saturating_sub(suffix.len() + 1);
    let trimmed = if base.len() > room {
        &base[..room]
    } else {
        base
    };
    format!("{trimmed}-{suffix}")
}

/// The PlaySessionIds one Jellyfin transcode plan can use. The three fixed
/// qualities come first, then the base id that the server's own Auto URL uses.
/// The suffix keeps each transcode separate so stopping one quality cannot end
/// another. The room check keeps every id inside the proxy and command limit.
pub fn jellyfin_transcode_session_ids(base: &str) -> Vec<String> {
    let mut ids: Vec<String> = TRANSCODE_VARIANTS
        .iter()
        .map(|(_, _, suffix)| suffixed_session_id(base, suffix))
        .collect();
    ids.push(base.to_string());
    ids
}
const IMAGE_SUBTITLE_CODECS: &[&str] = &[
    "pgssub",
    "dvdsub",
    "dvd_subtitle",
    "hdmv_pgs_subtitle",
    "dvb_subtitle",
    "xsub",
];

pub(crate) const QUICK_CONNECT_TTL: Duration = Duration::from_secs(180);

struct PendingQuickConnect {
    /// The tenant that started this request on the web surface. The desktop
    /// build has one user and passes an empty owner; poll and cancel refuse a
    /// different owner as not found, so a handle cannot be spent by another
    /// tenant in the self-hosted server.
    owner: String,
    base_url: String,
    url: Url,
    identity: ClientIdentity,
    secret: String,
    server_name: String,
    version: String,
    expires_at: Instant,
}

impl Clone for PendingQuickConnect {
    fn clone(&self) -> Self {
        Self {
            owner: self.owner.clone(),
            base_url: self.base_url.clone(),
            url: self.url.clone(),
            identity: self.identity.clone(),
            secret: self.secret.clone(),
            server_name: self.server_name.clone(),
            version: self.version.clone(),
            expires_at: self.expires_at,
        }
    }
}

impl fmt::Debug for PendingQuickConnect {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PendingQuickConnect")
            .field("base_url", &self.base_url)
            .field("server_name", &self.server_name)
            .field("version", &self.version)
            .field("secret", &"[redacted]")
            .finish()
    }
}

fn quick_connect_handle_error() -> AppError {
    AppError::not_found("That Quick Connect request is no longer available. Start again.")
}

fn valid_quick_connect_handle(handle: &str) -> bool {
    handle.len() == 32 && handle.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The one place an authenticated Jellyfin session becomes stored state. Both
/// password sign-in and Quick Connect approval call it, so the token path, the
/// duplicate rule and the rollback cannot drift apart.
pub trait JellyfinSessionStore: Send + Sync + 'static {
    fn find_server(&self, base_url: &str, user_id: &str) -> AppResult<Option<MediaServerRecord>>;
    fn write_token(&self, server_id: &str, token: &str) -> AppResult<()>;
    fn delete_token(&self, server_id: &str) -> AppResult<()>;
    fn insert_server(&self, record: &MediaServerRecord) -> AppResult<()>;
}

pub struct JellyfinSignInContext<'a> {
    pub base_url: &'a str,
    pub server_name: &'a str,
    pub version: &'a str,
    pub requested_name: Option<&'a str>,
}

pub fn complete_jellyfin_sign_in(
    store: &dyn JellyfinSessionStore,
    session: AuthSession,
    context: JellyfinSignInContext<'_>,
) -> AppResult<MediaServerSummary> {
    let token = session.token().to_string();
    let user_id = session.user_id;
    let user_name = session.user_name;
    // This sign-in already revoked the stored token, so the connection has to
    // take the new one.
    if let Some(existing) = store.find_server(context.base_url, &user_id)? {
        store.write_token(&existing.id, &token)?;
        return Ok(media_server_summary(&existing, true));
    }

    let server_id = new_media_server_id("jellyfin", context.base_url, &user_id);
    let now = now_secs();
    let record = MediaServerRecord {
        id: server_id.clone(),
        kind: "jellyfin".to_string(),
        name: media_server_display_name(context.requested_name, context.server_name, "Jellyfin"),
        base_url: context.base_url.to_string(),
        user_id,
        user_name: Some(user_name),
        server_version: Some(context.version.to_string()).filter(|value| !value.is_empty()),
        movie_libraries: None,
        show_libraries: None,
        created_at: now,
        last_seen_at: Some(now),
    };

    store.write_token(&server_id, &token)?;
    if let Err(error) = store.insert_server(&record) {
        let _ = store.delete_token(&server_id);
        return Err(error);
    }
    Ok(media_server_summary(&record, true))
}

#[derive(Debug, Clone)]
pub struct HealthSnapshot {
    pub server_name: String,
    pub version: String,
    pub user_name: String,
    pub checked_at: i64,
}

struct CacheEntry {
    inserted: Instant,
    page: MediaItemPage,
}

pub struct JellyfinService {
    cache: Mutex<HashMap<String, CacheEntry>>,
    pending_quick_connect: Mutex<HashMap<String, PendingQuickConnect>>,
}

impl Default for JellyfinService {
    fn default() -> Self {
        Self::new()
    }
}

impl JellyfinService {
    pub fn new() -> Self {
        Self {
            cache: Mutex::new(HashMap::new()),
            pending_quick_connect: Mutex::new(HashMap::new()),
        }
    }

    pub fn invalidate(&self, server_id: &str) {
        if let Ok(mut cache) = self.cache.lock() {
            cache.retain(|key, _| !key.starts_with(&format!("{server_id}|")));
        }
    }

    /// Keep one pending request per server URL. A new start replaces the old
    /// record, and expired records are dropped before a new one is inserted.
    pub fn start_quick_connect(
        &self,
        owner: &str,
        normalized: &NormalizedServerUrl,
        public: &PublicInfo,
        identity: &ClientIdentity,
        initiate: QuickConnectInitiate,
    ) -> AppResult<JellyfinQuickConnectStart> {
        let code = initiate.code().trim();
        if code.is_empty()
            || code.len() > 16
            || !code
                .chars()
                .all(|character| character.is_ascii_alphanumeric())
        {
            return Err(AppError::media_server_invalid(
                "Jellyfin returned an invalid Quick Connect code.",
            ));
        }
        let mut pending = self
            .pending_quick_connect
            .lock()
            .map_err(|_| AppError::internal("The Quick Connect store is unavailable."))?;
        let now = Instant::now();
        pending.retain(|_, entry| {
            now < entry.expires_at
                && !(entry.owner == owner && entry.base_url == normalized.display)
        });
        let handle = loop {
            let candidate = random_hex(16)?;
            if !pending.contains_key(&candidate) {
                break candidate;
            }
        };
        pending.insert(
            handle.clone(),
            PendingQuickConnect {
                owner: owner.to_string(),
                base_url: normalized.display.clone(),
                url: normalized.url.clone(),
                identity: identity.clone(),
                secret: initiate.secret().to_string(),
                server_name: public.server_name.clone(),
                version: public.version.clone(),
                expires_at: now + QUICK_CONNECT_TTL,
            },
        );
        Ok(JellyfinQuickConnectStart {
            handle,
            code: code.to_string(),
            approve_url: format!("{}/web/#/quickconnect", normalized.display),
            server_name: public.server_name.clone(),
            version: public.version.clone(),
        })
    }

    /// One fast poll. The record stays while the server answers waiting, and is
    /// removed on approval, expiry or cancel before any token is written.
    pub async fn poll_quick_connect(
        &self,
        owner: &str,
        handle: &str,
        store: Arc<dyn JellyfinSessionStore>,
    ) -> AppResult<JellyfinQuickConnectPoll> {
        if !valid_quick_connect_handle(handle) {
            return Err(quick_connect_handle_error());
        }
        let pending = {
            let mut pending = self
                .pending_quick_connect
                .lock()
                .map_err(|_| AppError::internal("The Quick Connect store is unavailable."))?;
            let Some(entry) = pending.get(handle).filter(|entry| entry.owner == owner) else {
                return Err(quick_connect_handle_error());
            };
            if Instant::now() >= entry.expires_at {
                pending.remove(handle);
                return Ok(JellyfinQuickConnectPoll::Expired);
            }
            entry.clone()
        };

        let client = JellyfinClient::new(pending.url.clone(), &pending.identity)?;
        let status = client.quick_connect_connect(&pending.secret).await?;
        match status {
            QuickConnectStatus::Waiting => Ok(JellyfinQuickConnectPoll::Waiting),
            QuickConnectStatus::Approved(session) => {
                // The record must still be ours after the network call. Cancel,
                // expiry and a replacement start all remove it first.
                {
                    let mut current = self.pending_quick_connect.lock().map_err(|_| {
                        AppError::internal("The Quick Connect store is unavailable.")
                    })?;
                    let still_current = current.get(handle).is_some_and(|entry| {
                        entry.owner == owner && entry.expires_at == pending.expires_at
                    });
                    if !still_current {
                        return Err(quick_connect_handle_error());
                    }
                    current.remove(handle);
                }
                let base_url = pending.base_url.clone();
                let server_name = pending.server_name.clone();
                let stored_version = pending.version.clone();
                let summary = tokio::task::spawn_blocking(move || {
                    complete_jellyfin_sign_in(
                        store.as_ref(),
                        session,
                        JellyfinSignInContext {
                            base_url: &base_url,
                            server_name: &server_name,
                            version: &stored_version,
                            requested_name: None,
                        },
                    )
                })
                .await
                .map_err(|_| {
                    AppError::internal("The Jellyfin sign-in worker stopped unexpectedly.")
                })??;
                Ok(JellyfinQuickConnectPoll::Approved {
                    server: Box::new(summary),
                })
            }
        }
    }

    pub async fn cancel_quick_connect(&self, owner: &str, handle: &str) -> AppResult<()> {
        if !valid_quick_connect_handle(handle) {
            return Err(quick_connect_handle_error());
        }
        let pending = {
            let mut pending = self
                .pending_quick_connect
                .lock()
                .map_err(|_| AppError::internal("The Quick Connect store is unavailable."))?;
            match pending.get(handle) {
                Some(entry) if entry.owner == owner => pending
                    .remove(handle)
                    .ok_or_else(quick_connect_handle_error)?,
                _ => return Err(quick_connect_handle_error()),
            }
        };
        let client = JellyfinClient::new(pending.url, &pending.identity)?;
        let _ = client.quick_connect_cancel(&pending.secret).await;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn expire_quick_connect(&self, handle: &str) {
        if let Ok(mut pending) = self.pending_quick_connect.lock() {
            if let Some(entry) = pending.get_mut(handle) {
                entry.expires_at = Instant::now() - Duration::from_secs(1);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn pending_quick_connect_count(&self) -> usize {
        self.pending_quick_connect
            .lock()
            .map(|pending| pending.len())
            .unwrap_or(0)
    }

    pub async fn test_connection(
        &self,
        server: &MediaServerRecord,
        token: &str,
        identity: &ClientIdentity,
    ) -> AppResult<HealthSnapshot> {
        let base_url = Url::parse(&server.base_url).map_err(|_| {
            AppError::media_server_invalid("The stored Jellyfin address is invalid.")
        })?;
        let client = JellyfinClient::new(base_url, identity)?.for_server(&server.id);
        let public = client.public_info().await?;
        let me = client.me(token).await?;
        if !server.user_id.is_empty() && me.user_id != server.user_id {
            return Err(AppError::media_server_auth(
                "The stored Jellyfin token belongs to another account. Connect the server again.",
            ));
        }
        Ok(HealthSnapshot {
            server_name: public.server_name,
            version: public.version,
            user_name: me.user_name,
            checked_at: now_secs(),
        })
    }

    pub async fn browse(
        &self,
        server: &MediaServerRecord,
        token: &str,
        input: &MediaServerBrowseInput,
        identity: &ClientIdentity,
    ) -> AppResult<MediaItemPage> {
        let page = input.page.unwrap_or(1).clamp(1, 500);
        let per_page = input.per_page.unwrap_or(40).clamp(1, 100);
        let parent_id = input
            .parent_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| crate::domain::parse_media_item_id(&server.id, value).to_string());
        let query = input
            .query
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        if let Some(query) = query.as_deref() {
            if query.len() > 200 {
                return Err(AppError::media_server_invalid(
                    "Jellyfin searches are limited to 200 characters.",
                ));
            }
        }

        let key = format!(
            "{}|{}|{}|{}|{}",
            server.id,
            parent_id.as_deref().unwrap_or_default(),
            query.as_deref().unwrap_or_default(),
            page,
            per_page
        );
        if let Some(cached) = self.cached(&key) {
            return Ok(cached);
        }

        let base_url = Url::parse(&server.base_url).map_err(|_| {
            AppError::media_server_invalid("The stored Jellyfin address is invalid.")
        })?;
        let client = JellyfinClient::new(base_url, identity)?.for_server(&server.id);
        let start = (page - 1) * per_page;

        let (parent, items, total) = match parent_id.as_deref() {
            Some(item_id) => {
                let parent = client.item(token, &server.user_id, item_id).await?;
                let items = if matches!(
                    parent.kind.as_str(),
                    "view" | "folder" | "series" | "season"
                ) {
                    client
                        .children(
                            token,
                            &server.user_id,
                            &parent,
                            query.as_deref(),
                            start,
                            per_page,
                        )
                        .await?
                } else {
                    crate::jellyfin::client::RawItemPage {
                        items: Vec::new(),
                        total: 0,
                    }
                };
                (Some(parent), items.items, items.total)
            }
            None => match query.as_deref() {
                Some(term) => {
                    let found = client
                        .search(token, &server.user_id, term, start, per_page)
                        .await?;
                    (None, found.items, found.total)
                }
                None => {
                    let views = client.views(token, &server.user_id).await?;
                    (None, views, 0)
                }
            },
        };

        let total = if total == 0 && parent_id.is_none() && query.is_none() {
            items.len() as i64
        } else {
            total
        };
        let result = MediaItemPage {
            server_id: server.id.clone(),
            parent_id,
            parent,
            items,
            page,
            has_next: start + per_page < total,
            total,
            source: "Jellyfin".to_string(),
            stale: false,
            fetched_at: now_secs(),
        };
        self.store(key, result.clone());
        Ok(result)
    }

    /// Resolve a browser-compatible direct-play source for one Jellyfin item.
    /// The returned URL points at the loopback proxy, never at the server and
    /// never carries the access token.
    #[allow(clippy::too_many_arguments)]
    pub async fn playback_plan(
        &self,
        server: &MediaServerRecord,
        token: &str,
        item_id: &str,
        proxy_base: &str,
        local_playback: Option<&MediaPlaybackRecord>,
        default_quality: &str,
        identity: &ClientIdentity,
    ) -> AppResult<PlaybackPlan> {
        let base_url = Url::parse(&server.base_url).map_err(|_| {
            AppError::media_server_invalid("The stored Jellyfin address is invalid.")
        })?;
        let client = JellyfinClient::new(base_url.clone(), identity)?.for_server(&server.id);
        let item_id = crate::domain::parse_media_item_id(&server.id, item_id).to_string();
        let (item, server_resume) = client
            .item_with_resume(token, &server.user_id, &item_id)
            .await?;
        let info = client
            .playback_info(token, &server.user_id, &item.item_id)
            .await?;
        let web_url = jellyfin_web_url(&server.base_url, &item.item_id)?;

        let direct = direct_sources(&info);
        if direct.is_empty() {
            return self
                .transcode_plan(
                    &client,
                    &base_url,
                    server,
                    token,
                    &item,
                    &info,
                    proxy_base,
                    local_playback,
                    server_resume,
                    &web_url,
                )
                .await;
        }
        let mut variants = Vec::new();
        let mut seen = HashSet::new();
        for (source, container) in &direct {
            let source_id = source
                .id
                .as_deref()
                .filter(|value| safe_segment(value))
                .unwrap_or_default();
            if source_id.is_empty() || !seen.insert(source_id.to_string()) {
                continue;
            }
            let height = source_height(source);
            let bitrate = source_bitrate(source);
            variants.push(PlaybackVariant {
                id: source_id.to_string(),
                label: variant_label(height, bitrate),
                url: format!(
                    "{proxy_base}/Videos/{}/stream.{container}?static=true&mediaSourceId={source_id}",
                    item.item_id
                ),
                kind: if container == "webm" {
                    PlaybackKind::Webm
                } else {
                    PlaybackKind::Mp4
                },
                decoder: crate::player::PlaybackDecoder::Web,
                format: None,
                native_session_id: None,
                height,
                bitrate,
            });
        }

        if variants.is_empty() {
            return Err(AppError::media_playback_failed(
                "Jellyfin did not return a usable media source id.",
            ));
        }

        let default_variant_id = pick_default_variant(&variants, default_quality)
            .map(|variant| variant.id.clone())
            .unwrap_or_else(|| variants[0].id.clone());
        let default_variant = variants
            .iter()
            .find(|variant| variant.id == default_variant_id)
            .unwrap_or(&variants[0]);
        let default_source = direct
            .iter()
            .find(|(source, _)| source.id.as_deref() == Some(default_variant_id.as_str()))
            .map(|(source, _)| *source);
        let source_id = default_variant_id.as_str();
        let duration_sec = default_source
            .and_then(|source| source.run_time_ticks)
            .filter(|ticks| *ticks > 0)
            .map(|ticks| ticks / TICKS_PER_SECOND)
            .or(item.runtime_sec)
            .unwrap_or(0);
        let poster = item
            .poster_url
            .as_deref()
            .and_then(|direct| proxy_media_url(proxy_base, &base_url, direct))
            .unwrap_or_default();
        let subtitles = default_source
            .map(|source| {
                subtitle_tracks(proxy_base, &item.item_id, source_id, &source.media_streams)
            })
            .unwrap_or_default();
        let play_session_id = match info
            .play_session_id
            .filter(|value| value.len() <= 128 && safe_session_id(value))
        {
            Some(value) => value,
            None => random_hex(16)?,
        };
        let local_completed = local_playback.is_some_and(|record| record.played);
        let local_resume = local_playback
            .filter(|record| !record.played && record.position_sec > 0)
            .map(|record| record.position_sec);
        let resume_position_sec = if local_completed {
            None
        } else {
            local_resume
                .or(server_resume)
                .filter(|position| *position > 4)
                .filter(|position| {
                    duration_sec <= 0 || (*position as f64) < (duration_sec as f64) * 0.95
                })
        };

        let media_source_id = Some(source_id.to_string());
        Ok(PlaybackPlan {
            title_id: item.id,
            title: item.title,
            year: item.year.unwrap_or(0),
            url: default_variant.url.clone(),
            kind: default_variant.kind,
            variants,
            default_variant_id,
            duration_sec,
            poster,
            subtitles,
            headers: Vec::new(),
            license_label: format!("{} · Direct play", server.name),
            license_url: String::new(),
            source_page: web_url,
            source_name: "Jellyfin".to_string(),
            play_session_id: Some(play_session_id),
            media_source_id,
            item_id: Some(item.item_id),
            server_id: Some(server.id.clone()),
            resume_position_sec,
        })
    }

    /// Build an HLS transcode plan for an item outside the direct-play matrix.
    /// Rust starts the transcode on the stored server and only hands the player
    /// a loopback proxy URL. A start that fails keeps the honest Jellyfin
    /// fallback with a token-free web link.
    #[allow(clippy::too_many_arguments)]
    async fn transcode_plan(
        &self,
        client: &JellyfinClient,
        base: &Url,
        server: &MediaServerRecord,
        token: &str,
        item: &MediaItemDto,
        info: &PlaybackInfo,
        proxy_base: &str,
        local_playback: Option<&MediaPlaybackRecord>,
        server_resume: Option<i64>,
        web_url: &str,
    ) -> AppResult<PlaybackPlan> {
        let source = info.media_sources.first();
        let source_id = source
            .and_then(|source| source.id.as_deref())
            .filter(|value| safe_segment(value))
            .unwrap_or_default()
            .to_string();
        let duration_sec = source
            .and_then(|source| source.run_time_ticks)
            .filter(|ticks| *ticks > 0)
            .map(|ticks| ticks / TICKS_PER_SECOND)
            .or(item.runtime_sec)
            .unwrap_or(0);
        let local_completed = local_playback.is_some_and(|record| record.played);
        let local_resume = local_playback
            .filter(|record| !record.played && record.position_sec > 0)
            .map(|record| record.position_sec);
        let resume_position_sec = if local_completed {
            None
        } else {
            local_resume
                .or(server_resume)
                .filter(|position| *position > 4)
                .filter(|position| {
                    duration_sec <= 0 || (*position as f64) < (duration_sec as f64) * 0.95
                })
        };
        let start_time_ticks = resume_position_sec
            .unwrap_or(0)
            .saturating_mul(TICKS_PER_SECOND);
        let reasons = source
            .map(transcode_reasons)
            .unwrap_or_else(|| "ContainerNotSupported".to_string());
        let fallback = || {
            AppError::jellyfin_transcode_required(
                format!(
                    "Jellyfin could not start a transcode for {}. Open it in Jellyfin instead.",
                    item.title
                ),
                web_url,
            )
        };
        let reply = client
            .transcode_playback_info(
                token,
                &server.user_id,
                &item.item_id,
                &source_id,
                start_time_ticks,
            )
            .await
            .map_err(|error| {
                tracing::warn!(
                    code = error.code.as_str(),
                    "Jellyfin transcode info failed; keeping the web fallback"
                );
                fallback()
            })?;
        // A user policy without transcoding permission still answers 200, but
        // the source has no TranscodingUrl. That is a failed start, not an
        // unsupported file, so it gets the same honest panel as any refusal.
        let returned_url = reply.transcoding_url.clone().filter(|value| {
            !value.trim().is_empty() && reply.supports_transcoding && value.len() <= 4096
        });
        let Some(returned_url) = returned_url else {
            return Err(fallback());
        };
        let base_session_id = match reply
            .play_session_id
            .filter(|value| value.len() <= 128 && safe_session_id(value))
        {
            Some(value) => value,
            None => random_hex(16)?,
        };
        let variant_base = if source_id.is_empty() {
            "transcode".to_string()
        } else {
            source_id.clone()
        };
        // Auto keeps the URL Jellyfin built for this connection: its own
        // MaxHeight, VideoBitrate, PlaySessionId and any server-side remote
        // limit. Overwriting those values could push a healthy stream past the
        // bandwidth or CPU the server had picked for it.
        let auto_url = proxy_transcode_url(
            base,
            proxy_base,
            client.device_id(),
            &returned_url,
            &item.item_id,
            &source_id,
            &base_session_id,
            &reasons,
            None,
            None,
        )
        .map_err(|_| fallback())?;
        let mut variants = Vec::with_capacity(TRANSCODE_VARIANTS.len() + 1);
        variants.push(PlaybackVariant {
            id: format!("{variant_base}-auto"),
            label: "Auto".to_string(),
            url: auto_url,
            kind: PlaybackKind::Hls,
            decoder: crate::player::PlaybackDecoder::Web,
            format: None,
            native_session_id: None,
            height: None,
            bitrate: None,
        });
        for (height, bitrate, suffix) in TRANSCODE_VARIANTS.iter() {
            let session_id = suffixed_session_id(&base_session_id, suffix);
            let url = proxy_transcode_url(
                base,
                proxy_base,
                client.device_id(),
                &returned_url,
                &item.item_id,
                &source_id,
                &session_id,
                &reasons,
                Some(*height),
                Some(*bitrate),
            )
            .map_err(|_| fallback())?;
            variants.push(PlaybackVariant {
                id: format!("{variant_base}-{suffix}"),
                label: variant_label(Some(*height), Some(*bitrate)),
                url,
                kind: PlaybackKind::Hls,
                decoder: crate::player::PlaybackDecoder::Web,
                format: None,
                native_session_id: None,
                height: Some(*height),
                bitrate: Some(*bitrate),
            });
        }
        // Auto is the default: Jellyfin knows the server policy and the
        // connection better than a fixed number in the app.
        let default_variant = &variants[0];
        let url = default_variant.url.clone();
        let default_variant_id = default_variant.id.clone();
        let poster = item
            .poster_url
            .as_deref()
            .and_then(|direct| proxy_media_url(proxy_base, base, direct))
            .unwrap_or_default();
        let subtitles = source
            .map(|source| {
                subtitle_tracks(proxy_base, &item.item_id, &source_id, &source.media_streams)
            })
            .unwrap_or_default();
        let episode_label = if item.kind == "episode" {
            match (item.season, item.episode) {
                (Some(season), Some(episode)) => Some(format!(
                    "{} · S{season} E{episode} · Jellyfin transcode · {}",
                    item.title, server.name
                )),
                _ => None,
            }
        } else {
            None
        };
        Ok(PlaybackPlan {
            title_id: item.id.clone(),
            title: item.title.clone(),
            year: item.year.unwrap_or(0),
            url,
            kind: PlaybackKind::Hls,
            variants,
            default_variant_id,
            duration_sec,
            poster,
            subtitles,
            headers: Vec::new(),
            license_label: episode_label
                .unwrap_or_else(|| format!("{} · Jellyfin transcode", server.name)),
            license_url: String::new(),
            source_page: web_url.to_string(),
            source_name: "Jellyfin".to_string(),
            play_session_id: Some(base_session_id),
            media_source_id: Some(source_id.clone()).filter(|value| !value.is_empty()),
            item_id: Some(item.item_id.clone()),
            server_id: Some(server.id.clone()),
            resume_position_sec,
        })
    }

    pub async fn report_progress(
        &self,
        server: &MediaServerRecord,
        token: &str,
        event: PlaybackReportEvent,
        report: &PlaybackReport<'_>,
        transcode: bool,
        identity: &ClientIdentity,
    ) -> AppResult<()> {
        let base_url = Url::parse(&server.base_url).map_err(|_| {
            AppError::media_server_invalid("The stored Jellyfin address is invalid.")
        })?;
        let client = JellyfinClient::new(base_url, identity)?.for_server(&server.id);
        let report = PlaybackReport {
            transcode,
            ..report.clone()
        };
        client.report_playback(token, event, &report).await
    }

    fn cached(&self, key: &str) -> Option<MediaItemPage> {
        let cache = self.cache.lock().ok()?;
        let entry = cache.get(key)?;
        if entry.inserted.elapsed() > Duration::from_secs(LIBRARY_PAGE_TTL_SECS) {
            return None;
        }
        let mut page = entry.page.clone();
        page.stale = false;
        Some(page)
    }

    fn store(&self, key: String, page: MediaItemPage) {
        if let Ok(mut cache) = self.cache.lock() {
            cache.insert(
                key,
                CacheEntry {
                    inserted: Instant::now(),
                    page,
                },
            );
            if cache.len() > 64 {
                let now = Instant::now();
                cache.retain(|_, entry| {
                    now.duration_since(entry.inserted) <= Duration::from_secs(LIBRARY_PAGE_TTL_SECS)
                });
            }
        }
    }
}

/// Query names that carry a media-server token. Jellyfin writes `ApiKey` into
/// `TranscodingUrl`, so it is removed before the URL reaches the player. The
/// proxy adds the real token back in `Authorization` on the upstream request.
const TRANSCODE_TOKEN_QUERY_NAMES: &[&str] = &[
    "api_key",
    "apikey",
    "x-emby-token",
    "x-plex-token",
    "token",
    "access_token",
];

fn upsert_query(pairs: &mut Vec<(String, String)>, name: &str, value: &str) {
    if let Some((_, found)) = pairs.iter_mut().find(|(key, _)| key == name) {
        *found = value.to_string();
    } else {
        pairs.push((name.to_string(), value.to_string()));
    }
}

/// Turn the `TranscodingUrl` Jellyfin built into one loopback proxy URL. Only
/// its path and query are used. A foreign host, a different item or a non HLS
/// path is refused. The query keeps the server's settings, drops every token
/// name, pins the ids and codecs the proxy checks, and removes `StartTimeTicks`
/// because Jellyfin 10.11.11 copies it onto segment requests and then rejects
/// them. A fixed quality also replaces `MaxHeight` and `VideoBitrate`; Auto
/// passes none and keeps the values the server chose.
#[allow(clippy::too_many_arguments)]
fn proxy_transcode_url(
    base: &Url,
    proxy_base: &str,
    device_id: &str,
    returned: &str,
    item_id: &str,
    source_id: &str,
    play_session_id: &str,
    reasons: &str,
    max_height: Option<i64>,
    video_bitrate: Option<i64>,
) -> AppResult<String> {
    let absolute = Url::parse(returned)
        .or_else(|_| base.join(returned))
        .map_err(|_| {
            AppError::media_playback_failed("Jellyfin returned an invalid transcode URL.")
        })?;
    if absolute.scheme() != base.scheme()
        || absolute.host_str() != base.host_str()
        || absolute.port_or_known_default() != base.port_or_known_default()
        || absolute.fragment().is_some()
    {
        return Err(AppError::media_playback_failed(
            "Jellyfin returned a transcode URL outside the stored server.",
        ));
    }
    let path = absolute.path().trim_start_matches('/');
    let prefix = base.path().trim_matches('/');
    let relative = if prefix.is_empty() {
        path.to_string()
    } else {
        path.strip_prefix(&format!("{prefix}/"))
            .unwrap_or(path)
            .to_string()
    };
    // Jellyfin item ids come back without dashes, while the transcode URL
    // spells the same GUID with them. Compare the canonical forms.
    let canonical = |value: &str| value.replace('-', "").to_ascii_lowercase();
    let expected = format!("Videos/{item_id}/master.m3u8");
    if canonical(&relative) != canonical(&expected) {
        return Err(AppError::media_playback_failed(
            "Jellyfin returned a transcode URL for another item.",
        ));
    }
    let relative = expected;
    let mut pairs: Vec<(String, String)> =
        url::form_urlencoded::parse(absolute.query().unwrap_or_default().as_bytes())
            .filter(|(name, _)| {
                !TRANSCODE_TOKEN_QUERY_NAMES.contains(&name.to_ascii_lowercase().as_str())
            })
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect();
    upsert_query(&mut pairs, "MediaSourceId", source_id);
    upsert_query(&mut pairs, "DeviceId", device_id);
    upsert_query(&mut pairs, "PlaySessionId", play_session_id);
    upsert_query(&mut pairs, "Container", "ts");
    upsert_query(&mut pairs, "VideoCodec", "h264");
    upsert_query(&mut pairs, "AudioCodec", "aac");
    // Auto leaves the server's own height and bitrate in place. A fixed
    // quality replaces them with the menu's choice.
    if let Some(max_height) = max_height {
        upsert_query(&mut pairs, "MaxHeight", &max_height.to_string());
    }
    if let Some(video_bitrate) = video_bitrate {
        upsert_query(&mut pairs, "VideoBitrate", &video_bitrate.to_string());
    }
    upsert_query(&mut pairs, "TranscodeReasons", reasons);
    // Jellyfin 10.11.11 copies the master query onto every child and segment
    // URL, and its segment endpoint answers 400 when StartTimeTicks is nonzero.
    // The player seeks after metadata instead, so the server restarts ffmpeg at
    // the requested segment's runtime ticks.
    pairs.retain(|(name, _)| !name.eq_ignore_ascii_case("StartTimeTicks"));
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (name, value) in &pairs {
        serializer.append_pair(name, value);
    }
    Ok(format!("{proxy_base}/{relative}?{}", serializer.finish()))
}

/// Jellyfin names the reason it is asked to transcode. The values mirror the
/// direct-play matrix, so a rejected container, video codec or audio codec is
/// named without guessing at server internals.
fn transcode_reasons(source: &PlaybackMediaSource) -> String {
    let mut reasons = Vec::new();
    if normalized_container(source.container.as_deref().unwrap_or_default()).is_none() {
        reasons.push("ContainerNotSupported");
    }
    if stream_codec(source, "Video")
        .is_none_or(|codec| !DIRECT_VIDEO_CODECS.contains(&codec.as_str()))
    {
        reasons.push("VideoCodecNotSupported");
    }
    if let Some(audio) = stream_codec(source, "Audio") {
        if !DIRECT_AUDIO_CODECS.contains(&audio.as_str()) {
            reasons.push("AudioCodecNotSupported");
        }
    }
    if reasons.is_empty() {
        reasons.push("ContainerNotSupported");
    }
    reasons.join(",")
}

fn direct_sources(info: &PlaybackInfo) -> Vec<(&PlaybackMediaSource, String)> {
    info.media_sources
        .iter()
        .filter_map(|source| direct_container(source).map(|container| (source, container)))
        .collect()
}

fn direct_container(source: &PlaybackMediaSource) -> Option<String> {
    if source.supports_direct_play == Some(false) && source.supports_direct_stream != Some(true) {
        return None;
    }
    let container = normalized_container(source.container.as_deref()?)?;
    let video = stream_codec(source, "Video")?;
    if !DIRECT_VIDEO_CODECS.contains(&video.as_str()) {
        return None;
    }
    if let Some(audio) = stream_codec(source, "Audio") {
        if !DIRECT_AUDIO_CODECS.contains(&audio.as_str()) {
            return None;
        }
    }
    Some(container)
}

fn source_height(source: &PlaybackMediaSource) -> Option<i64> {
    source
        .media_streams
        .iter()
        .find(|stream| {
            stream
                .stream_type
                .as_deref()
                .is_some_and(|value| value.eq_ignore_ascii_case("Video"))
                && stream.height.is_some_and(|height| height > 0)
        })
        .and_then(|stream| stream.height)
        .filter(|height| *height > 0)
}

fn source_bitrate(source: &PlaybackMediaSource) -> Option<i64> {
    source.bitrate.filter(|bitrate| *bitrate > 0).or_else(|| {
        source
            .media_streams
            .iter()
            .find(|stream| {
                stream
                    .stream_type
                    .as_deref()
                    .is_some_and(|value| value.eq_ignore_ascii_case("Video"))
            })
            .and_then(|stream| stream.bitrate)
            .filter(|bitrate| *bitrate > 0)
    })
}

fn variant_label(height: Option<i64>, bitrate: Option<i64>) -> String {
    let height = height.map(|height| {
        if height >= 2160 {
            "4K".to_string()
        } else {
            format!("{height}p")
        }
    });
    let bitrate = bitrate.map(|bitrate| {
        if bitrate >= 1_000_000 {
            let mbps = bitrate as f64 / 1_000_000.0;
            if (mbps - mbps.round()).abs() < 0.05 {
                format!("{:.0} Mbps", mbps)
            } else {
                format!("{mbps:.1} Mbps")
            }
        } else {
            format!("{:.0} kbps", bitrate as f64 / 1_000.0)
        }
    });
    match (height, bitrate) {
        (Some(height), Some(bitrate)) => format!("{height} {bitrate}"),
        (Some(height), None) => height,
        (None, Some(bitrate)) => format!("Original {bitrate}"),
        (None, None) => "Original".to_string(),
    }
}

fn normalized_container(container: &str) -> Option<String> {
    container
        .split(',')
        .map(|value| value.trim().to_ascii_lowercase())
        .find(|value| DIRECT_CONTAINERS.contains(&value.as_str()))
}

fn stream_codec(source: &PlaybackMediaSource, kind: &str) -> Option<String> {
    source
        .media_streams
        .iter()
        .find(|stream| {
            stream
                .stream_type
                .as_deref()
                .is_some_and(|value| value.eq_ignore_ascii_case(kind))
        })
        .and_then(|stream| stream.codec.as_deref())
        .map(|codec| codec.trim().to_ascii_lowercase())
        .filter(|codec| !codec.is_empty())
}

fn subtitle_tracks(
    proxy_base: &str,
    item_id: &str,
    source_id: &str,
    streams: &[crate::jellyfin::client::PlaybackMediaStream],
) -> Vec<PlaybackSubtitle> {
    let mut languages = HashSet::new();
    streams
        .iter()
        .filter(|stream| {
            stream
                .stream_type
                .as_deref()
                .is_some_and(|value| value.eq_ignore_ascii_case("Subtitle"))
        })
        .filter(|stream| {
            stream
                .codec
                .as_deref()
                .map(|codec| codec.to_ascii_lowercase())
                .is_none_or(|codec| !IMAGE_SUBTITLE_CODECS.contains(&codec.as_str()))
        })
        .filter_map(|stream| {
            let index = stream.index.filter(|index| *index >= 0)?;
            let language = stream
                .language
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or("und")
                .to_ascii_lowercase();
            if !safe_session_id(&language) || !languages.insert(language.clone()) {
                return None;
            }
            let label = stream
                .display_title
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| language.to_ascii_uppercase());
            Some(PlaybackSubtitle {
                id: format!("jellyfin-{index}"),
                language,
                label,
                url: format!(
                    "{proxy_base}/Videos/{item_id}/{source_id}/Subtitles/{index}/Stream.vtt"
                ),
                burn_in: false,
            })
        })
        .collect()
}

fn proxy_media_url(proxy_base: &str, base: &Url, direct: &str) -> Option<String> {
    let url = Url::parse(direct).ok()?;
    if url.scheme() != base.scheme()
        || url.host_str() != base.host_str()
        || url.port_or_known_default() != base.port_or_known_default()
    {
        return None;
    }
    let prefix = base.path().trim_end_matches('/');
    let relative = if prefix.is_empty() {
        url.path().trim_start_matches('/')
    } else {
        url.path().strip_prefix(prefix)?.trim_start_matches('/')
    };
    if !relative.starts_with("Items/") {
        return None;
    }
    let mut output = format!("{proxy_base}/{relative}");
    if let Some(query) = url.query().filter(|value| !value.is_empty()) {
        output.push('?');
        output.push_str(query);
    }
    Some(output)
}

pub fn jellyfin_web_url(base_url: &str, item_id: &str) -> AppResult<String> {
    if !safe_segment(item_id) {
        return Err(AppError::media_playback_rejected(
            "The Jellyfin item id is not valid.",
        ));
    }
    let base = Url::parse(base_url)
        .map_err(|_| AppError::media_server_invalid("The stored Jellyfin address is invalid."))?;
    if base.scheme() != "http" && base.scheme() != "https" {
        return Err(AppError::media_server_invalid(
            "The Jellyfin address must use http or https.",
        ));
    }
    let prefix = base.path().trim_end_matches('/').to_string();
    let mut url = base;
    url.set_path(&format!("{prefix}/web/"));
    url.set_query(None);
    url.set_fragment(Some(&format!("/details?id={item_id}")));
    Ok(url.to_string())
}

fn safe_segment(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
}

fn safe_session_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
}

/// Flatten a page for persistence. The parent item is cached with the children
/// so an item detail route can read the same record offline.
pub fn page_items(page: &MediaItemPage) -> Vec<MediaItemDto> {
    let mut items = Vec::new();
    if let Some(parent) = &page.parent {
        items.push(parent.clone());
    }
    items.extend(page.items.iter().cloned());
    items
}

/// Replace the server image URLs with authenticated loopback proxy URLs after
/// the direct URLs have been persisted. The proxy URL contains a one-time path
/// token, never the Jellyfin access token.
pub fn rewrite_page_image_urls(page: &mut MediaItemPage, base: &Url, proxy_base: &str) {
    if let Some(parent) = page.parent.as_mut() {
        rewrite_item_image_urls(parent, base, proxy_base);
    }
    for item in &mut page.items {
        rewrite_item_image_urls(item, base, proxy_base);
    }
}

/// The single-item form of [`rewrite_page_image_urls`], for a cached item read
/// back outside a browse page.
pub fn rewrite_item_image_urls(item: &mut MediaItemDto, base: &Url, proxy_base: &str) {
    if let Some(url) = item.poster_url.as_deref() {
        item.poster_url = proxy_media_url(proxy_base, base, url);
    }
    if let Some(url) = item.backdrop_url.as_deref() {
        item.backdrop_url = proxy_media_url(proxy_base, base, url);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jellyfin::client::TEST_DEVICE_ID;
    use crate::jellyfin::mock::{MockJellyfin, Reply};

    fn server(base_url: &str) -> MediaServerRecord {
        MediaServerRecord {
            id: "jf_test".to_string(),
            kind: "jellyfin".to_string(),
            name: "Living Room".to_string(),
            base_url: base_url.to_string(),
            user_id: "user-1".to_string(),
            user_name: Some("alex".to_string()),
            server_version: Some("10.10.7".to_string()),
            movie_libraries: None,
            show_libraries: None,
            created_at: 100,
            last_seen_at: None,
        }
    }

    #[tokio::test]
    async fn browse_reads_views_then_items_and_caches_the_page() {
        let mock = MockJellyfin::start(|request| {
            if request.path == "/Users/user-1/Views" {
                Reply::json(
                    200,
                    r#"{"Items":[{"Id":"view-movies","Name":"Movies","Type":"CollectionFolder"}],"TotalRecordCount":1}"#,
                )
            } else if request.path.starts_with("/Users/user-1/Items?") {
                Reply::json(
                    200,
                    r#"{"Items":[{"Id":"movie-1","Name":"A Film","Type":"Movie","RunTimeTicks":60000000}],"TotalRecordCount":1}"#,
                )
            } else if request.path == "/Users/user-1/Items/view-movies" {
                Reply::json(
                    200,
                    r#"{"Id":"view-movies","Name":"Movies","Type":"CollectionFolder"}"#,
                )
            } else {
                Reply::status(404)
            }
        });
        let service = JellyfinService::new();
        let row = server(mock.base_url().as_str().trim_end_matches('/'));

        let views = service
            .browse(
                &row,
                "tok",
                &MediaServerBrowseInput::default(),
                &ClientIdentity::for_test(),
            )
            .await
            .expect("views");
        assert_eq!(views.items.len(), 1);
        assert_eq!(views.items[0].kind, "view");
        assert_eq!(views.source, "Jellyfin");

        let input = MediaServerBrowseInput {
            server_id: "jf_test".to_string(),
            parent_id: Some("view-movies".to_string()),
            ..MediaServerBrowseInput::default()
        };
        let page = service
            .browse(&row, "tok", &input, &ClientIdentity::for_test())
            .await
            .expect("items");
        assert_eq!(
            page.parent.as_ref().map(|item| item.kind.as_str()),
            Some("view")
        );
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].runtime_sec, Some(6));

        let before = mock.requests().len();
        let cached = service
            .browse(&row, "tok", &input, &ClientIdentity::for_test())
            .await
            .expect("cached items");
        assert_eq!(cached.items.len(), 1);
        assert_eq!(mock.requests().len(), before);
    }

    /// A real shaped PlaybackInfo answer with the server's own HLS URL. The
    /// `ApiKey` in it must never survive into a plan or a proxy request.
    const TRANSCODE_INFO: &str = r#"{
        "PlaySessionId":"play-session-1",
        "MediaSources":[{
            "Id":"source-1",
            "Container":"mkv",
            "RunTimeTicks":72000000000,
            "SupportsTranscoding":true,
            "MediaStreams":[{"Type":"Video","Codec":"hevc","Index":0}],
            "TranscodingUrl":"/videos/movie-1/master.m3u8?MediaSourceId=source-1&DeviceId=marquee-test-device&VideoCodec=h264&AudioCodec=aac&VideoBitrate=8000000&AudioBitrate=128000&PlaySessionId=play-session-1&ApiKey=server-token-xyz&SegmentContainer=ts&MinSegments=1&BreakOnNonKeyFrames=true&RequireAvc=false&EnableAudioVbrEncoding=true&TranscodeReasons=ContainerNotSupported,VideoCodecNotSupported,AudioCodecNotSupported"
        }]
    }"#;

    fn playback_mock(playback_info: &'static str) -> MockJellyfin {
        MockJellyfin::start(move |request| {
            if request.path.starts_with("/Users/user-1/Items/movie-1") {
                Reply::json(
                    200,
                    r#"{"Id":"movie-1","Name":"A Film","Type":"Movie","ProductionYear":2024,
                        "RunTimeTicks":72000000000,"ImageTags":{"Primary":"poster-tag"},
                        "UserData":{"PlayedPercentage":1.5,"PlaybackPositionTicks":150000000}}"#,
                )
            } else if request.path.starts_with("/Items/movie-1/PlaybackInfo") {
                if request.method == "POST" {
                    Reply::json(200, TRANSCODE_INFO)
                } else {
                    Reply::json(200, playback_info)
                }
            } else if request.path.starts_with("/Videos/movie-1/master.m3u8?") {
                Reply::bytes(
                    200,
                    "application/vnd.apple.mpegurl",
                    b"#EXTM3U\n#EXT-X-VERSION:3\n".to_vec(),
                )
            } else {
                Reply::status(404)
            }
        })
    }

    #[tokio::test]
    async fn direct_play_plan_uses_the_proxy_and_keeps_the_token_out() {
        let mock = playback_mock(
            r#"{"PlaySessionId":"play-session-1","MediaSources":[{
                "Id":"source-1",
                "Container":"mov,mp4,m4a,3gp,3g2,mj2",
                "RunTimeTicks":72000000000,
                "SupportsDirectPlay":true,
                "MediaStreams":[
                  {"Type":"Video","Codec":"h264","Index":0},
                  {"Type":"Audio","Codec":"aac","Index":1,"Language":"eng"},
                  {"Type":"Subtitle","Codec":"srt","Index":3,"Language":"en","DisplayTitle":"English"}
                ]
            }]}"#,
        );
        let service = JellyfinService::new();
        let row = server(mock.base_url().as_str().trim_end_matches('/'));
        let local = MediaPlaybackRecord {
            server_id: "jf_test".to_string(),
            item_id: "movie-1".to_string(),
            position_sec: 120,
            duration_sec: 7200,
            played: false,
            play_session_id: Some("old-session".to_string()),
            updated_at: 200,
        };
        let proxy_base = "http://127.0.0.1:4567/proxytoken";

        let plan = service
            .playback_plan(
                &row,
                "tok",
                "movie-1",
                proxy_base,
                Some(&local),
                "auto",
                &ClientIdentity::for_test(),
            )
            .await
            .expect("plan");

        assert_eq!(plan.title, "A Film");
        assert_eq!(plan.play_session_id.as_deref(), Some("play-session-1"));
        assert_eq!(plan.item_id.as_deref(), Some("movie-1"));
        assert_eq!(plan.server_id.as_deref(), Some("jf_test"));
        assert_eq!(plan.resume_position_sec, Some(120));
        assert_eq!(plan.duration_sec, 7200);
        assert!(plan
            .url
            .starts_with("http://127.0.0.1:4567/proxytoken/Videos/movie-1/stream.mp4?"));
        assert!(plan.url.contains("mediaSourceId=source-1"));
        assert!(!plan.url.contains("tok-secret"));
        assert!(!plan.url.contains("api_key"));
        assert_eq!(plan.variants.len(), 1);
        assert_eq!(plan.default_variant_id, "source-1");
        assert_eq!(plan.variants[0].url, plan.url);
        assert_eq!(plan.variants[0].label, "Original");
        for variant in &plan.variants {
            assert!(!variant.url.contains("tok-secret"));
            assert!(!variant.url.contains("api_key"));
            assert!(variant
                .url
                .starts_with("http://127.0.0.1:4567/proxytoken/Videos/movie-1/"));
        }
        assert!(plan
            .poster
            .starts_with("http://127.0.0.1:4567/proxytoken/Items/movie-1/Images/Primary"));
        assert!(!plan.poster.contains("tok-secret"));
        assert_eq!(plan.subtitles.len(), 1);
        assert!(plan.subtitles[0].url.ends_with("/Stream.vtt"));
        assert!(!plan.subtitles[0].url.contains("tok-secret"));

        let requests = mock.requests();
        let playback_info = requests
            .iter()
            .find(|request| request.path.starts_with("/Items/movie-1/PlaybackInfo"))
            .expect("playback info");
        assert_eq!(playback_info.jellyfin_token(), Some("tok"));
        assert!(!playback_info.path.contains("tok"));
    }

    #[tokio::test]
    async fn a_completed_local_row_starts_from_the_beginning() {
        let mock = playback_mock(
            r#"{"PlaySessionId":"play-session-1","MediaSources":[{
                "Id":"source-1",
                "Container":"mp4",
                "RunTimeTicks":72000000000,
                "SupportsDirectPlay":true,
                "MediaStreams":[{"Type":"Video","Codec":"h264","Index":0}]
            }]}"#,
        );
        let service = JellyfinService::new();
        let row = server(mock.base_url().as_str().trim_end_matches('/'));
        let local = MediaPlaybackRecord {
            server_id: "jf_test".to_string(),
            item_id: "movie-1".to_string(),
            position_sec: 7000,
            duration_sec: 7200,
            played: true,
            play_session_id: Some("old-session".to_string()),
            updated_at: 200,
        };
        let plan = service
            .playback_plan(
                &row,
                "tok",
                "movie-1",
                "http://127.0.0.1:4567/proxytoken",
                Some(&local),
                "auto",
                &ClientIdentity::for_test(),
            )
            .await
            .expect("plan");
        assert_eq!(plan.resume_position_sec, None);
    }

    #[tokio::test]
    async fn incompatible_sources_build_an_hls_transcode_plan() {
        let mock = playback_mock(
            r#"{"PlaySessionId":"play-session-1","MediaSources":[{
                "Id":"source-1",
                "Container":"mkv",
                "RunTimeTicks":72000000000,
                "SupportsDirectPlay":true,
                "MediaStreams":[
                  {"Type":"Video","Codec":"hevc","Index":0},
                  {"Type":"Audio","Codec":"ac3","Index":1}
                ]
            }]}"#,
        );
        let service = JellyfinService::new();
        let row = server(mock.base_url().as_str().trim_end_matches('/'));
        let proxy_base = "http://127.0.0.1:4567/proxytoken";
        let local = MediaPlaybackRecord {
            server_id: "jf_test".to_string(),
            item_id: "movie-1".to_string(),
            position_sec: 120,
            duration_sec: 7200,
            played: false,
            play_session_id: Some("old-session".to_string()),
            updated_at: 200,
        };

        let plan = service
            .playback_plan(
                &row,
                "tok-secret",
                "movie-1",
                proxy_base,
                Some(&local),
                "auto",
                &ClientIdentity::for_test(),
            )
            .await
            .expect("transcode plan");

        assert_eq!(plan.kind, PlaybackKind::Hls);
        assert_eq!(plan.variants.len(), 4);
        assert_eq!(plan.resume_position_sec, Some(120));
        assert_eq!(plan.duration_sec, 7200);
        assert_eq!(plan.item_id.as_deref(), Some("movie-1"));
        assert_eq!(plan.media_source_id.as_deref(), Some("source-1"));
        assert_eq!(plan.source_name, "Jellyfin");
        assert!(plan.source_page.contains("/web/#/details?id=movie-1"));
        // Auto is the default and keeps the server's own transcode choice.
        assert_eq!(plan.default_variant_id, "source-1-auto");
        assert_eq!(plan.url, plan.variants[0].url);
        assert_eq!(plan.play_session_id.as_deref(), Some("play-session-1"));
        let auto = &plan.variants[0];
        assert_eq!(auto.id, "source-1-auto");
        assert_eq!(auto.label, "Auto");
        assert_eq!(auto.kind, PlaybackKind::Hls);
        assert_eq!(auto.height, None);
        assert_eq!(auto.bitrate, None);
        assert!(auto
            .url
            .starts_with(&format!("{proxy_base}/Videos/movie-1/master.m3u8?")));
        let auto_query = auto.url.split_once('?').expect("query").1;
        let auto_pairs: Vec<(String, String)> = url::form_urlencoded::parse(auto_query.as_bytes())
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect();
        let auto_find = |name: &str| {
            auto_pairs
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(auto_find("PlaySessionId"), Some("play-session-1"));
        assert_eq!(auto_find("VideoBitrate"), Some("8000000"));
        assert_eq!(auto_find("MaxHeight"), None);
        assert_eq!(auto_find("StartTimeTicks"), None);
        assert!(!auto.url.contains("server-token-xyz"));
        let expected = [
            (
                "source-1-h1080",
                "1080p 8 Mbps",
                1080,
                8_000_000,
                "play-session-1-h1080",
                "1080",
                "8000000",
            ),
            (
                "source-1-h720",
                "720p 4 Mbps",
                720,
                4_000_000,
                "play-session-1-h720",
                "720",
                "4000000",
            ),
            (
                "source-1-h480",
                "480p 1.5 Mbps",
                480,
                1_500_000,
                "play-session-1-h480",
                "480",
                "1500000",
            ),
        ];
        let mut sessions = HashSet::new();
        sessions.insert("play-session-1");
        for (index, (id, label, height, bitrate, session, max_height, video_bitrate)) in
            expected.iter().enumerate()
        {
            let variant = &plan.variants[index + 1];
            assert_eq!(variant.id, *id);
            assert_eq!(variant.label, *label);
            assert_eq!(variant.kind, PlaybackKind::Hls);
            assert_eq!(variant.height, Some(*height));
            assert_eq!(variant.bitrate, Some(*bitrate));
            assert!(variant
                .url
                .starts_with(&format!("{proxy_base}/Videos/movie-1/master.m3u8?")));
            assert!(sessions.insert(*session), "session must be unique");
            let query = variant.url.split_once('?').expect("query").1;
            let pairs: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes())
                .map(|(name, value)| (name.into_owned(), value.into_owned()))
                .collect();
            let find = |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| key == name)
                    .map(|(_, value)| value.as_str())
                    .unwrap_or_default()
                    .to_string()
            };
            for (name, value) in [
                ("MediaSourceId", "source-1"),
                ("DeviceId", TEST_DEVICE_ID),
                ("PlaySessionId", session),
                ("Container", "ts"),
                ("VideoCodec", "h264"),
                ("AudioCodec", "aac"),
                (
                    "TranscodeReasons",
                    "ContainerNotSupported,VideoCodecNotSupported,AudioCodecNotSupported",
                ),
                ("StartTimeTicks", ""),
                ("SegmentContainer", "ts"),
                ("MaxHeight", max_height),
                ("VideoBitrate", video_bitrate),
                ("AudioBitrate", "128000"),
            ] {
                assert_eq!(find(name), value, "variant {id}: {name}");
            }
            for (name, _) in &pairs {
                let lower = name.to_ascii_lowercase();
                assert!(
                    !["api_key", "apikey", "token", "access_token", "x-emby-token"]
                        .contains(&lower.as_str()),
                    "variant {id} leaked a token query: {name}"
                );
            }
            assert!(!variant.url.contains("tok-secret"));
            assert!(!variant.url.contains("server-token-xyz"));
        }

        let requests = mock.requests();
        let info = requests
            .iter()
            .find(|request| {
                request.method == "POST" && request.path.starts_with("/Items/movie-1/PlaybackInfo")
            })
            .expect("PlaybackInfo request");
        assert_eq!(info.jellyfin_token(), Some("tok-secret"));
        assert!(!info.path.contains("tok-secret"));
        assert!(!info.body.contains("tok-secret"));
        assert!(info.body.contains("DeviceProfile"));
        assert!(!requests
            .iter()
            .any(|request| request.path.starts_with("/Videos/movie-1/master.m3u8?")));
    }

    #[tokio::test]
    async fn transcode_auto_is_the_default_for_every_source_height() {
        for height in [2160i64, 720, 400] {
            let mock = MockJellyfin::start(move |request| {
                if request.path.starts_with("/Users/user-1/Items/movie-1") {
                    Reply::json(
                        200,
                        r#"{"Id":"movie-1","Name":"A Film","Type":"Movie","RunTimeTicks":72000000000}"#,
                    )
                } else if request.path.starts_with("/Items/movie-1/PlaybackInfo") {
                    Reply::json(
                        200,
                        format!(
                            r#"{{"PlaySessionId":"session-{height}","MediaSources":[{{"Id":"source-1","Container":"mkv","RunTimeTicks":72000000000,"SupportsTranscoding":true,"MediaStreams":[{{"Type":"Video","Codec":"hevc","Index":0,"Height":{height}}}],"TranscodingUrl":"/videos/movie-1/master.m3u8?MediaSourceId=source-1&DeviceId=marquee-test-device&VideoCodec=h264&AudioCodec=aac&PlaySessionId=session-{height}&ApiKey=server-token-xyz"}}]}}"#
                        ),
                    )
                } else {
                    Reply::status(404)
                }
            });
            let service = JellyfinService::new();
            let row = server(mock.base_url().as_str().trim_end_matches('/'));
            let plan = service
                .playback_plan(
                    &row,
                    "tok",
                    "movie-1",
                    "http://127.0.0.1:4567/proxytoken",
                    None,
                    "480p",
                    &ClientIdentity::for_test(),
                )
                .await
                .expect("transcode plan");
            assert_eq!(plan.variants.len(), 4);
            assert_eq!(
                plan.default_variant_id, "source-1-auto",
                "source height {height} must still start on the server's Auto"
            );
            assert_eq!(plan.url, plan.variants[0].url);
            assert!(plan
                .variants
                .iter()
                .any(|variant| variant.id == "source-1-h1080"));
        }
    }

    #[tokio::test]
    async fn a_transcode_plan_uses_the_server_url_and_the_proxy_chain() {
        use crate::proxy::ProxyManager;

        let mock = MockJellyfin::start(|request| {
            if request.path.starts_with("/Users/user-1/Items/movie-1") {
                Reply::json(
                    200,
                    r#"{"Id":"movie-1","Name":"A Film","Type":"Movie","RunTimeTicks":72000000000}"#,
                )
            } else if request.path.starts_with("/Items/movie-1/PlaybackInfo") {
                if request.method == "POST" {
                    Reply::json(200, TRANSCODE_INFO)
                } else {
                    Reply::json(
                        200,
                        r#"{"PlaySessionId":"play-session-1","MediaSources":[{
                            "Id":"source-1","Container":"mkv","RunTimeTicks":72000000000,
                            "SupportsDirectPlay":true,
                            "MediaStreams":[{"Type":"Video","Codec":"hevc","Index":0}]
                        }]}"#,
                    )
                }
            } else if request.path.starts_with("/Videos/movie-1/master.m3u8?") {
                Reply::bytes(
                    200,
                    "application/vnd.apple.mpegurl",
                    b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=8000000\n/Videos/movie-1/hls/00000.m3u8?PlaySessionId=play-session-1-h1080\n".to_vec(),
                )
            } else if request.path.starts_with("/Videos/movie-1/hls/00000.m3u8?") {
                Reply::bytes(
                    200,
                    "application/vnd.apple.mpegurl",
                    b"#EXTM3U\n#EXTINF:6,\n/Videos/movie-1/hls/00000.ts?PlaySessionId=play-session-1-h1080\n".to_vec(),
                )
            } else if request.path.starts_with("/Videos/movie-1/hls/00000.ts?")
                && request.headers.get("range").map(String::as_str) == Some("bytes=0-3")
            {
                Reply::bytes_with_headers(
                    206,
                    "video/mp2t",
                    b"TS!!".to_vec(),
                    vec![
                        ("Content-Range".to_string(), "bytes 0-3/16".to_string()),
                        ("Accept-Ranges".to_string(), "bytes".to_string()),
                    ],
                )
            } else {
                Reply::status(404)
            }
        });
        let manager = ProxyManager::new();
        let proxy_base = manager
            .ensure(
                "jf_test",
                mock.base_url().as_str(),
                "tok-secret",
                "jellyfin",
                &ClientIdentity::for_test(),
            )
            .await
            .expect("proxy");
        let service = JellyfinService::new();
        let row = server(mock.base_url().as_str().trim_end_matches('/'));
        let plan = service
            .playback_plan(
                &row,
                "tok-secret",
                "movie-1",
                &proxy_base,
                None,
                "auto",
                &ClientIdentity::for_test(),
            )
            .await
            .expect("transcode plan");
        assert_eq!(plan.kind, PlaybackKind::Hls);
        assert!(!plan.url.contains("server-token-xyz"));
        manager
            .register_jellyfin_transcodes(
                &row.id,
                &jellyfin_transcode_session_ids(plan.play_session_id.as_deref().expect("session")),
                plan.item_id.as_deref().expect("item"),
            )
            .expect("register");
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("http client");

        let variant = plan
            .variants
            .iter()
            .find(|variant| variant.id == "source-1-h1080")
            .expect("1080p variant");
        let master = http
            .get(&variant.url)
            .send()
            .await
            .expect("master playlist");
        assert_eq!(master.status(), 200);
        let master_body = master.text().await.expect("master body");
        assert!(master_body.contains(&format!(
            "{proxy_base}/Videos/movie-1/hls/00000.m3u8?PlaySessionId=play-session-1-h1080"
        )));

        let child = http
            .get(format!(
                "{proxy_base}/Videos/movie-1/hls/00000.m3u8?PlaySessionId=play-session-1-h1080"
            ))
            .send()
            .await
            .expect("child playlist");
        assert_eq!(child.status(), 200);
        let child_body = child.text().await.expect("child body");
        assert!(child_body.contains(&format!(
            "{proxy_base}/Videos/movie-1/hls/00000.ts?PlaySessionId=play-session-1-h1080"
        )));

        let segment = http
            .get(format!(
                "{proxy_base}/Videos/movie-1/hls/00000.ts?PlaySessionId=play-session-1-h1080"
            ))
            .header("range", "bytes=0-3")
            .send()
            .await
            .expect("segment");
        assert_eq!(segment.status(), 206);
        assert_eq!(
            segment
                .headers()
                .get("content-range")
                .and_then(|value| value.to_str().ok()),
            Some("bytes 0-3/16")
        );
        assert_eq!(
            segment.bytes().await.expect("segment body").as_ref(),
            b"TS!!"
        );

        let other_session = http
            .get(
                variant
                    .url
                    .replace("play-session-1", "ffffffffffffffffffffffffffffffff"),
            )
            .send()
            .await
            .expect("other session");
        assert_eq!(other_session.status(), 400);
        let foreign_host = http
            .get(&variant.url)
            .header("host", "evil.example")
            .send()
            .await
            .expect("foreign host");
        assert_eq!(foreign_host.status(), 403);

        for request in mock.requests() {
            if request.path.starts_with("/Items/") || request.path.starts_with("/Videos/") {
                assert_eq!(request.jellyfin_token(), Some("tok-secret"));
            }
            assert!(!request.path.contains("tok-secret"));
            assert!(!request.path.to_ascii_lowercase().contains("apikey"));
            assert!(!request.body.contains("tok-secret"));
        }
        manager.shutdown_all();
    }

    #[tokio::test]
    async fn direct_sources_win_over_an_out_of_matrix_source() {
        let mock = playback_mock(
            r#"{"PlaySessionId":"play-session-1","MediaSources":[
              {"Id":"direct-1","Container":"mp4","RunTimeTicks":72000000000,
               "SupportsDirectPlay":true,
               "MediaStreams":[{"Type":"Video","Codec":"h264","Index":0}]},
              {"Id":"transcode-1","Container":"mkv","RunTimeTicks":72000000000,
               "SupportsDirectPlay":false,"SupportsDirectStream":false,
               "MediaStreams":[{"Type":"Video","Codec":"hevc","Index":0}]}
            ]}"#,
        );
        let service = JellyfinService::new();
        let row = server(mock.base_url().as_str().trim_end_matches('/'));
        let plan = service
            .playback_plan(
                &row,
                "tok",
                "movie-1",
                "http://127.0.0.1:4567/proxytoken",
                None,
                "auto",
                &ClientIdentity::for_test(),
            )
            .await
            .expect("direct plan");
        assert_eq!(plan.kind, PlaybackKind::Mp4);
        assert_eq!(plan.default_variant_id, "direct-1");
        assert!(!mock.requests().iter().any(|request| {
            request.method == "POST" && request.path.starts_with("/Items/movie-1/PlaybackInfo")
        }));
    }

    #[tokio::test]
    async fn a_failed_transcode_start_keeps_the_honest_fallback() {
        let mock = MockJellyfin::start(|request| {
            if request.path.starts_with("/Users/user-1/Items/movie-1") {
                Reply::json(
                    200,
                    r#"{"Id":"movie-1","Name":"A Film","Type":"Movie","RunTimeTicks":72000000}"#,
                )
            } else if request.path.starts_with("/Items/movie-1/PlaybackInfo") {
                if request.method == "POST" {
                    // User policy disallows transcoding. Jellyfin still answers
                    // 200, but the source has no TranscodingUrl.
                    Reply::json(
                        200,
                        r#"{"PlaySessionId":"play-session-1","MediaSources":[{
                            "Id":"source-1","Container":"mkv","SupportsTranscoding":false,
                            "MediaStreams":[{"Type":"Video","Codec":"hevc","Index":0}]}]}"#,
                    )
                } else {
                    Reply::json(
                        200,
                        r#"{"MediaSources":[{"Id":"source-1","Container":"mkv",
                        "MediaStreams":[{"Type":"Video","Codec":"hevc","Index":0}]}]}"#,
                    )
                }
            } else {
                Reply::status(404)
            }
        });
        let service = JellyfinService::new();
        let row = server(mock.base_url().as_str().trim_end_matches('/'));
        let error = service
            .playback_plan(
                &row,
                "tok-secret",
                "movie-1",
                "http://127.0.0.1:4567/proxytoken",
                None,
                "auto",
                &ClientIdentity::for_test(),
            )
            .await
            .expect_err("failed start");
        assert_eq!(
            error.code,
            crate::error::ErrorCode::JellyfinTranscodeRequired
        );
        assert!(error.message.contains("could not start a transcode"));
        assert!(!error.message.to_ascii_lowercase().contains("unsupported"));
        let external = error.external_url.expect("web link");
        assert!(external.contains("/web/#/details?id=movie-1"));
        assert!(!external.contains("tok-secret"));
        assert!(!error.message.contains("tok-secret"));
    }

    fn playback_source(
        id: &str,
        video: &str,
        audio: &str,
        container: &str,
        height: Option<i64>,
        bitrate: Option<i64>,
        direct_play: bool,
    ) -> PlaybackMediaSource {
        PlaybackMediaSource {
            id: Some(id.to_string()),
            container: Some(container.to_string()),
            run_time_ticks: Some(72_000_000_000),
            bitrate,
            supports_direct_play: Some(direct_play),
            supports_direct_stream: Some(false),
            media_streams: vec![
                crate::jellyfin::client::PlaybackMediaStream {
                    stream_type: Some("Video".to_string()),
                    codec: Some(video.to_string()),
                    index: Some(0),
                    language: None,
                    display_title: None,
                    height,
                    bitrate,
                },
                crate::jellyfin::client::PlaybackMediaStream {
                    stream_type: Some("Audio".to_string()),
                    codec: Some(audio.to_string()),
                    index: Some(1),
                    language: None,
                    display_title: None,
                    height: None,
                    bitrate: None,
                },
            ],
        }
    }

    #[test]
    fn direct_play_rules_reject_hevc_and_vp8() {
        let source = |video: &str, audio: &str, container: &str| PlaybackInfo {
            media_sources: vec![playback_source(
                "source-1", video, audio, container, None, None, true,
            )],
            play_session_id: None,
        };
        assert!(direct_container(&source("h264", "aac", "mp4").media_sources[0]).is_some());
        assert!(direct_container(&source("vp9", "opus", "webm").media_sources[0]).is_some());
        assert!(direct_container(&source("hevc", "aac", "mp4").media_sources[0]).is_none());
        assert!(direct_container(&source("vp8", "opus", "webm").media_sources[0]).is_none());
        assert!(direct_container(&source("h264", "ac3", "mp4").media_sources[0]).is_none());
        assert!(direct_container(&source("h264", "aac", "mkv").media_sources[0]).is_none());

        let transcode = playback_source("source-2", "h264", "aac", "mp4", Some(1080), None, false);
        assert!(direct_container(&transcode).is_none());
    }

    #[tokio::test]
    async fn multiple_direct_sources_become_labelled_variants() {
        let mock = playback_mock(
            r#"{"PlaySessionId":"play-session-1","MediaSources":[
              {"Id":"source-uhd","Container":"mp4","RunTimeTicks":72000000000,
               "Bitrate":20000000,"SupportsDirectPlay":true,
               "MediaStreams":[{"Type":"Video","Codec":"h264","Index":0,"Height":2160,"BitRate":20000000}]},
              {"Id":"source-fhd","Container":"mp4","RunTimeTicks":72000000000,
               "Bitrate":8000000,"SupportsDirectPlay":true,
               "MediaStreams":[{"Type":"Video","Codec":"h264","Index":0,"Height":1080,"BitRate":8000000}]},
              {"Id":"source-hd","Container":"mp4","RunTimeTicks":72000000000,
               "Bitrate":4000000,"SupportsDirectPlay":true,
               "MediaStreams":[{"Type":"Video","Codec":"h264","Index":0,"Height":720,"BitRate":4000000}]},
              {"Id":"source-transcode","Container":"mkv","RunTimeTicks":72000000000,
               "SupportsDirectPlay":false,"SupportsDirectStream":false,
               "MediaStreams":[{"Type":"Video","Codec":"hevc","Index":0,"Height":2160}]}
            ]}"#,
        );
        let service = JellyfinService::new();
        let row = server(mock.base_url().as_str().trim_end_matches('/'));
        let proxy_base = "http://127.0.0.1:4567/proxytoken";

        let plan = service
            .playback_plan(
                &row,
                "tok-secret",
                "movie-1",
                proxy_base,
                None,
                "auto",
                &ClientIdentity::for_test(),
            )
            .await
            .expect("plan");

        assert_eq!(
            plan.variants.len(),
            3,
            "transcode source is never a variant"
        );
        assert_eq!(plan.default_variant_id, "source-fhd");
        assert_eq!(plan.url, plan.variants[1].url);
        assert_eq!(plan.variants[0].label, "4K 20 Mbps");
        assert_eq!(plan.variants[1].label, "1080p 8 Mbps");
        assert_eq!(plan.variants[2].label, "720p 4 Mbps");
        assert_eq!(plan.variants[1].height, Some(1080));
        assert_eq!(plan.variants[2].bitrate, Some(4_000_000));
        for variant in &plan.variants {
            assert!(!variant.url.contains("tok-secret"));
            assert!(!variant.url.contains("api_key"));
            assert!(!variant.url.contains("source-transcode"));
            assert!(variant.url.starts_with(proxy_base));
        }

        let uhd = service
            .playback_plan(
                &row,
                "tok",
                "movie-1",
                proxy_base,
                None,
                "4k",
                &ClientIdentity::for_test(),
            )
            .await
            .expect("4k plan");
        assert_eq!(uhd.default_variant_id, "source-uhd");
        assert_eq!(uhd.url, uhd.variants[0].url);

        let sd = service
            .playback_plan(
                &row,
                "tok",
                "movie-1",
                proxy_base,
                None,
                "480p",
                &ClientIdentity::for_test(),
            )
            .await
            .expect("480 plan");
        assert_eq!(sd.default_variant_id, "source-hd");
    }

    #[test]
    fn web_links_are_same_origin_and_carry_no_token() {
        let url = jellyfin_web_url("http://192.168.50.20:8096/jellyfin", "movie-1").expect("web");
        assert_eq!(
            url,
            "http://192.168.50.20:8096/jellyfin/web/#/details?id=movie-1"
        );
        assert!(!url.contains("tok"));
        assert!(jellyfin_web_url("http://192.168.50.20:8096", "../secret").is_err());
    }

    #[tokio::test]
    async fn test_connection_reports_public_info_and_user() {
        let mock = MockJellyfin::start(|request| match request.path.as_str() {
            "/System/Info/Public" => Reply::json(
                200,
                r#"{"ServerName":"Living Room","Version":"10.10.7","Id":"srv-1"}"#,
            ),
            "/Users/Me" => Reply::json(200, r#"{"Id":"user-1","Name":"alex"}"#),
            _ => Reply::status(404),
        });
        let service = JellyfinService::new();
        let row = server(mock.base_url().as_str().trim_end_matches('/'));
        let health = service
            .test_connection(&row, "tok", &ClientIdentity::for_test())
            .await
            .expect("health");
        assert_eq!(health.server_name, "Living Room");
        assert_eq!(health.version, "10.10.7");
        assert_eq!(health.user_name, "alex");
        let me = mock
            .requests()
            .into_iter()
            .find(|request| request.path == "/Users/Me")
            .expect("me request");
        assert_eq!(me.jellyfin_token(), Some("tok"));
    }
}
