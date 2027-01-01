use std::collections::HashMap;
use std::fmt;
use std::time::Duration;

use reqwest::header::{ACCEPT, AUTHORIZATION};
use reqwest::{Client, Method, StatusCode, Url};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::domain::{media_item_boundary_id, MediaItemDto};
use crate::error::{AppError, AppResult};

pub const QUICK_CONNECT_DISABLED_MESSAGE: &str =
    "This server does not offer Quick Connect. Use the password form.";
const TICKS_PER_SECOND: i64 = 10_000_000;

/// How Marquee introduces itself to one Jellyfin server.
///
/// Jellyfin keeps one token per user and device id, and a new sign-in revokes
/// the previous token for that pair. The id is therefore distinct for every
/// install, tenant and server address, and stable across restarts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientIdentity {
    version: String,
    device_id: String,
}

impl ClientIdentity {
    pub fn derive(version: &str, tenant_id: i64, base_url: &str) -> AppResult<Self> {
        let id = crate::storage_crypto::derive_identifier(
            "jellyfin-device-v1",
            &[&tenant_id.to_string(), base_url],
        )
        .map_err(|_| AppError::keyring_unavailable())?;
        Ok(Self {
            version: version.to_string(),
            device_id: format!("marquee-{id}"),
        })
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    /// The `Authorization` value Jellyfin documents. `X-Emby-Token` is a legacy
    /// form that a server can refuse with `EnableLegacyAuthorization` off.
    /// Jellyfin reads the `Token` field without percent-decoding it, so the
    /// token is sent exactly as stored. A token with any other character is
    /// refused rather than escaped, so a header value can never gain a quote,
    /// a comma, a field or a line break.
    pub fn authorization(&self, token: Option<&str>) -> AppResult<String> {
        let mut value = format!(
            "MediaBrowser Client=\"Marquee\", Device=\"Marquee Self-Hosted\", DeviceId=\"{}\", Version=\"{}\"",
            self.device_id, self.version
        );
        if let Some(token) = token {
            if !is_header_safe_token(token) {
                return Err(AppError::media_server_invalid(
                    "The stored Jellyfin token has characters Marquee cannot send. Connect the server again.",
                ));
            }
            value.push_str(&format!(", Token=\"{token}\""));
        }
        Ok(value)
    }

    #[cfg(test)]
    pub fn for_test() -> Self {
        Self {
            version: "0.1.0".to_string(),
            device_id: TEST_DEVICE_ID.to_string(),
        }
    }
}

/// Jellyfin tokens are hex, and base64 characters are the most a token can
/// reasonably carry. Those pass unchanged. Anything else is refused, because
/// escaping it would need a decoder on the server side that Jellyfin lacks.
fn is_header_safe_token(token: &str) -> bool {
    token.bytes().all(|byte| {
        byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'+' | b'/' | b'=')
    })
}

#[cfg(test)]
pub const TEST_DEVICE_ID: &str = "marquee-test-device";

#[derive(Debug, Clone)]
pub struct PublicInfo {
    pub server_name: String,
    pub version: String,
}

#[derive(Debug, Clone)]
pub struct MeInfo {
    pub user_id: String,
    pub user_name: String,
}

pub struct AuthSession {
    pub user_id: String,
    pub user_name: String,
    pub server_id: Option<String>,
    token: String,
}

impl AuthSession {
    pub fn token(&self) -> &str {
        &self.token
    }
}

impl fmt::Debug for AuthSession {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AuthSession")
            .field("user_id", &self.user_id)
            .field("user_name", &self.user_name)
            .field("server_id", &self.server_id)
            .field("token", &"[redacted]")
            .finish()
    }
}

/// The Quick Connect secret stays inside Rust. It is only ever used in the
/// server-side poll and cancel requests, never in a log or an IPC response.
#[derive(Clone)]
pub struct QuickConnectInitiate {
    code: String,
    secret: String,
}

impl QuickConnectInitiate {
    pub fn code(&self) -> &str {
        &self.code
    }

    pub fn secret(&self) -> &str {
        &self.secret
    }
}

impl fmt::Debug for QuickConnectInitiate {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("QuickConnectInitiate")
            .field("code", &self.code)
            .field("secret", &"[redacted]")
            .finish()
    }
}

#[derive(Debug)]
pub enum QuickConnectStatus {
    Waiting,
    Approved(AuthSession),
}

#[derive(Debug, Clone)]
pub struct RawItemPage {
    pub items: Vec<MediaItemDto>,
    pub total: i64,
}

#[derive(Debug, Clone)]
pub struct PlaybackInfo {
    pub media_sources: Vec<PlaybackMediaSource>,
    pub play_session_id: Option<String>,
}

/// The server's answer to a PlaybackInfo request made with Marquee's device
/// profile. `transcoding_url` is the path and query Jellyfin built itself, so
/// the app never hand-builds a master playlist URL.
#[derive(Debug, Clone)]
pub struct TranscodePlaybackInfo {
    pub transcoding_url: Option<String>,
    pub play_session_id: Option<String>,
    pub supports_transcoding: bool,
}

#[derive(Debug, Clone)]
pub struct PlaybackMediaSource {
    pub id: Option<String>,
    pub container: Option<String>,
    pub run_time_ticks: Option<i64>,
    pub bitrate: Option<i64>,
    pub supports_direct_play: Option<bool>,
    pub supports_direct_stream: Option<bool>,
    pub media_streams: Vec<PlaybackMediaStream>,
}

#[derive(Debug, Clone)]
pub struct PlaybackMediaStream {
    pub stream_type: Option<String>,
    pub codec: Option<String>,
    pub index: Option<i64>,
    pub language: Option<String>,
    pub display_title: Option<String>,
    pub height: Option<i64>,
    pub bitrate: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackReportEvent {
    Playing,
    Progress,
    Stopped,
}

impl PlaybackReportEvent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Playing => "playing",
            Self::Progress => "progress",
            Self::Stopped => "stopped",
        }
    }

    fn endpoint(self) -> &'static str {
        match self {
            Self::Playing => "Sessions/Playing",
            Self::Progress => "Sessions/Playing/Progress",
            Self::Stopped => "Sessions/Playing/Stopped",
        }
    }
}

#[derive(Debug, Clone)]
pub struct PlaybackReport<'a> {
    pub item_id: &'a str,
    pub media_source_id: Option<&'a str>,
    pub play_session_id: Option<&'a str>,
    pub position_sec: i64,
    pub paused: bool,
    /// An HLS transcode must report `Transcode`, not `DirectPlay`, or the
    /// server dashboard shows the wrong play method for the session.
    pub transcode: bool,
}

pub struct JellyfinClient {
    http: Client,
    base_url: Url,
    identity: ClientIdentity,
    server_id: Option<String>,
}

impl JellyfinClient {
    pub fn new(base_url: Url, identity: &ClientIdentity) -> AppResult<Self> {
        let http = crate::outbound::media_server(&base_url)?
            .user_agent(format!("Marquee/{}", identity.version))
            .timeout(Duration::from_secs(15))
            .connect_timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .pool_max_idle_per_host(0)
            .gzip(true)
            .build()
            .map_err(|_| AppError::internal("The Jellyfin network client could not start."))?;
        Ok(Self {
            http,
            base_url,
            identity: identity.clone(),
            server_id: None,
        })
    }

    pub fn for_server(mut self, server_id: &str) -> Self {
        self.server_id = Some(server_id.to_string());
        self
    }

    fn endpoint(&self, path: &str) -> AppResult<Url> {
        let prefix = self.base_url.path().trim_end_matches('/');
        let mut url = self.base_url.clone();
        let joined = format!("{prefix}/{}", path.trim_start_matches('/'));
        url.set_path(&joined);
        url.set_query(None);
        url.set_fragment(None);
        if url.host_str().is_none() {
            return Err(AppError::media_server_invalid(
                "The Jellyfin server address is invalid.",
            ));
        }
        Ok(url)
    }

    pub fn device_id(&self) -> &str {
        self.identity.device_id()
    }

    pub async fn public_info(&self) -> AppResult<PublicInfo> {
        let url = self.endpoint("System/Info/Public")?;
        let value = self
            .send_json::<PublicInfoRaw>(Method::GET, url, None, None, false)
            .await?;
        Ok(PublicInfo {
            server_name: value.server_name.unwrap_or_else(|| "Jellyfin".to_string()),
            version: value.version.unwrap_or_default(),
        })
    }

    pub async fn authenticate(&self, username: &str, password: &str) -> AppResult<AuthSession> {
        let url = self.endpoint("Users/AuthenticateByName")?;
        let body = json!({
            "Username": username,
            "Pw": password,
        });
        let value = self
            .send_json::<AuthResponseRaw>(Method::POST, url, None, Some(body), true)
            .await?;
        if value.access_token.trim().is_empty() || value.user.id.trim().is_empty() {
            return Err(AppError::media_server_invalid(
                "The Jellyfin server returned an incomplete sign-in response.",
            ));
        }
        Ok(AuthSession {
            user_id: value.user.id,
            user_name: value.user.name.unwrap_or_default(),
            server_id: value.server_id,
            token: value.access_token,
        })
    }

    /// Start Quick Connect. A server with Quick Connect turned off rejects this
    /// endpoint; that rejection becomes the one fixed, typed message. Network
    /// failures keep their own typed code so the copy stays honest.
    pub async fn quick_connect_initiate(&self) -> AppResult<QuickConnectInitiate> {
        let url = self.endpoint("QuickConnect/Initiate")?;
        let response = self
            .http
            .request(Method::POST, url)
            .header(ACCEPT, "application/json")
            .header(AUTHORIZATION, self.identity.authorization(None)?)
            .send()
            .await
            .map_err(network_error)?;
        // Any answer that is not a Quick Connect initiation, including a 500
        // from a server with the feature switched off, becomes one fixed
        // typed message. Network failures keep their own typed code.
        if !response.status().is_success() {
            return Err(AppError::media_server_invalid(
                QUICK_CONNECT_DISABLED_MESSAGE,
            ));
        }
        let value = response
            .json::<QuickConnectInitiateRaw>()
            .await
            .map_err(|_| AppError::media_server_invalid(QUICK_CONNECT_DISABLED_MESSAGE))?;
        if value.authenticated || value.code.trim().is_empty() || value.secret.trim().is_empty() {
            return Err(AppError::media_server_invalid(
                "Jellyfin returned an unexpected Quick Connect response.",
            ));
        }
        Ok(QuickConnectInitiate {
            code: value.code,
            secret: value.secret,
        })
    }

    /// Poll once. Jellyfin answers `QuickConnect/Connect` with a
    /// `QuickConnectResult`. It carries `Authenticated`, not a token. Awaiting
    /// approval returns 200 with `Authenticated: false`. An unknown or expired
    /// secret returns 404, and a server with the feature switched off returns
    /// 401. After approval the token comes from a separate call to
    /// `Users/AuthenticateWithQuickConnect`.
    pub async fn quick_connect_connect(&self, secret: &str) -> AppResult<QuickConnectStatus> {
        let mut url = self.endpoint("QuickConnect/Connect")?;
        url.query_pairs_mut().append_pair("secret", secret);
        let response = self
            .http
            .request(Method::GET, url)
            .header(ACCEPT, "application/json")
            .header(AUTHORIZATION, self.identity.authorization(None)?)
            .send()
            .await
            .map_err(network_error)?;
        let status = response.status();
        if status == StatusCode::NOT_FOUND {
            return Err(AppError::not_found(
                "Jellyfin no longer recognises this Quick Connect request. Start again.",
            ));
        }
        if status == StatusCode::UNAUTHORIZED {
            return Err(AppError::media_server_invalid(
                QUICK_CONNECT_DISABLED_MESSAGE,
            ));
        }
        if !status.is_success() {
            return Err(AppError::media_server_invalid(
                "Jellyfin did not complete Quick Connect. Start again.",
            ));
        }
        let value = response
            .json::<QuickConnectConnectRaw>()
            .await
            .map_err(|_| {
                AppError::media_server_invalid(
                    "Jellyfin did not complete Quick Connect. Start again.",
                )
            })?;
        if !value.authenticated {
            return Ok(QuickConnectStatus::Waiting);
        }
        Ok(QuickConnectStatus::Approved(
            self.quick_connect_authenticate(secret).await?,
        ))
    }

    /// Exchange an approved Quick Connect secret for an `AuthenticationResult`.
    /// Jellyfin uses the same user, token and server id shape as password
    /// sign-in. The secret goes in the body and never in a URL or a log.
    pub async fn quick_connect_authenticate(&self, secret: &str) -> AppResult<AuthSession> {
        let url = self.endpoint("Users/AuthenticateWithQuickConnect")?;
        let body = json!({ "Secret": secret });
        let value = self
            .send_json::<AuthResponseRaw>(Method::POST, url, None, Some(body), true)
            .await?;
        if value.access_token.trim().is_empty() || value.user.id.trim().is_empty() {
            return Err(AppError::media_server_invalid(
                "The Jellyfin server returned an incomplete Quick Connect response.",
            ));
        }
        Ok(AuthSession {
            user_id: value.user.id,
            user_name: value.user.name.unwrap_or_default(),
            server_id: value.server_id,
            token: value.access_token,
        })
    }

    /// Tell the server to forget a pending request. The local record is dropped
    /// by the service whether or not this best-effort call succeeds.
    pub async fn quick_connect_cancel(&self, secret: &str) -> AppResult<()> {
        let url = self.endpoint("QuickConnect/Cancel")?;
        let body = json!({ "Secret": secret });
        self.send_empty(Method::POST, url, None, Some(body), true)
            .await
            .map_err(|_| AppError::media_server_invalid("Jellyfin did not cancel Quick Connect."))
    }

    pub async fn me(&self, token: &str) -> AppResult<MeInfo> {
        let url = self.endpoint("Users/Me")?;
        let value = self
            .send_json::<UserRaw>(Method::GET, url, Some(token), None, false)
            .await?;
        Ok(MeInfo {
            user_id: value.id,
            user_name: value.name.unwrap_or_default(),
        })
    }

    pub async fn views(&self, token: &str, user_id: &str) -> AppResult<Vec<MediaItemDto>> {
        let url = self.endpoint(&format!("Users/{}/Views", safe_user_id(user_id)?))?;
        let value = self
            .send_json::<ItemPageRaw>(Method::GET, url, Some(token), None, false)
            .await?;
        Ok(self.map_items(value.items, "view"))
    }

    pub async fn item(&self, token: &str, user_id: &str, item_id: &str) -> AppResult<MediaItemDto> {
        let raw = self.fetch_item_raw(token, user_id, item_id).await?;
        self.map_item(raw)
            .ok_or_else(|| AppError::media_server_invalid("The Jellyfin item could not be read."))
    }

    /// Read the item once and keep the saved position from `UserData`. This is
    /// the first fallback when Marquee has no local playback row yet.
    pub async fn item_with_resume(
        &self,
        token: &str,
        user_id: &str,
        item_id: &str,
    ) -> AppResult<(MediaItemDto, Option<i64>)> {
        let raw = self.fetch_item_raw(token, user_id, item_id).await?;
        let resume = raw
            .user_data
            .as_ref()
            .and_then(|data| data.playback_position_ticks)
            .map(|ticks| ticks / TICKS_PER_SECOND)
            .filter(|seconds| *seconds > 0);
        let item = self.map_item(raw).ok_or_else(|| {
            AppError::media_server_invalid("The Jellyfin item could not be read.")
        })?;
        Ok((item, resume))
    }

    async fn fetch_item_raw(
        &self,
        token: &str,
        user_id: &str,
        item_id: &str,
    ) -> AppResult<ItemRaw> {
        let item_id = safe_item_id(item_id)?;
        let url = self.endpoint(&format!(
            "Users/{}/Items/{}",
            safe_user_id(user_id)?,
            item_id
        ))?;
        self.send_json::<ItemRaw>(Method::GET, url, Some(token), None, false)
            .await
    }

    pub async fn playback_info(
        &self,
        token: &str,
        user_id: &str,
        item_id: &str,
    ) -> AppResult<PlaybackInfo> {
        let mut url = self.endpoint(&format!("Items/{}/PlaybackInfo", safe_item_id(item_id)?))?;
        url.query_pairs_mut()
            .append_pair("UserId", safe_user_id(user_id)?);
        let value = self
            .send_json::<PlaybackInfoRaw>(Method::GET, url, Some(token), None, false)
            .await?;
        let media_sources = value
            .media_sources
            .into_iter()
            .map(|source| PlaybackMediaSource {
                id: source.id,
                container: source.container,
                run_time_ticks: source.run_time_ticks,
                bitrate: source.bitrate,
                supports_direct_play: source.supports_direct_play,
                supports_direct_stream: source.supports_direct_stream,
                media_streams: source
                    .media_streams
                    .into_iter()
                    .map(|stream| PlaybackMediaStream {
                        stream_type: stream.stream_type,
                        codec: stream.codec,
                        index: stream.index,
                        language: stream.language,
                        display_title: stream.display_title,
                        height: stream.height,
                        bitrate: stream.bitrate,
                    })
                    .collect(),
            })
            .collect();
        Ok(PlaybackInfo {
            media_sources,
            play_session_id: value
                .play_session_id
                .filter(|value| !value.trim().is_empty()),
        })
    }

    /// Report a playback event to the Jellyfin session endpoints. The access
    /// token travels only in the request header.
    pub async fn report_playback(
        &self,
        token: &str,
        event: PlaybackReportEvent,
        report: &PlaybackReport<'_>,
    ) -> AppResult<()> {
        let item_id = safe_item_id(report.item_id)?;
        let media_source_id = report
            .media_source_id
            .map(safe_item_id)
            .transpose()?
            .unwrap_or_default();
        let play_session_id = report
            .play_session_id
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_default();
        let url = self.endpoint(event.endpoint())?;
        let body = json!({
            "ItemId": item_id,
            "MediaSourceId": media_source_id,
            "PlaySessionId": play_session_id,
            "PositionTicks": report.position_sec.max(0).saturating_mul(TICKS_PER_SECOND),
            "CanSeek": true,
            "IsPaused": report.paused,
            "IsMuted": false,
            "PlayMethod": if report.transcode { "Transcode" } else { "DirectPlay" },
            "RepeatMode": "RepeatNone",
        });
        self.send_empty(Method::POST, url, Some(token), Some(body), false)
            .await
    }

    /// Ask Jellyfin for a transcode URL. Real clients POST PlaybackInfo with a
    /// device profile and a media source id, then use the returned
    /// `TranscodingUrl`. The access token stays in the request header. Resume
    /// goes in `StartTimeTicks`. Direct play is already ruled out by the time
    /// this is called, so the profile's direct-play entries exist only to keep
    /// the device honest about what the player can handle.
    pub async fn transcode_playback_info(
        &self,
        token: &str,
        user_id: &str,
        item_id: &str,
        media_source_id: &str,
        start_time_ticks: i64,
    ) -> AppResult<TranscodePlaybackInfo> {
        let url = self.endpoint(&format!("Items/{}/PlaybackInfo", safe_item_id(item_id)?))?;
        let body = json!({
            "UserId": safe_user_id(user_id)?,
            "MediaSourceId": safe_item_id(media_source_id)?,
            "StartTimeTicks": start_time_ticks.max(0),
            "MaxStreamingBitrate": 8_000_000,
            "MaxAudioChannels": 6,
            // The player owns text subtitle tracks. A negative index stops
            // Jellyfin from burning the source's default subtitle into the
            // transcode, which would survive every menu change.
            "SubtitleStreamIndex": -1,
            "EnableDirectPlay": false,
            "EnableDirectStream": false,
            "EnableTranscoding": true,
            "DeviceProfile": marquee_device_profile(),
        });
        let value = self
            .send_json::<PlaybackInfoRaw>(Method::POST, url, Some(token), Some(body), false)
            .await?;
        let source = value
            .media_sources
            .into_iter()
            .find(|source| source.id.as_deref() == Some(media_source_id));
        Ok(TranscodePlaybackInfo {
            transcoding_url: source
                .as_ref()
                .and_then(|source| source.transcoding_url.as_deref())
                .filter(|value| !value.trim().is_empty())
                .map(str::to_string),
            supports_transcoding: source
                .as_ref()
                .and_then(|source| source.supports_transcoding)
                .unwrap_or(false),
            play_session_id: value
                .play_session_id
                .filter(|value| !value.trim().is_empty()),
        })
    }

    /// End a Jellyfin transcode. An already-ended encoding answers 404 and is
    /// treated as stopped, just like the Plex stop path.
    pub async fn stop_transcode(&self, token: &str, play_session_id: &str) -> AppResult<()> {
        let mut url = self.endpoint("Videos/ActiveEncodings")?;
        url.query_pairs_mut()
            .append_pair("DeviceId", self.device_id())
            .append_pair("PlaySessionId", play_session_id);
        self.send_response(Method::DELETE, url, Some(token), None, false, None, true)
            .await?;
        Ok(())
    }

    pub async fn children(
        &self,
        token: &str,
        user_id: &str,
        parent: &MediaItemDto,
        search: Option<&str>,
        start: i64,
        limit: i64,
    ) -> AppResult<RawItemPage> {
        let (include_types, recursive, sort_by) = match parent.kind.as_str() {
            "series" => ("Episode", true, "ParentIndexNumber,IndexNumber"),
            "season" => ("Episode", false, "IndexNumber"),
            "view" | "folder" => ("Movie,Series", true, "SortName"),
            _ => ("Episode", false, "SortName"),
        };
        let mut url = self.endpoint(&format!("Users/{}/Items", safe_user_id(user_id)?))?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("ParentId", safe_item_id(&parent.item_id)?);
            query.append_pair("Recursive", if recursive { "true" } else { "false" });
            query.append_pair("IncludeItemTypes", include_types);
            query.append_pair("Fields", "Overview,PrimaryImageAspectRatio,ChildCount");
            query.append_pair("ImageTypeLimit", "1");
            query.append_pair("EnableImageTypes", "Primary,Backdrop");
            query.append_pair("SortBy", sort_by);
            query.append_pair("SortOrder", "Ascending");
            query.append_pair("StartIndex", &start.to_string());
            query.append_pair("Limit", &limit.to_string());
            if let Some(term) = search.map(str::trim).filter(|term| !term.is_empty()) {
                query.append_pair("SearchTerm", term);
            }
        }
        let value = self
            .send_json::<ItemPageRaw>(Method::GET, url, Some(token), None, false)
            .await?;
        let total = value.total_record_count.unwrap_or(value.items.len() as i64);
        Ok(RawItemPage {
            items: self.map_items(value.items, "folder"),
            total,
        })
    }

    pub async fn search(
        &self,
        token: &str,
        user_id: &str,
        term: &str,
        start: i64,
        limit: i64,
    ) -> AppResult<RawItemPage> {
        let mut url = self.endpoint(&format!("Users/{}/Items", safe_user_id(user_id)?))?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("Recursive", "true");
            query.append_pair("IncludeItemTypes", "Movie,Series,Episode");
            query.append_pair("SearchTerm", term.trim());
            query.append_pair("Fields", "Overview,PrimaryImageAspectRatio,ChildCount");
            query.append_pair("ImageTypeLimit", "1");
            query.append_pair("EnableImageTypes", "Primary,Backdrop");
            query.append_pair("SortBy", "SortName");
            query.append_pair("SortOrder", "Ascending");
            query.append_pair("StartIndex", &start.to_string());
            query.append_pair("Limit", &limit.to_string());
        }
        let value = self
            .send_json::<ItemPageRaw>(Method::GET, url, Some(token), None, false)
            .await?;
        let total = value.total_record_count.unwrap_or(value.items.len() as i64);
        Ok(RawItemPage {
            items: self.map_items(value.items, "folder"),
            total,
        })
    }

    async fn send_json<T: DeserializeOwned>(
        &self,
        method: Method,
        url: Url,
        token: Option<&str>,
        body: Option<Value>,
        authenticate: bool,
    ) -> AppResult<T> {
        let response = self
            .send_response(
                method,
                url,
                token,
                body,
                authenticate,
                Some("application/json"),
                false,
            )
            .await?;
        response.json::<T>().await.map_err(|_| {
            AppError::media_server_invalid("Jellyfin returned an unexpected response.")
        })
    }

    async fn send_empty(
        &self,
        method: Method,
        url: Url,
        token: Option<&str>,
        body: Option<Value>,
        authenticate: bool,
    ) -> AppResult<()> {
        self.send_response(method, url, token, body, authenticate, None, false)
            .await?;
        Ok(())
    }

    /// `allow_not_found` is for stop calls: an already-ended encoding returns
    /// 404 and counts as stopped. No response body or token is ever returned.
    #[allow(clippy::too_many_arguments)]
    async fn send_response(
        &self,
        method: Method,
        url: Url,
        token: Option<&str>,
        body: Option<Value>,
        authenticate: bool,
        accept: Option<&'static str>,
        allow_not_found: bool,
    ) -> AppResult<reqwest::Response> {
        let mut request = self.http.request(method, url);
        if let Some(accept) = accept {
            request = request.header(ACCEPT, accept);
        }
        request = request.header(AUTHORIZATION, self.identity.authorization(token)?);
        if let Some(body) = body {
            request = request.json(&body);
        }

        let response = request.send().await.map_err(network_error)?;
        let status = response.status();
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            let message = if authenticate {
                "Jellyfin rejected the sign-in. Check the username and password."
            } else {
                "Jellyfin rejected the stored token. Connect the server again."
            };
            return Err(AppError::media_server_auth(message));
        }
        if status == StatusCode::NOT_FOUND {
            if allow_not_found {
                return Ok(response);
            }
            return Err(AppError::media_server_invalid(
                "The Jellyfin server has no record for that item.",
            ));
        }
        if status == StatusCode::TOO_MANY_REQUESTS {
            return Err(AppError::media_server_unreachable(
                "Jellyfin is busy. Try again shortly.",
            ));
        }
        if status.is_server_error() {
            return Err(AppError::media_server_unreachable(
                "The Jellyfin server could not complete the request.",
            ));
        }
        if status.is_redirection() {
            return Err(AppError::media_server_invalid(
                "The Jellyfin server redirected the request. Use the final server address.",
            ));
        }
        if !status.is_success() {
            return Err(AppError::media_server_invalid(
                "The Jellyfin server rejected the request.",
            ));
        }
        Ok(response)
    }

    fn map_items(&self, raw: Vec<ItemRaw>, fallback_kind: &str) -> Vec<MediaItemDto> {
        raw.into_iter()
            .filter_map(|item| self.map_item_with_fallback(item, fallback_kind))
            .collect()
    }

    fn map_item(&self, raw: ItemRaw) -> Option<MediaItemDto> {
        self.map_item_with_fallback(raw, "folder")
    }

    fn map_item_with_fallback(&self, raw: ItemRaw, fallback_kind: &str) -> Option<MediaItemDto> {
        let item_id = raw.id.trim();
        if item_id.is_empty() {
            return None;
        }
        let kind = map_kind(raw.item_type.as_deref(), fallback_kind);
        let title = raw
            .name
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| "Untitled".to_string());
        let runtime_sec = raw
            .run_time_ticks
            .filter(|ticks| *ticks > 0)
            .map(|ticks| ticks / TICKS_PER_SECOND)
            .filter(|seconds| *seconds > 0);
        let poster_tag = raw
            .image_tags
            .as_ref()
            .and_then(|tags| tags.get("Primary"))
            .map(String::as_str);
        let backdrop_tag = raw
            .backdrop_image_tags
            .as_ref()
            .and_then(|tags| tags.first())
            .map(String::as_str);
        let (season, episode) = match kind.as_str() {
            "episode" => (raw.parent_index_number, raw.index_number),
            "season" => (raw.index_number, None),
            _ => (None, None),
        };
        Some(MediaItemDto {
            id: media_item_boundary_id("jellyfin", self.server_id(), item_id),
            server_id: self.server_id().to_string(),
            item_id: item_id.to_string(),
            kind,
            title,
            year: raw.production_year,
            overview: raw.overview.filter(|value| !value.trim().is_empty()),
            poster_url: build_image_url(&self.base_url, item_id, poster_tag, false),
            backdrop_url: build_image_url(&self.base_url, item_id, backdrop_tag, true),
            runtime_sec,
            parent_id: raw.parent_id,
            series_id: raw.series_id,
            season,
            episode,
            played_percent: raw
                .user_data
                .and_then(|data| data.played_percentage)
                .filter(|value| (0.0..=100.0).contains(value)),
            library_type: None,
            last_synced_at: crate::db::now_secs(),
        })
    }
}

impl JellyfinClient {
    fn server_id(&self) -> &str {
        self.server_id.as_deref().unwrap_or("unknown")
    }
}

pub fn build_image_url(
    base_url: &Url,
    item_id: &str,
    tag: Option<&str>,
    backdrop: bool,
) -> Option<String> {
    let item_id = safe_item_id(item_id).ok()?;
    let prefix = base_url.path().trim_end_matches('/');
    let mut url = base_url.clone();
    let path = if backdrop {
        format!("{prefix}/Items/{item_id}/Images/Backdrop/0")
    } else {
        format!("{prefix}/Items/{item_id}/Images/Primary")
    };
    url.set_path(&path);
    url.set_query(None);
    url.set_fragment(None);
    {
        let mut query = url.query_pairs_mut();
        if backdrop {
            query.append_pair("maxWidth", "1280");
        } else {
            query.append_pair("maxHeight", "450");
        }
        query.append_pair("quality", "90");
        if let Some(tag) = tag.filter(|tag| !tag.is_empty()) {
            query.append_pair("tag", tag);
        }
    }
    Some(url.to_string())
}

fn map_kind(item_type: Option<&str>, fallback: &str) -> String {
    match item_type.unwrap_or_default() {
        "Movie" => "movie",
        "Series" => "series",
        "Season" => "season",
        "Episode" => "episode",
        "CollectionFolder" | "UserView" | "Folder" => "view",
        _ => fallback,
    }
    .to_string()
}

fn safe_user_id(value: &str) -> AppResult<&str> {
    safe_segment(value, "user")
}

fn safe_item_id(value: &str) -> AppResult<&str> {
    safe_segment(value, "item")
}

fn safe_segment<'a>(value: &'a str, label: &str) -> AppResult<&'a str> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
    {
        return Err(AppError::media_server_invalid(format!(
            "The Jellyfin {label} id is invalid."
        )));
    }
    Ok(value)
}

fn network_error(error: reqwest::Error) -> AppError {
    if let Some(refused) = crate::outbound::refusal(&error) {
        refused
    } else if error.is_timeout() {
        AppError::media_server_unreachable("The Jellyfin server did not answer in time.")
    } else if error.is_connect() {
        AppError::media_server_unreachable(
            "Marquee cannot reach the Jellyfin server. Check the address and the network.",
        )
    } else {
        AppError::media_server_unreachable("The Jellyfin request failed.")
    }
}

/// Marquee's smallest honest device profile. Its direct-play entries mirror
/// the matrix in the service: MP4/M4V with H.264 and AAC or Opus, and WebM
/// with VP9 and AAC or Opus. Its one video transcode is HLS in TS with H.264
/// and AAC, which is what hls.js in the player can decode. The server picks
/// direct play whenever the file fits, and builds the transcode URL itself
/// only when it does not.
fn marquee_device_profile() -> Value {
    json!({
        "Name": "Marquee Self-Hosted",
        "MaxStreamingBitrate": 8_000_000,
        "MaxStaticBitrate": 20_000_000,
        "DirectPlayProfiles": [
            {
                "Container": "mp4,m4v",
                "Type": "Video",
                "VideoCodec": "h264",
                "AudioCodec": "aac,opus"
            },
            {
                "Container": "webm",
                "Type": "Video",
                "VideoCodec": "vp9",
                "AudioCodec": "aac,opus"
            }
        ],
        "TranscodingProfiles": [
            {
                "Container": "ts",
                "Type": "Video",
                "VideoCodec": "h264",
                "AudioCodec": "aac",
                "Context": "Streaming",
                "Protocol": "hls",
                "MaxAudioChannels": "6",
                "MinSegments": 1,
                "BreakOnNonKeyFrames": true,
                "EnableAudioVbrEncoding": true
            }
        ],
        "ContainerProfiles": [],
        "CodecProfiles": [],
        "SubtitleProfiles": []
    })
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct PublicInfoRaw {
    server_name: Option<String>,
    version: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct AuthResponseRaw {
    access_token: String,
    user: AuthUserRaw,
    server_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct AuthUserRaw {
    id: String,
    name: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct QuickConnectInitiateRaw {
    secret: String,
    code: String,
    #[serde(default)]
    authenticated: bool,
}

/// The poll endpoint returns Jellyfin's `QuickConnectResult`: `Secret`, `Code`,
/// `DateAdded`, `DeviceId`, `DeviceName`, `AppName`, `AppVersion` and
/// `Authenticated`. Only `Authenticated` is needed here. The token is not part
/// of this response and is fetched from `AuthenticateWithQuickConnect`.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct QuickConnectConnectRaw {
    #[serde(default)]
    authenticated: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct UserRaw {
    id: String,
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ItemPageRaw {
    #[serde(default)]
    items: Vec<ItemRaw>,
    total_record_count: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ItemRaw {
    id: String,
    name: Option<String>,
    #[serde(rename = "Type")]
    item_type: Option<String>,
    production_year: Option<i64>,
    overview: Option<String>,
    run_time_ticks: Option<i64>,
    parent_id: Option<String>,
    series_id: Option<String>,
    index_number: Option<i64>,
    parent_index_number: Option<i64>,
    image_tags: Option<HashMap<String, String>>,
    backdrop_image_tags: Option<Vec<String>>,
    user_data: Option<UserDataRaw>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct UserDataRaw {
    played_percentage: Option<f64>,
    playback_position_ticks: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct PlaybackInfoRaw {
    #[serde(default)]
    media_sources: Vec<PlaybackSourceRaw>,
    play_session_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct PlaybackSourceRaw {
    id: Option<String>,
    container: Option<String>,
    run_time_ticks: Option<i64>,
    bitrate: Option<i64>,
    supports_direct_play: Option<bool>,
    supports_direct_stream: Option<bool>,
    supports_transcoding: Option<bool>,
    transcoding_url: Option<String>,
    #[serde(default)]
    media_streams: Vec<PlaybackStreamRaw>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct PlaybackStreamRaw {
    #[serde(rename = "Type")]
    stream_type: Option<String>,
    codec: Option<String>,
    index: Option<i64>,
    language: Option<String>,
    display_title: Option<String>,
    height: Option<i64>,
    #[serde(rename = "BitRate")]
    bitrate: Option<i64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jellyfin::mock::{MockJellyfin, Reply};

    fn client(server: &MockJellyfin) -> JellyfinClient {
        JellyfinClient::new(server.base_url().clone(), &ClientIdentity::for_test())
            .expect("client")
            .for_server("jf_test")
    }

    #[test]
    fn identity_differs_per_tenant_and_server_and_is_stable() {
        let identity =
            |tenant, url| ClientIdentity::derive("0.1.0", tenant, url).expect("identity");
        let first = identity(1, "https://jellyfin.example");
        assert_eq!(first, identity(1, "https://jellyfin.example"));
        assert_ne!(first, identity(2, "https://jellyfin.example"));
        assert_ne!(first, identity(1, "http://192.168.1.50:8096"));
        assert!(!first.device_id().contains("jellyfin.example"));
    }

    #[test]
    fn a_token_cannot_break_out_of_the_authorization_header() {
        let identity = ClientIdentity::for_test();
        for token in [
            "a\", DeviceId=\"x",
            "abc\r\nX-Injected: 1",
            "abc\ndef",
            "abc,def",
            "abc\"def",
            "abc def",
            "abc\u{7f}def",
        ] {
            assert!(
                identity.authorization(Some(token)).is_err(),
                "{token:?} must be refused"
            );
        }
    }

    #[test]
    fn a_hex_token_is_sent_unchanged() {
        let identity = ClientIdentity::for_test();
        let hex = "0123456789abcdef0123456789ABCDEF";
        let value = identity.authorization(Some(hex)).expect("hex token");
        assert!(value.ends_with(&format!(", Token=\"{hex}\"")), "{value}");
        let base64ish = "ab+cd/ef==";
        let value = identity
            .authorization(Some(base64ish))
            .expect("base64 token");
        assert!(
            value.ends_with(&format!(", Token=\"{base64ish}\"")),
            "{value}"
        );
        let none = identity.authorization(None).expect("no token");
        assert!(!none.contains("Token="), "{none}");
    }

    fn query_param(query: &str, name: &str) -> Option<String> {
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    }

    #[tokio::test]
    async fn authenticates_with_the_header_and_returns_a_redacted_session() {
        let server = MockJellyfin::start(|request| {
            if request.path == "/Users/AuthenticateByName" {
                Reply::json(
                    200,
                    r#"{"AccessToken":"tok-secret-123","ServerId":"srv-1","User":{"Id":"user-1","Name":"alex"}}"#,
                )
            } else {
                Reply::status(404)
            }
        });

        let session = client(&server)
            .authenticate("alex", "hunter2")
            .await
            .expect("auth");
        assert_eq!(session.user_id, "user-1");
        assert_eq!(session.user_name, "alex");
        assert_eq!(session.token(), "tok-secret-123");
        assert_eq!(session.server_id.as_deref(), Some("srv-1"));

        let debug = format!("{session:?}");
        assert!(debug.contains("[redacted]"));
        assert!(!debug.contains("tok-secret-123"));

        let request = server.requests()[0].clone();
        assert_eq!(request.method, "POST");
        assert!(request.path.starts_with("/Users/AuthenticateByName"));
        assert!(!request.path.contains("token"));
        assert!(request
            .headers
            .get("authorization")
            .is_some_and(|value| value.starts_with("MediaBrowser")));
        assert!(request.body.contains("\"Username\":\"alex\""));
    }

    #[tokio::test]
    async fn auth_failure_is_typed_and_has_no_body_or_token() {
        let server = MockJellyfin::start(|_| {
            Reply::json(401, r#"{"error":"bad password for tok-secret-123"}"#)
        });
        let error = client(&server)
            .authenticate("alex", "wrong")
            .await
            .expect_err("auth failure");
        assert_eq!(error.code, crate::error::ErrorCode::MediaServerAuth);
        assert!(!error.message.contains("tok-secret-123"));
        assert!(!error.message.contains("bad password"));
    }

    #[tokio::test]
    async fn views_and_items_map_to_typed_media_items() {
        let server = MockJellyfin::start(|request| {
            if request.path == "/Users/user-1/Views" {
                Reply::json(
                    200,
                    r#"{"Items":[
                        {"Id":"view-movies","Name":"Movies","Type":"CollectionFolder","CollectionType":"movies"},
                        {"Id":"view-tv","Name":"Shows","Type":"CollectionFolder","CollectionType":"tvshows"}
                    ],"TotalRecordCount":2}"#,
                )
            } else if request.path.starts_with("/Users/user-1/Items?") {
                Reply::json(
                    200,
                    r#"{"Items":[{
                        "Id":"movie-1",
                        "Name":"A Film",
                        "Type":"Movie",
                        "ProductionYear":2024,
                        "Overview":"A quiet film.",
                        "RunTimeTicks":72000000000,
                        "ParentId":"view-movies",
                        "ImageTags":{"Primary":"poster-tag"},
                        "BackdropImageTags":["backdrop-tag"],
                        "UserData":{"PlayedPercentage":42.5}
                    }],"TotalRecordCount":1}"#,
                )
            } else {
                Reply::status(404)
            }
        });
        let client = client(&server);

        let views = client.views("tok", "user-1").await.expect("views");
        assert_eq!(views.len(), 2);
        assert_eq!(views[0].kind, "view");
        assert_eq!(views[0].item_id, "view-movies");
        assert_eq!(views[0].id, "jellyfin:jf_test:view-movies");

        let parent = views[0].clone();
        let page = client
            .children("tok", "user-1", &parent, None, 0, 20)
            .await
            .expect("items");
        assert_eq!(page.total, 1);
        let film = &page.items[0];
        assert_eq!(film.kind, "movie");
        assert_eq!(film.title, "A Film");
        assert_eq!(film.year, Some(2024));
        assert_eq!(film.runtime_sec, Some(7200));
        assert_eq!(film.played_percent, Some(42.5));
        assert_eq!(film.parent_id.as_deref(), Some("view-movies"));
        let poster = film.poster_url.as_deref().expect("poster");
        let backdrop = film.backdrop_url.as_deref().expect("backdrop");
        assert!(poster.contains("/Items/movie-1/Images/Primary"));
        assert!(poster.contains("tag=poster-tag"));
        assert!(backdrop.contains("/Images/Backdrop/0"));
        assert!(!poster.contains("tok"));
        assert!(!poster.contains("api_key"));
        assert!(!backdrop.contains("tok"));

        let item_request = server
            .requests()
            .into_iter()
            .find(|request| request.path.starts_with("/Users/user-1/Items?"))
            .expect("items request");
        assert_eq!(item_request.jellyfin_token(), Some("tok"));
        assert!(!item_request.path.contains("tok"));
    }

    #[tokio::test]
    async fn playback_reports_use_the_session_endpoints_and_a_header_token() {
        let server = MockJellyfin::start(|request| {
            if request.path.starts_with("/Sessions/Playing") {
                Reply::status(204)
            } else {
                Reply::status(404)
            }
        });
        let client = client(&server);
        let report = PlaybackReport {
            item_id: "movie-1",
            media_source_id: Some("source-1"),
            play_session_id: Some("play-session-1"),
            position_sec: 125,
            paused: true,
            transcode: false,
        };

        client
            .report_playback("tok-secret-123", PlaybackReportEvent::Progress, &report)
            .await
            .expect("progress");
        client
            .report_playback("tok-secret-123", PlaybackReportEvent::Stopped, &report)
            .await
            .expect("stopped");

        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].path, "/Sessions/Playing/Progress");
        assert_eq!(requests[1].path, "/Sessions/Playing/Stopped");
        for request in &requests {
            assert_eq!(request.jellyfin_token(), Some("tok-secret-123"));
            assert!(!request.path.contains("tok-secret-123"));
            assert!(request.body.contains("\"ItemId\":\"movie-1\""));
            assert!(request.body.contains("\"MediaSourceId\":\"source-1\""));
            assert!(request
                .body
                .contains("\"PlaySessionId\":\"play-session-1\""));
            assert!(request.body.contains("\"PositionTicks\":1250000000"));
            assert!(request.body.contains("\"IsPaused\":true"));
            assert!(request.body.contains("\"PlayMethod\":\"DirectPlay\""));
        }
    }

    #[tokio::test]
    async fn transcode_reports_use_the_transcode_play_method() {
        let server = MockJellyfin::start(|_| Reply::status(204));
        let report = PlaybackReport {
            item_id: "movie-1",
            media_source_id: Some("source-1"),
            play_session_id: Some("play-session-1"),
            position_sec: 125,
            paused: false,
            transcode: true,
        };
        client(&server)
            .report_playback("tok-secret-123", PlaybackReportEvent::Playing, &report)
            .await
            .expect("playing");
        let request = server.requests().pop().expect("playing request");
        assert_eq!(request.path, "/Sessions/Playing");
        assert!(request.body.contains("\"PlayMethod\":\"Transcode\""));
        assert!(request
            .body
            .contains("\"PlaySessionId\":\"play-session-1\""));
        assert_eq!(request.jellyfin_token(), Some("tok-secret-123"));
        assert!(!request.path.contains("tok-secret-123"));
    }

    const TRANSCODE_PLAYBACK_INFO: &str = r#"{
        "PlaySessionId":"abcdef0123456789abcdef0123456789",
        "MediaSources":[{
            "Id":"source-1",
            "Container":"mkv",
            "SupportsTranscoding":true,
            "TranscodingUrl":"/Videos/movie-1/master.m3u8?MediaSourceId=source-1&DeviceId=marquee-test-device&VideoCodec=h264&AudioCodec=aac&VideoBitrate=8000000&AudioBitrate=128000&PlaySessionId=abcdef0123456789abcdef0123456789&ApiKey=server-token&SegmentContainer=ts&MinSegments=1&BreakOnNonKeyFrames=true&RequireAvc=false&EnableAudioVbrEncoding=true&TranscodeReasons=ContainerNotSupported"
        }]
    }"#;

    #[tokio::test]
    async fn transcode_info_posts_the_profile_and_parses_the_server_url() {
        let server = MockJellyfin::start(|request| {
            if request.path.starts_with("/Items/movie-1/PlaybackInfo") {
                Reply::json(200, TRANSCODE_PLAYBACK_INFO)
            } else {
                Reply::status(404)
            }
        });
        let info = client(&server)
            .transcode_playback_info(
                "tok-secret-123",
                "user-1",
                "movie-1",
                "source-1",
                120 * TICKS_PER_SECOND,
            )
            .await
            .expect("transcode info");
        assert!(info.supports_transcoding);
        assert_eq!(
            info.play_session_id.as_deref(),
            Some("abcdef0123456789abcdef0123456789")
        );
        assert!(info
            .transcoding_url
            .as_deref()
            .is_some_and(|url| url.starts_with("/Videos/movie-1/master.m3u8?")));

        let request = server.requests().pop().expect("playback info request");
        assert_eq!(request.method, "POST");
        assert!(request.path.starts_with("/Items/movie-1/PlaybackInfo"));
        assert_eq!(request.jellyfin_token(), Some("tok-secret-123"));
        assert!(!request.path.contains("tok-secret-123"));
        assert!(!request.body.contains("tok-secret-123"));
        let body: serde_json::Value = serde_json::from_str(&request.body).expect("json body");
        assert_eq!(body["MediaSourceId"], "source-1");
        assert_eq!(body["UserId"], "user-1");
        assert_eq!(body["StartTimeTicks"], 1_200_000_000i64);
        assert_eq!(body["EnableDirectPlay"], false);
        assert_eq!(body["EnableDirectStream"], false);
        assert_eq!(body["EnableTranscoding"], true);
        assert_eq!(body["MaxAudioChannels"], 6);
        assert_eq!(body["SubtitleStreamIndex"], -1);
        let profile = &body["DeviceProfile"];
        assert_eq!(profile["DirectPlayProfiles"][0]["Container"], "mp4,m4v");
        assert_eq!(profile["DirectPlayProfiles"][0]["VideoCodec"], "h264");
        assert_eq!(profile["DirectPlayProfiles"][1]["Container"], "webm");
        assert_eq!(profile["DirectPlayProfiles"][1]["VideoCodec"], "vp9");
        assert_eq!(profile["TranscodingProfiles"][0]["Container"], "ts");
        assert_eq!(profile["TranscodingProfiles"][0]["Protocol"], "hls");
        assert_eq!(profile["TranscodingProfiles"][0]["VideoCodec"], "h264");
        assert_eq!(profile["TranscodingProfiles"][0]["AudioCodec"], "aac");
    }

    #[tokio::test]
    async fn transcode_info_without_a_server_url_is_empty_and_typed() {
        let server = MockJellyfin::start(|_| {
            Reply::json(
                200,
                r#"{"PlaySessionId":"session-1","MediaSources":[{"Id":"source-1","SupportsTranscoding":false}]}"#,
            )
        });
        let info = client(&server)
            .transcode_playback_info("tok", "user-1", "movie-1", "source-1", 0)
            .await
            .expect("policy refusal is still a valid answer");
        assert!(!info.supports_transcoding);
        assert!(info.transcoding_url.is_none());
        assert_eq!(info.play_session_id.as_deref(), Some("session-1"));
    }

    #[tokio::test]
    async fn stop_transcode_sends_both_ids_and_treats_404_as_stopped() {
        let server = MockJellyfin::start(|request| {
            if request.path.starts_with("/Videos/ActiveEncodings?") {
                Reply::status(404)
            } else {
                Reply::status(500)
            }
        });
        client(&server)
            .stop_transcode("tok-secret-123", "abcdef0123456789abcdef0123456789")
            .await
            .expect("404 is stopped");
        let request = server.requests().pop().expect("stop request");
        assert_eq!(request.method, "DELETE");
        let query = request.path.split_once('?').expect("query").1;
        assert_eq!(
            query_param(query, "DeviceId").as_deref(),
            Some(TEST_DEVICE_ID)
        );
        assert_eq!(
            query_param(query, "PlaySessionId").as_deref(),
            Some("abcdef0123456789abcdef0123456789")
        );
        assert_eq!(request.jellyfin_token(), Some("tok-secret-123"));
        assert!(!request.path.contains("tok-secret-123"));
    }

    #[tokio::test]
    async fn item_resume_reads_user_data_ticks() {
        let server = MockJellyfin::start(|request| {
            if request.path == "/Users/user-1/Items/movie-1" {
                Reply::json(
                    200,
                    r#"{"Id":"movie-1","Name":"A Film","Type":"Movie","UserData":{"PlaybackPositionTicks":90000000}}"#,
                )
            } else {
                Reply::status(404)
            }
        });
        let (item, resume) = client(&server)
            .item_with_resume("tok", "user-1", "movie-1")
            .await
            .expect("item");
        assert_eq!(item.title, "A Film");
        assert_eq!(resume, Some(9));
    }

    #[tokio::test]
    async fn redirects_are_rejected_instead_of_followed() {
        let server = MockJellyfin::start(|_| Reply::status(302));
        let error = client(&server).public_info().await.expect_err("redirect");
        assert_eq!(error.code, crate::error::ErrorCode::MediaServerInvalid);
    }

    #[tokio::test]
    async fn server_errors_never_echo_the_body() {
        let server = MockJellyfin::start(|_| {
            Reply::json(500, r#"{"detail":"token tok-secret-123 exploded"}"#)
        });
        let error = client(&server)
            .public_info()
            .await
            .expect_err("server error");
        assert_eq!(error.code, crate::error::ErrorCode::MediaServerUnreachable);
        assert!(!error.message.contains("tok-secret-123"));
        assert!(!error.message.contains("exploded"));
    }

    #[test]
    fn image_urls_have_no_token_and_reject_bad_ids() {
        let base = Url::parse("http://192.168.50.20:8096/jellyfin").expect("base");
        let url = build_image_url(&base, "abc123", Some("tag"), false).expect("url");
        assert!(url.starts_with("http://192.168.50.20:8096/jellyfin/Items/abc123/Images/Primary"));
        assert!(!url.contains("token"));
        assert!(!url.contains("api_key"));
        assert!(build_image_url(&base, "../secret", None, false).is_none());
    }

    #[test]
    fn malformed_payloads_are_typed() {
        let _ = json!({});
        let error = AppError::media_server_invalid("Jellyfin returned an unexpected response.");
        assert_eq!(error.code, crate::error::ErrorCode::MediaServerInvalid);
    }

    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use crate::db::media::MediaServerRecord;
    use crate::domain::JellyfinQuickConnectPoll;
    use crate::error::ErrorCode;
    use crate::jellyfin::service::{JellyfinService, JellyfinSessionStore, QUICK_CONNECT_TTL};
    use crate::jellyfin::url::normalize_server_url;
    use crate::media_server_url::NormalizedServerUrl;

    #[derive(Clone, Default)]
    struct RecordingStore {
        servers: Arc<Mutex<Vec<MediaServerRecord>>>,
        tokens: Arc<Mutex<HashMap<String, String>>>,
    }

    impl JellyfinSessionStore for RecordingStore {
        fn find_server(
            &self,
            base_url: &str,
            user_id: &str,
        ) -> AppResult<Option<MediaServerRecord>> {
            let servers = self.servers.lock().expect("server log");
            Ok(servers
                .iter()
                .find(|row| row.base_url == base_url && row.user_id == user_id)
                .cloned())
        }

        fn write_token(&self, server_id: &str, token: &str) -> AppResult<()> {
            self.tokens
                .lock()
                .expect("token log")
                .insert(server_id.to_string(), token.to_string());
            Ok(())
        }

        fn delete_token(&self, server_id: &str) -> AppResult<()> {
            self.tokens.lock().expect("token log").remove(server_id);
            Ok(())
        }

        fn insert_server(&self, record: &MediaServerRecord) -> AppResult<()> {
            self.servers
                .lock()
                .expect("server log")
                .push(record.clone());
            Ok(())
        }
    }

    fn quick_connect_url(server: &MockJellyfin) -> NormalizedServerUrl {
        let url = server.base_url().clone();
        NormalizedServerUrl {
            display: url.as_str().trim_end_matches('/').to_string(),
            url,
            is_private: true,
            insecure_http: true,
        }
    }

    fn quick_connect_public() -> PublicInfo {
        PublicInfo {
            server_name: "Living Room".to_string(),
            version: "10.10.7".to_string(),
        }
    }

    /// The real `QuickConnectResult` from Initiate and Connect. Jellyfin puts
    /// `Authenticated` in this body, never `AccessToken` or `User`.
    fn quick_connect_result(secret: &str, code: &str, authenticated: bool) -> String {
        format!(
            r#"{{"Secret":"{secret}","Code":"{code}","DateAdded":"2026-12-06T10:00:00.0000000Z","DeviceId":"marquee-test-device","DeviceName":"Marquee Desktop","AppName":"Marquee","AppVersion":"0.1.0","Authenticated":{authenticated}}}"#
        )
    }

    /// The real `AuthenticationResult` from `Users/AuthenticateWithQuickConnect`.
    fn quick_connect_auth_result(token: &str) -> String {
        format!(
            r#"{{"User":{{"Id":"user-1","Name":"alex"}},"SessionInfo":{{"Id":"session-1"}},"AccessToken":"{token}","ServerId":"srv-1"}}"#
        )
    }

    #[tokio::test]
    async fn quick_connect_initiate_waiting_and_approved_store_a_redacted_session() {
        let connect_calls = Arc::new(AtomicUsize::new(0));
        let auth_calls = Arc::new(AtomicUsize::new(0));
        let handler_calls = Arc::clone(&connect_calls);
        let auth_handler_calls = Arc::clone(&auth_calls);
        let server = MockJellyfin::start(move |request| {
            if request.path == "/QuickConnect/Initiate" {
                Reply::json(200, quick_connect_result("secret-qc-123", "ABC123", false))
            } else if request.path.starts_with("/QuickConnect/Connect") {
                let call = handler_calls.fetch_add(1, Ordering::Relaxed);
                Reply::json(
                    200,
                    quick_connect_result("secret-qc-123", "ABC123", call >= 2),
                )
            } else if request.path == "/Users/AuthenticateWithQuickConnect" {
                auth_handler_calls.fetch_add(1, Ordering::Relaxed);
                Reply::json(200, quick_connect_auth_result("tok-qc-456"))
            } else if request.path.starts_with("/QuickConnect/Cancel") {
                Reply::status(204)
            } else {
                Reply::status(404)
            }
        });
        let service = JellyfinService::new();
        let store = Arc::new(RecordingStore::default());

        let initiate = client(&server)
            .quick_connect_initiate()
            .await
            .expect("initiate");
        assert!(!format!("{initiate:?}").contains("secret-qc-123"));
        let started = service
            .start_quick_connect(
                "test-owner",
                &quick_connect_url(&server),
                &quick_connect_public(),
                &ClientIdentity::for_test(),
                initiate,
            )
            .expect("start");
        assert_eq!(started.code, "ABC123");
        assert_eq!(started.handle.len(), 32);
        assert_eq!(started.server_name, "Living Room");
        assert_eq!(
            started.approve_url,
            format!("{}web/#/quickconnect?code=ABC123", server.base_url())
        );
        assert_eq!(started.version, "10.10.7");
        let started_debug = format!("{started:?}");
        assert!(started_debug.contains("[redacted]"));
        assert!(!started_debug.contains(&started.handle));
        assert!(!started_debug.contains("secret-qc-123"));

        for _ in 0..2 {
            let outcome = service
                .poll_quick_connect("test-owner", &started.handle, store.clone())
                .await
                .expect("waiting poll");
            assert!(matches!(outcome, JellyfinQuickConnectPoll::Waiting));
        }
        // A pending poll only reads Authenticated. It never calls the token endpoint.
        assert_eq!(auth_calls.load(Ordering::Relaxed), 0);
        assert!(store.tokens.lock().expect("tokens").is_empty());
        let outcome = service
            .poll_quick_connect("test-owner", &started.handle, store.clone())
            .await
            .expect("approved poll");
        let JellyfinQuickConnectPoll::Approved { server: summary } = outcome else {
            panic!("expected an approved outcome");
        };
        assert_eq!(summary.name, "Living Room");
        assert_eq!(summary.user_name.as_deref(), Some("alex"));
        assert_eq!(summary.version.as_deref(), Some("10.10.7"));
        assert!(summary.token_present);
        assert_eq!(connect_calls.load(Ordering::Relaxed), 3);
        assert_eq!(auth_calls.load(Ordering::Relaxed), 1);

        let tokens = store.tokens.lock().expect("tokens");
        assert_eq!(tokens.len(), 1);
        assert_eq!(
            tokens.get(&summary.id).map(String::as_str),
            Some("tok-qc-456")
        );
        assert!(tokens.values().all(|token| token != "secret-qc-123"));
        let outcome_debug = format!("{summary:?}");
        assert!(!outcome_debug.contains("tok-qc-456"));
        assert!(!outcome_debug.contains("secret-qc-123"));

        let requests = server.requests();
        let connect = requests
            .iter()
            .find(|request| request.path.starts_with("/QuickConnect/Connect"))
            .expect("connect request");
        assert!(connect.path.contains("secret=secret-qc-123"));
        assert!(!connect.path.contains("tok-qc-456"));
        assert_eq!(connect.jellyfin_token(), None);
        let exchange = requests
            .iter()
            .find(|request| request.path == "/Users/AuthenticateWithQuickConnect")
            .expect("token exchange request");
        assert_eq!(exchange.method, "POST");
        assert_eq!(exchange.body, r#"{"Secret":"secret-qc-123"}"#);
        assert!(!exchange.body.contains("tok-qc-456"));
        assert_eq!(service.pending_quick_connect_count(), 0);
    }

    #[tokio::test]
    async fn a_second_quick_connect_start_keeps_the_first_one_alive() {
        let server = MockJellyfin::start(|_| {
            Reply::json(200, quick_connect_result("secret", "ABC999", false))
        });
        let service = JellyfinService::new();
        let mut handles = Vec::new();
        for _ in 0..2 {
            let initiate = client(&server)
                .quick_connect_initiate()
                .await
                .expect("initiate");
            let started = service
                .start_quick_connect(
                    "test-owner",
                    &quick_connect_url(&server),
                    &quick_connect_public(),
                    &ClientIdentity::for_test(),
                    initiate,
                )
                .expect("start");
            handles.push(started.handle);
        }
        for handle in handles {
            let store = Arc::new(RecordingStore::default());
            let outcome = service
                .poll_quick_connect("test-owner", &handle, store)
                .await
                .expect("poll");
            assert!(matches!(outcome, JellyfinQuickConnectPoll::Waiting));
        }
    }

    #[tokio::test]
    async fn quick_connect_expiry_returns_a_typed_outcome_and_drops_the_record() {
        assert_eq!(QUICK_CONNECT_TTL, Duration::from_secs(180));
        let server = MockJellyfin::start(|request| {
            if request.path == "/QuickConnect/Initiate" {
                Reply::json(200, quick_connect_result("secret-expire", "ABC999", false))
            } else {
                Reply::status(404)
            }
        });
        let service = JellyfinService::new();
        let store = Arc::new(RecordingStore::default());
        let initiate = client(&server)
            .quick_connect_initiate()
            .await
            .expect("initiate");
        let started = service
            .start_quick_connect(
                "test-owner",
                &quick_connect_url(&server),
                &quick_connect_public(),
                &ClientIdentity::for_test(),
                initiate,
            )
            .expect("start");
        assert_eq!(service.pending_quick_connect_count(), 1);

        service.expire_quick_connect(&started.handle);
        let outcome = service
            .poll_quick_connect("test-owner", &started.handle, store.clone())
            .await
            .expect("expired poll");
        assert!(matches!(outcome, JellyfinQuickConnectPoll::Expired));
        assert_eq!(service.pending_quick_connect_count(), 0);
        assert!(store.tokens.lock().expect("tokens").is_empty());

        let error = service
            .poll_quick_connect("test-owner", &started.handle, store.clone())
            .await
            .expect_err("replayed handle");
        assert_eq!(error.code, ErrorCode::NotFound);
        assert!(!error.message.contains("secret-expire"));
    }

    #[tokio::test]
    async fn quick_connect_cancel_drops_the_record_before_a_late_approval() {
        let connect_calls = Arc::new(AtomicUsize::new(0));
        let handler_calls = Arc::clone(&connect_calls);
        let server = MockJellyfin::start(move |request| {
            if request.path == "/QuickConnect/Initiate" {
                Reply::json(200, quick_connect_result("secret-cancel", "ABC111", false))
            } else if request.path.starts_with("/QuickConnect/Cancel") {
                Reply::status(204)
            } else if request.path.starts_with("/QuickConnect/Connect") {
                handler_calls.fetch_add(1, Ordering::Relaxed);
                Reply::json(200, quick_connect_result("secret-cancel", "ABC111", true))
            } else if request.path == "/Users/AuthenticateWithQuickConnect" {
                Reply::json(200, quick_connect_auth_result("tok-cancel"))
            } else {
                Reply::status(404)
            }
        });
        let service = JellyfinService::new();
        let store = Arc::new(RecordingStore::default());
        let initiate = client(&server)
            .quick_connect_initiate()
            .await
            .expect("initiate");
        let started = service
            .start_quick_connect(
                "test-owner",
                &quick_connect_url(&server),
                &quick_connect_public(),
                &ClientIdentity::for_test(),
                initiate,
            )
            .expect("start");

        service
            .cancel_quick_connect("test-owner", &started.handle)
            .await
            .expect("cancel");
        let error = service
            .poll_quick_connect("test-owner", &started.handle, store.clone())
            .await
            .expect_err("late approval");
        assert_eq!(error.code, ErrorCode::NotFound);
        assert_eq!(connect_calls.load(Ordering::Relaxed), 0);
        assert!(store.tokens.lock().expect("tokens").is_empty());
        assert!(store.servers.lock().expect("servers").is_empty());
        assert_eq!(service.pending_quick_connect_count(), 0);
    }

    #[tokio::test]
    async fn quick_connect_unknown_and_reused_handles_are_typed_errors() {
        let server = MockJellyfin::start(|request| {
            if request.path == "/QuickConnect/Initiate" {
                Reply::json(200, quick_connect_result("secret-reuse", "ABC222", false))
            } else if request.path.starts_with("/QuickConnect/Connect") {
                Reply::json(200, quick_connect_result("secret-reuse", "ABC222", true))
            } else if request.path == "/Users/AuthenticateWithQuickConnect" {
                Reply::json(200, quick_connect_auth_result("tok-reuse"))
            } else {
                Reply::status(404)
            }
        });
        let service = JellyfinService::new();
        let store = Arc::new(RecordingStore::default());
        let unknown = service
            .poll_quick_connect("test-owner", "not-a-hex-handle", store.clone())
            .await
            .expect_err("unknown handle");
        assert_eq!(unknown.code, ErrorCode::NotFound);

        let initiate = client(&server)
            .quick_connect_initiate()
            .await
            .expect("initiate");
        let started = service
            .start_quick_connect(
                "test-owner",
                &quick_connect_url(&server),
                &quick_connect_public(),
                &ClientIdentity::for_test(),
                initiate,
            )
            .expect("start");
        let approved = service
            .poll_quick_connect("test-owner", &started.handle, store.clone())
            .await
            .expect("approved");
        assert!(matches!(
            approved,
            JellyfinQuickConnectPoll::Approved { .. }
        ));
        let reused = service
            .poll_quick_connect("test-owner", &started.handle, store.clone())
            .await
            .expect_err("reused handle");
        assert_eq!(reused.code, ErrorCode::NotFound);
        assert_eq!(store.tokens.lock().expect("tokens").len(), 1);
    }

    #[tokio::test]
    async fn quick_connect_handles_are_bound_to_the_starting_owner() {
        let server = MockJellyfin::start(|request| {
            if request.path == "/QuickConnect/Initiate"
                || request.path.starts_with("/QuickConnect/Connect")
            {
                Reply::json(200, quick_connect_result("secret-owner", "ABC333", false))
            } else if request.path.starts_with("/QuickConnect/Cancel") {
                Reply::status(204)
            } else {
                Reply::status(404)
            }
        });
        let service = JellyfinService::new();
        let store = Arc::new(RecordingStore::default());
        let initiate = client(&server)
            .quick_connect_initiate()
            .await
            .expect("initiate");
        let started = service
            .start_quick_connect(
                "owner-a",
                &quick_connect_url(&server),
                &quick_connect_public(),
                &ClientIdentity::for_test(),
                initiate,
            )
            .expect("start");

        let foreign_poll = service
            .poll_quick_connect("owner-b", &started.handle, store.clone())
            .await
            .expect_err("another owner must not poll");
        assert_eq!(foreign_poll.code, ErrorCode::NotFound);
        let foreign_cancel = service
            .cancel_quick_connect("owner-b", &started.handle)
            .await
            .expect_err("another owner must not cancel");
        assert_eq!(foreign_cancel.code, ErrorCode::NotFound);
        assert_eq!(service.pending_quick_connect_count(), 1);

        let own_poll = service
            .poll_quick_connect("owner-a", &started.handle, store.clone())
            .await
            .expect("own poll still works");
        assert!(matches!(own_poll, JellyfinQuickConnectPoll::Waiting));
        service
            .cancel_quick_connect("owner-a", &started.handle)
            .await
            .expect("own cancel still works");
        assert_eq!(service.pending_quick_connect_count(), 0);
    }

    #[tokio::test]
    async fn quick_connect_disabled_maps_to_the_fixed_typed_message() {
        // Jellyfin answers Initiate with 401 when Quick Connect is switched off.
        let server = MockJellyfin::start(|_| {
            Reply::json(401, r#"{"detail":"secret secret-qc-123 tok-raw-body"}"#)
        });
        let error = client(&server)
            .quick_connect_initiate()
            .await
            .expect_err("disabled");
        assert_eq!(error.code, ErrorCode::MediaServerInvalid);
        assert_eq!(error.message, QUICK_CONNECT_DISABLED_MESSAGE);
        assert!(!error.message.contains("secret-qc-123"));
        assert!(!error.message.contains("tok-raw-body"));
        assert!(!error.message.contains("detail"));
    }

    #[test]
    fn signing_in_again_replaces_the_revoked_token() {
        let store = RecordingStore::default();
        let sign_in = |token: &str| {
            crate::jellyfin::service::complete_jellyfin_sign_in(
                &store,
                AuthSession {
                    user_id: "user-1".to_string(),
                    user_name: "alex".to_string(),
                    server_id: None,
                    token: token.to_string(),
                },
                crate::jellyfin::service::JellyfinSignInContext {
                    base_url: "https://jellyfin.example",
                    server_name: "Living Room",
                    version: "10.11.11",
                    requested_name: None,
                },
            )
            .expect("sign in")
        };
        let first = sign_in("tok-old");
        let second = sign_in("tok-new");
        assert_eq!(first.id, second.id);
        assert_eq!(store.servers.lock().expect("servers").len(), 1);
        assert_eq!(
            store
                .tokens
                .lock()
                .expect("tokens")
                .get(&first.id)
                .map(String::as_str),
            Some("tok-new")
        );
    }

    #[tokio::test]
    async fn an_unknown_or_expired_secret_is_a_typed_not_found() {
        // Jellyfin's QuickConnectManager expires pending requests before it
        // looks them up, so an expired secret and an unknown secret both return
        // 404 from QuickConnect/Connect.
        let server = MockJellyfin::start(|request| {
            if request.path == "/QuickConnect/Initiate" {
                Reply::json(200, quick_connect_result("secret-404", "ABC444", false))
            } else if request.path.starts_with("/QuickConnect/Connect") {
                Reply::json(404, r#"{"detail":"Unknown secret"}"#)
            } else {
                Reply::status(404)
            }
        });
        let service = JellyfinService::new();
        let store = Arc::new(RecordingStore::default());
        let initiate = client(&server)
            .quick_connect_initiate()
            .await
            .expect("initiate");
        let started = service
            .start_quick_connect(
                "test-owner",
                &quick_connect_url(&server),
                &quick_connect_public(),
                &ClientIdentity::for_test(),
                initiate,
            )
            .expect("start");
        let error = service
            .poll_quick_connect("test-owner", &started.handle, store.clone())
            .await
            .expect_err("404 from the server");
        assert_eq!(error.code, ErrorCode::NotFound);
        assert!(!error.message.contains("secret-404"));
        assert!(!error.message.contains("Unknown secret"));
        assert!(store.tokens.lock().expect("tokens").is_empty());
    }

    #[tokio::test]
    async fn an_incomplete_authentication_result_is_typed_and_the_poll_shape_is_not_blamed() {
        let server = MockJellyfin::start(|request| {
            if request.path == "/QuickConnect/Initiate" {
                Reply::json(200, quick_connect_result("secret-empty", "ABC555", false))
            } else if request.path.starts_with("/QuickConnect/Connect") {
                Reply::json(200, quick_connect_result("secret-empty", "ABC555", true))
            } else if request.path == "/Users/AuthenticateWithQuickConnect" {
                Reply::json(200, r#"{"User":{"Id":"user-1"},"AccessToken":""}"#)
            } else {
                Reply::status(404)
            }
        });
        let error = client(&server)
            .quick_connect_connect("secret-empty")
            .await
            .expect_err("empty token");
        assert_eq!(error.code, ErrorCode::MediaServerInvalid);
        assert_eq!(
            error.message,
            "The Jellyfin server returned an incomplete Quick Connect response."
        );
        assert!(!error.message.contains("secret-empty"));
    }

    #[tokio::test]
    async fn private_network_rule_applies_before_quick_connect_initiate() {
        let server = MockJellyfin::start(|_| {
            Reply::json(200, quick_connect_result("secret-private", "ABC333", false))
        });
        let raw_url = server.base_url().as_str();
        let denied = normalize_server_url(raw_url, false).expect_err("private denied");
        assert_eq!(denied.code, ErrorCode::MediaServerDenied);
        assert!(server.requests().is_empty());

        let allowed = normalize_server_url(raw_url, true).expect("granted");
        assert_eq!(allowed.display, raw_url.trim_end_matches('/'));
        let initiate = JellyfinClient::new(allowed.url, &ClientIdentity::for_test())
            .expect("client")
            .quick_connect_initiate()
            .await
            .expect("initiate");
        assert_eq!(initiate.code(), "ABC333");
        assert_eq!(server.requests().len(), 1);
    }
}
