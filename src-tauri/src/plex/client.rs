use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::time::Duration;

use reqwest::header::ACCEPT;
use reqwest::{Client, Method, StatusCode, Url};

use crate::db::now_secs;
use crate::domain::{media_item_boundary_id, MediaItemDto};
use crate::error::{AppError, AppResult};

pub const TOKEN_HEADER: &str = "X-Plex-Token";
pub const CLIENT_ID: &str = "marquee-desktop";
pub const LIBRARY_IDENTIFIER: &str = "com.plexapp.plugins.library";
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ServerInfo {
    pub name: String,
    pub version: String,
    pub machine_id: String,
}

#[derive(Debug, Clone)]
pub struct PlexSection {
    pub key: String,
    pub title: String,
    pub section_type: String,
}

#[derive(Debug, Clone)]
pub struct RawPage {
    pub items: Vec<MediaItemDto>,
    pub total: i64,
}

#[derive(Debug, Clone)]
pub struct PlexPlaybackItem {
    pub rating_key: String,
    pub kind: String,
    pub title: String,
    pub grandparent_title: Option<String>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub year: Option<i64>,
    pub duration_ms: i64,
    pub view_offset_ms: i64,
    pub last_viewed_at: Option<i64>,
    pub view_count: i64,
    pub thumb: Option<String>,
    pub media: Vec<PlexPlaybackMedia>,
}

#[derive(Debug, Clone)]
pub struct PlexPlaybackMedia {
    pub id: String,
    pub container: String,
    pub duration_ms: i64,
    pub bitrate: Option<i64>,
    pub height: Option<i64>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub parts: Vec<PlexPlaybackPart>,
}

#[derive(Debug, Clone)]
pub struct PlexPlaybackPart {
    pub id: String,
    pub key: String,
    pub container: String,
    pub duration_ms: i64,
    pub streams: Vec<PlexPlaybackStream>,
}

#[derive(Debug, Clone, Default)]
pub struct PlexPlaybackStream {
    pub id: Option<String>,
    pub stream_type: Option<i64>,
    pub codec: Option<String>,
    pub language: Option<String>,
    pub language_tag: Option<String>,
    pub language_code: Option<String>,
    pub title: Option<String>,
    pub display_title: Option<String>,
    pub key: Option<String>,
    pub forced: bool,
    pub height: Option<i64>,
    pub bitrate: Option<i64>,
}

pub struct PlexClient {
    http: Client,
    base_url: Url,
    version: String,
    server_id: Option<String>,
}

impl PlexClient {
    pub fn new(base_url: Url, version: &str) -> AppResult<Self> {
        let http = crate::outbound::media_server(&base_url)?
            .user_agent(format!("Marquee/{version}"))
            .timeout(Duration::from_secs(15))
            .connect_timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .pool_max_idle_per_host(0)
            .gzip(true)
            .build()
            .map_err(|_| AppError::internal("The Plex network client could not start."))?;
        Ok(Self {
            http,
            base_url,
            version: version.to_string(),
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
        let joined = if path.is_empty() || path == "/" {
            format!("{prefix}/")
        } else {
            format!("{prefix}/{}", path.trim_start_matches('/'))
        };
        url.set_path(&joined);
        url.set_query(None);
        url.set_fragment(None);
        if url.host_str().is_none() {
            return Err(AppError::media_server_invalid(
                "The Plex server address is invalid.",
            ));
        }
        Ok(url)
    }

    pub async fn server_info(&self, token: &str) -> AppResult<ServerInfo> {
        let root = self.get_container(token, "", &[]).await?;
        let mut name = root
            .attr("friendlyName")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("Plex")
            .to_string();
        let mut version = root
            .attr("version")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or_default()
            .to_string();
        let mut machine_id = root
            .attr("machineIdentifier")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or_default()
            .to_string();

        if machine_id.is_empty() || version.is_empty() {
            let identity = self.get_container(token, "identity", &[]).await?;
            if machine_id.is_empty() {
                machine_id = identity
                    .attr("machineIdentifier")
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .unwrap_or_default()
                    .to_string();
            }
            if version.is_empty() {
                version = identity
                    .attr("version")
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .unwrap_or_default()
                    .to_string();
            }
            if name == "Plex" {
                if let Some(friendly) = identity
                    .attr("friendlyName")
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    name = friendly.to_string();
                }
            }
        }

        if machine_id.is_empty() {
            return Err(AppError::media_server_invalid(
                "Plex did not return a server identifier.",
            ));
        }

        Ok(ServerInfo {
            name,
            version,
            machine_id,
        })
    }

    pub async fn sections(&self, token: &str) -> AppResult<Vec<PlexSection>> {
        let container = self.get_container(token, "library/sections", &[]).await?;
        let mut sections = Vec::new();
        for node in container.children_named(&["Directory"]) {
            let Some(key) = node.attr("key").filter(|value| safe_rating_key(value)) else {
                continue;
            };
            let section_type = node.attr("type").unwrap_or_default().to_ascii_lowercase();
            if section_type != "movie" && section_type != "show" {
                continue;
            }
            let title = node
                .attr("title")
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or(if section_type == "movie" {
                    "Movies"
                } else {
                    "Shows"
                })
                .to_string();
            sections.push(PlexSection {
                key: key.to_string(),
                title,
                section_type,
            });
        }
        Ok(sections)
    }

    pub async fn section_items(
        &self,
        token: &str,
        section: &PlexSection,
        start: i64,
        limit: i64,
    ) -> AppResult<RawPage> {
        let key = safe_key(&section.key, "section")?;
        let path = format!("library/sections/{key}/all");
        let container = self
            .get_container(
                token,
                &path,
                &[
                    ("X-Plex-Container-Start", start.max(0).to_string()),
                    ("X-Plex-Container-Size", limit.clamp(1, 200).to_string()),
                ],
            )
            .await?;
        let total = container
            .attr_i64("totalSize")
            .or_else(|| container.attr_i64("size"))
            .unwrap_or(0);
        let fallback = if section.section_type == "show" {
            "series"
        } else {
            "movie"
        };
        // Plex names items Metadata in JSON and Video or Directory in XML.
        let items = container
            .children_named(&["Video", "Directory", "Metadata"])
            .into_iter()
            .filter_map(|node| self.map_item(node, fallback))
            .collect();
        Ok(RawPage { items, total })
    }

    /// Plex search returns hubs, each with Metadata or Directory items. Flatten
    /// the movie, show, season and episode hubs into one page and drop
    /// duplicates that appear in more than one hub.
    pub async fn search(&self, token: &str, query: &str, limit: i64) -> AppResult<RawPage> {
        let container = self
            .get_container(
                token,
                "hubs/search",
                &[
                    ("query", query.to_string()),
                    ("limit", limit.clamp(1, 100).to_string()),
                ],
            )
            .await?;
        let mut items = Vec::new();
        let mut seen = HashSet::new();
        for hub in container.children_named(&["Hub"]) {
            for node in hub.children_named(&["Metadata", "Directory", "Video"]) {
                if let Some(item) = self.map_item(node, "movie") {
                    if seen.insert(item.item_id.clone()) {
                        items.push(item);
                    }
                }
            }
        }
        let total = items.len() as i64;
        Ok(RawPage { items, total })
    }

    pub async fn metadata(&self, token: &str, rating_key: &str) -> AppResult<MediaItemDto> {
        let key = safe_key(rating_key, "item")?;
        let path = format!("library/metadata/{key}");
        let container = self.get_container(token, &path, &[]).await?;
        let node = container
            .children_named(&["Video", "Directory", "Metadata"])
            .into_iter()
            .next()
            .ok_or_else(|| AppError::media_server_invalid("The Plex item could not be read."))?;
        self.map_item(node, "movie")
            .ok_or_else(|| AppError::media_server_invalid("The Plex item could not be read."))
    }

    pub async fn children(
        &self,
        token: &str,
        rating_key: &str,
        fallback: &str,
    ) -> AppResult<Vec<MediaItemDto>> {
        let key = safe_key(rating_key, "item")?;
        let path = format!("library/metadata/{key}/children");
        let container = self.get_container(token, &path, &[]).await?;
        Ok(container
            .children_named(&["Video", "Directory", "Metadata"])
            .into_iter()
            .filter_map(|node| self.map_item(node, fallback))
            .collect())
    }

    pub async fn all_leaves(&self, token: &str, show_key: &str) -> AppResult<Vec<MediaItemDto>> {
        let key = safe_key(show_key, "item")?;
        let path = format!("library/metadata/{key}/allLeaves");
        let container = self.get_container(token, &path, &[]).await?;
        Ok(container
            .children_named(&["Video", "Directory", "Metadata"])
            .into_iter()
            .filter_map(|node| self.map_item(node, "episode"))
            .collect())
    }

    /// Read the full metadata tree for one item, including its Media, Part and
    /// Stream children. The playback plan chooses from this tree in Rust; the
    /// WebView never supplies a part path.
    pub async fn playback_metadata(
        &self,
        token: &str,
        rating_key: &str,
    ) -> AppResult<PlexPlaybackItem> {
        let key = safe_key(rating_key, "item")?;
        let path = format!("library/metadata/{key}");
        let container = self.get_container(token, &path, &[]).await?;
        let node = container
            .children_named(&["Video", "Directory", "Metadata"])
            .into_iter()
            .next()
            .ok_or_else(|| AppError::media_server_invalid("The Plex item could not be read."))?;
        playback_item(node)
            .ok_or_else(|| AppError::media_server_invalid("The Plex item could not be read."))
    }

    /// Ask Plex to start the universal HLS transcoder for one item. The
    /// returned playlist is discarded here; the loopback proxy fetches it again
    /// for the player. A burn-in request first asks the decision endpoint,
    /// which makes Plex select the image subtitle and add the overlay filter.
    /// A failed start becomes a typed transcode failure at the service
    /// boundary, never a fake play.
    pub async fn transcode_start_check(
        &self,
        token: &str,
        query: &[(&str, String)],
    ) -> AppResult<()> {
        let session_id = query
            .iter()
            .find(|(name, _)| *name == "session")
            .map(|(_, value)| value.as_str());
        if let Some(stream_id) = burn_in_stream_id(query) {
            self.transcode_decision_check(token, query, stream_id)
                .await?;
        } else {
            // Plex ties a start to a decision for the session identifier. A
            // fresh session id therefore needs a decision even without burn-in.
            self.get_container_with_session(
                token,
                "video/:/transcode/universal/decision",
                query,
                session_id,
            )
            .await?;
        }
        let mut url = self.endpoint("video/:/transcode/universal/start.m3u8")?;
        {
            let mut pairs = url.query_pairs_mut();
            for (name, value) in query {
                pairs.append_pair(name, value);
            }
        }
        let request_url = url.clone();
        let mut request = self
            .http
            .request(Method::GET, url)
            .header(ACCEPT, "*/*")
            .header("X-Plex-Client-Identifier", CLIENT_ID)
            .header("X-Plex-Product", "Marquee")
            .header("X-Plex-Version", &self.version)
            .header("X-Plex-Platform", "Windows")
            .header(TOKEN_HEADER, token);
        if let Some(session_id) = session_id {
            request = request.header("X-Plex-Session-Identifier", session_id);
        }
        let response = request.send().await.map_err(network_error)?;
        if response.status().is_redirection() {
            let Some(location) = response.headers().get(reqwest::header::LOCATION) else {
                return Err(AppError::media_playback_failed(
                    "Plex redirected the transcode without a target.",
                ));
            };
            let Ok(location) = location.to_str() else {
                return Err(AppError::media_playback_failed(
                    "Plex redirected the transcode to an invalid target.",
                ));
            };
            let Ok(next) = request_url.join(location) else {
                return Err(AppError::media_playback_failed(
                    "Plex redirected the transcode to an invalid target.",
                ));
            };
            let prefix = self.base_url.path().trim_end_matches('/');
            let session_path = format!("{prefix}/video/:/transcode/universal/session/");
            if next.scheme() != self.base_url.scheme()
                || next.host_str() != self.base_url.host_str()
                || next.port_or_known_default() != self.base_url.port_or_known_default()
                || !next.path().starts_with(&session_path)
            {
                return Err(AppError::media_playback_failed(
                    "Plex redirected the transcode outside its session.",
                ));
            }
            return Ok(());
        }
        if let Some(error) = status_error(response.status()) {
            return Err(error);
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_BODY_BYTES as u64)
        {
            return Err(AppError::media_playback_failed(
                "The Plex transcode playlist is too large.",
            ));
        }
        let bytes = response.bytes().await.map_err(network_error)?;
        if bytes.len() > MAX_BODY_BYTES {
            return Err(AppError::media_playback_failed(
                "The Plex transcode playlist is too large.",
            ));
        }
        let text = String::from_utf8_lossy(&bytes);
        if !text
            .trim_start_matches('\u{feff}')
            .trim_start()
            .starts_with("#EXTM3U")
        {
            return Err(AppError::media_playback_failed(
                "Plex did not return an HLS playlist for this file.",
            ));
        }
        Ok(())
    }

    /// Ask Plex what it would do for a burn-in query. Plex marks the selected
    /// image stream with `decision=burn` only after the part selection has been
    /// updated. That update is visible immediately in most cases, but a fast
    /// follow-up can still see the old part state, so retry briefly.
    async fn transcode_decision_check(
        &self,
        token: &str,
        query: &[(&str, String)],
        stream_id: &str,
    ) -> AppResult<()> {
        let session_id = query
            .iter()
            .find(|(name, _)| *name == "session")
            .map(|(_, value)| value.as_str());
        let mut last_error = None;
        for attempt in 0..4 {
            match self
                .transcode_decision_once(token, query, stream_id, session_id)
                .await
            {
                Ok(()) => return Ok(()),
                Err(error) => {
                    last_error = Some(error);
                    if attempt < 3 {
                        tokio::time::sleep(Duration::from_millis(150)).await;
                    }
                }
            }
        }
        Err(last_error.unwrap_or_else(|| {
            AppError::media_playback_failed("Plex did not select the image subtitle for burn-in.")
        }))
    }

    async fn transcode_decision_once(
        &self,
        token: &str,
        query: &[(&str, String)],
        stream_id: &str,
        session_id: Option<&str>,
    ) -> AppResult<()> {
        let decision = self
            .get_container_with_session(
                token,
                "video/:/transcode/universal/decision",
                query,
                session_id,
            )
            .await?;
        let burns = decision
            .children_named(&["Metadata"])
            .into_iter()
            .next()
            .and_then(|node| node.children_named(&["Media"]).into_iter().next())
            .and_then(|media| media.children_named(&["Part"]).into_iter().next())
            .and_then(|part| {
                part.children_named(&["Stream"]).into_iter().find(|stream| {
                    stream.attr_i64("streamType") == Some(3) && stream.attr("id") == Some(stream_id)
                })
            })
            .and_then(|stream| stream.attr("decision"))
            .is_some_and(|decision| decision.eq_ignore_ascii_case("burn"));
        if burns {
            Ok(())
        } else {
            Err(AppError::media_playback_failed(
                "Plex did not select the image subtitle for burn-in.",
            ))
        }
    }

    /// Persist the selected subtitle on one media part. Plex reads this state
    /// when it decides how to transcode. `None` clears the selection.
    pub async fn set_part_subtitle(
        &self,
        token: &str,
        part_id: &str,
        stream_id: Option<&str>,
    ) -> AppResult<()> {
        let part_id = safe_key(part_id, "part")?;
        let stream_id = stream_id.unwrap_or("0");
        if stream_id != "0" && !safe_burn_in_stream_id(stream_id) {
            return Err(AppError::media_playback_rejected(
                "The Plex subtitle stream id is not valid.",
            ));
        }
        let mut url = self.endpoint(&format!("library/parts/{part_id}"))?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("subtitleStreamID", stream_id);
            pairs.append_pair("allParts", "1");
        }
        let request = self
            .http
            .request(Method::PUT, url)
            .header(ACCEPT, "application/json")
            .header("X-Plex-Client-Identifier", CLIENT_ID)
            .header("X-Plex-Product", "Marquee")
            .header("X-Plex-Version", &self.version)
            .header("X-Plex-Platform", "Windows")
            .header(TOKEN_HEADER, token);
        let response = request.send().await.map_err(network_error)?;
        if let Some(error) = status_error(response.status()) {
            return Err(error);
        }
        Ok(())
    }

    /// Stop one universal transcode session. Plex returns 404 when the session
    /// has already ended, which is a successful stop from the app's view.
    pub async fn stop_transcode(&self, token: &str, session_id: &str) -> AppResult<()> {
        if !safe_transcode_session(session_id) {
            return Err(AppError::media_playback_rejected(
                "The Plex transcode session id is not valid.",
            ));
        }
        let mut url = self.endpoint("video/:/transcode/universal/stop")?;
        url.query_pairs_mut().append_pair("session", session_id);
        let request = self
            .http
            .request(Method::GET, url)
            .header(ACCEPT, "*/*")
            .header("X-Plex-Client-Identifier", CLIENT_ID)
            .header("X-Plex-Product", "Marquee")
            .header("X-Plex-Version", &self.version)
            .header("X-Plex-Platform", "Windows")
            .header("X-Plex-Session-Identifier", session_id)
            .header(TOKEN_HEADER, token);
        let response = request.send().await.map_err(network_error)?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(());
        }
        if let Some(error) = status_error(response.status()) {
            return Err(error);
        }
        Ok(())
    }

    /// Report playback state to the Plex timeline. Time values are
    /// milliseconds. The token travels only in the header.
    pub async fn report_timeline(
        &self,
        token: &str,
        rating_key: &str,
        state: &str,
        position_sec: i64,
        duration_sec: i64,
    ) -> AppResult<()> {
        let key = safe_key(rating_key, "item")?;
        if !matches!(state, "playing" | "paused" | "stopped") {
            return Err(AppError::media_playback_rejected(
                "The Plex playback state is not valid.",
            ));
        }
        let query = vec![
            ("ratingKey", key.to_string()),
            ("key", format!("/library/metadata/{key}")),
            ("state", state.to_string()),
            ("time", position_sec.max(0).saturating_mul(1000).to_string()),
            (
                "duration",
                duration_sec.max(0).saturating_mul(1000).to_string(),
            ),
            ("identifier", LIBRARY_IDENTIFIER.to_string()),
        ];
        self.send_ok(token, ":/timeline", &query).await
    }

    /// Mark an item watched in Plex after a completed direct-play session.
    pub async fn scrobble(&self, token: &str, rating_key: &str) -> AppResult<()> {
        let key = safe_key(rating_key, "item")?;
        let query = vec![
            ("identifier", LIBRARY_IDENTIFIER.to_string()),
            ("key", key.to_string()),
        ];
        self.send_ok(token, ":/scrobble", &query).await
    }

    async fn get_container(
        &self,
        token: &str,
        path: &str,
        query: &[(&str, String)],
    ) -> AppResult<Container> {
        self.get_container_with_session(token, path, query, None)
            .await
    }

    async fn get_container_with_session(
        &self,
        token: &str,
        path: &str,
        query: &[(&str, String)],
        session_id: Option<&str>,
    ) -> AppResult<Container> {
        let mut url = self.endpoint(path)?;
        if !query.is_empty() {
            let mut pairs = url.query_pairs_mut();
            for (name, value) in query {
                pairs.append_pair(name, value);
            }
        }
        let mut request = self
            .http
            .request(Method::GET, url)
            .header(ACCEPT, "application/json")
            .header("X-Plex-Client-Identifier", CLIENT_ID)
            .header("X-Plex-Product", "Marquee")
            .header("X-Plex-Version", &self.version)
            .header("X-Plex-Platform", "Windows")
            .header(TOKEN_HEADER, token);
        if let Some(session_id) = session_id {
            request = request.header("X-Plex-Session-Identifier", session_id);
        }
        let response = request.send().await.map_err(network_error)?;
        let status = response.status();
        if let Some(error) = status_error(status) {
            return Err(error);
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_BODY_BYTES as u64)
        {
            return Err(AppError::media_server_invalid(
                "The Plex response is too large.",
            ));
        }
        let bytes = response.bytes().await.map_err(network_error)?;
        if bytes.len() > MAX_BODY_BYTES {
            return Err(AppError::media_server_invalid(
                "The Plex response is too large.",
            ));
        }
        let text = String::from_utf8(bytes.to_vec())
            .map_err(|_| AppError::media_server_invalid("Plex returned an unexpected response."))?;
        parse_container(&text)
    }

    async fn send_ok(&self, token: &str, path: &str, query: &[(&str, String)]) -> AppResult<()> {
        let mut url = self.endpoint(path)?;
        if !query.is_empty() {
            let mut pairs = url.query_pairs_mut();
            for (name, value) in query {
                pairs.append_pair(name, value);
            }
        }
        let request = self
            .http
            .request(Method::GET, url)
            .header(ACCEPT, "application/json")
            .header("X-Plex-Client-Identifier", CLIENT_ID)
            .header("X-Plex-Product", "Marquee")
            .header("X-Plex-Version", &self.version)
            .header(TOKEN_HEADER, token);
        let response = request.send().await.map_err(network_error)?;
        if let Some(error) = status_error(response.status()) {
            return Err(error);
        }
        Ok(())
    }

    fn server_id(&self) -> &str {
        self.server_id.as_deref().unwrap_or("unknown")
    }

    fn map_item(&self, node: &Container, fallback_kind: &str) -> Option<MediaItemDto> {
        let rating_key = rating_key_from(node)?;
        if let Some(node_type) = node.attr("type").map(str::to_ascii_lowercase) {
            if !matches!(node_type.as_str(), "movie" | "show" | "season" | "episode") {
                return None;
            }
        }
        let kind = map_kind(node.attr("type"), fallback_kind);
        let title = node
            .attr("title")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("Untitled")
            .to_string();
        let year = node.attr_i64("year").filter(|value| *value > 0);
        let overview = node
            .attr("summary")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let runtime_sec = node
            .attr_i64("duration")
            .filter(|value| *value > 0)
            .map(|millis| millis / 1000)
            .filter(|seconds| *seconds > 0);
        let parent_id = node
            .attr("parentRatingKey")
            .filter(|value| safe_rating_key(value))
            .map(str::to_string);
        let series_id = match kind.as_str() {
            "episode" => node
                .attr("grandparentRatingKey")
                .filter(|value| safe_rating_key(value)),
            "season" => node
                .attr("parentRatingKey")
                .filter(|value| safe_rating_key(value)),
            _ => None,
        }
        .map(str::to_string);
        let season = match kind.as_str() {
            "season" => node.attr_i64("index"),
            "episode" => node.attr_i64("parentIndex"),
            _ => None,
        };
        let episode = if kind == "episode" {
            node.attr_i64("index")
        } else {
            None
        };
        let played_percent = played_percent(node, kind.as_str());
        let thumb = node.attr("thumb");
        let art = node.attr("art");
        let poster_url = build_image_url(&self.base_url, &rating_key, thumb, 300);
        let backdrop_url = if kind == "episode" {
            build_image_url(&self.base_url, &rating_key, thumb, 480)
        } else {
            build_image_url(&self.base_url, &rating_key, art, 1280)
        };

        Some(MediaItemDto {
            id: media_item_boundary_id("plex", self.server_id(), &rating_key),
            server_id: self.server_id().to_string(),
            item_id: rating_key,
            kind,
            title,
            year,
            overview,
            poster_url,
            backdrop_url,
            runtime_sec,
            parent_id,
            series_id,
            season,
            episode,
            played_percent,
            library_type: None,
            last_synced_at: now_secs(),
        })
    }
}

impl fmt::Debug for PlexClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PlexClient")
            .field("host", &self.base_url.host_str())
            .field("version", &self.version)
            .field("server_id", &self.server_id)
            .field("token", &"[redacted]")
            .finish()
    }
}

fn map_kind(kind: Option<&str>, fallback: &str) -> String {
    match kind.unwrap_or_default().to_ascii_lowercase().as_str() {
        "movie" => "movie",
        "show" => "series",
        "season" => "season",
        "episode" => "episode",
        _ => fallback,
    }
    .to_string()
}

fn playback_item(node: &Container) -> Option<PlexPlaybackItem> {
    let rating_key = rating_key_from(node)?;
    let media = node
        .children_named(&["Media"])
        .into_iter()
        .map(playback_media)
        .collect();
    Some(PlexPlaybackItem {
        rating_key,
        kind: node.attr("type").unwrap_or("movie").to_ascii_lowercase(),
        title: node
            .attr("title")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("Untitled")
            .to_string(),
        grandparent_title: node
            .attr("grandparentTitle")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
        season: node.attr_i64("parentIndex"),
        episode: node.attr_i64("index"),
        year: node.attr_i64("year").filter(|value| *value > 0),
        duration_ms: node.attr_i64("duration").unwrap_or(0).max(0),
        view_offset_ms: node.attr_i64("viewOffset").unwrap_or(0).max(0),
        last_viewed_at: node.attr_i64("lastViewedAt").filter(|value| *value > 0),
        view_count: node.attr_i64("viewCount").unwrap_or(0).max(0),
        thumb: node.attr("thumb").map(str::to_string),
        media,
    })
}

fn playback_media(node: &Container) -> PlexPlaybackMedia {
    PlexPlaybackMedia {
        id: node
            .attr("id")
            .filter(|value| safe_rating_key(value))
            .unwrap_or_default()
            .to_string(),
        container: node.attr("container").unwrap_or_default().to_string(),
        duration_ms: node.attr_i64("duration").unwrap_or(0).max(0),
        bitrate: node.attr_i64("bitrate").filter(|value| *value > 0),
        height: node.attr_i64("height").filter(|value| *value > 0),
        video_codec: node
            .attr("videoCodec")
            .map(str::to_string)
            .filter(|value| !value.is_empty()),
        audio_codec: node
            .attr("audioCodec")
            .map(str::to_string)
            .filter(|value| !value.is_empty()),
        parts: node
            .children_named(&["Part"])
            .into_iter()
            .map(playback_part)
            .collect(),
    }
}

fn playback_part(node: &Container) -> PlexPlaybackPart {
    PlexPlaybackPart {
        id: node
            .attr("id")
            .filter(|value| safe_rating_key(value))
            .unwrap_or_default()
            .to_string(),
        key: node.attr("key").unwrap_or_default().to_string(),
        container: node.attr("container").unwrap_or_default().to_string(),
        duration_ms: node.attr_i64("duration").unwrap_or(0).max(0),
        streams: node
            .children_named(&["Stream"])
            .into_iter()
            .map(|stream| PlexPlaybackStream {
                id: stream
                    .attr("id")
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string),
                stream_type: stream.attr_i64("streamType"),
                codec: stream
                    .attr("codec")
                    .map(str::to_string)
                    .filter(|value| !value.is_empty()),
                language: stream
                    .attr("language")
                    .map(str::to_string)
                    .filter(|value| !value.is_empty()),
                language_tag: stream
                    .attr("languageTag")
                    .map(str::to_string)
                    .filter(|value| !value.is_empty()),
                language_code: stream
                    .attr("languageCode")
                    .map(str::to_string)
                    .filter(|value| !value.is_empty()),
                title: stream
                    .attr("title")
                    .map(str::to_string)
                    .filter(|value| !value.is_empty()),
                display_title: stream
                    .attr("displayTitle")
                    .map(str::to_string)
                    .filter(|value| !value.is_empty()),
                key: stream
                    .attr("key")
                    .map(str::to_string)
                    .filter(|value| !value.is_empty()),
                forced: stream_bool(stream, "forced"),
                height: stream.attr_i64("height").filter(|value| *value > 0),
                bitrate: stream.attr_i64("bitrate").filter(|value| *value > 0),
            })
            .collect(),
    }
}

fn stream_bool(node: &Container, name: &str) -> bool {
    node.attr(name)
        .is_some_and(|value| value.eq_ignore_ascii_case("true") || value == "1")
}

fn played_percent(node: &Container, kind: &str) -> Option<f64> {
    let duration = node.attr_i64("duration").filter(|value| *value > 0);
    let offset = node.attr_i64("viewOffset").filter(|value| *value >= 0);
    if let (Some(duration), Some(offset)) = (duration, offset) {
        if offset > 0 {
            return Some(((offset as f64 / duration as f64) * 100.0).clamp(0.0, 100.0));
        }
    }
    if node.attr_i64("viewCount").unwrap_or(0) > 0 {
        return Some(100.0);
    }
    if matches!(kind, "series" | "season") {
        let viewed = node.attr_i64("viewedLeafCount").unwrap_or(0);
        let leaves = node.attr_i64("leafCount").unwrap_or(0);
        if leaves > 0 && viewed > 0 {
            return Some(((viewed as f64 / leaves as f64) * 100.0).clamp(0.0, 100.0));
        }
    }
    None
}

fn rating_key_from(node: &Container) -> Option<String> {
    if let Some(value) = node
        .attr("ratingKey")
        .filter(|value| safe_rating_key(value))
    {
        return Some(value.to_string());
    }
    let key = node.attr("key")?;
    let rest = key.strip_prefix("/library/metadata/")?;
    let candidate = rest.split('/').next()?;
    safe_rating_key(candidate).then(|| candidate.to_string())
}

pub fn safe_rating_key(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
}

/// Transcode session ids are generated by Marquee as 32 hex characters. The
/// proxy and the stop command accept only this shape.
pub fn safe_transcode_session(value: &str) -> bool {
    (16..=64).contains(&value.len())
        && value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
}

/// A Plex subtitle stream id used for burn-in. Plex ids are positive integers;
/// keep the value numeric and bounded before it reaches the transcode query.
pub fn safe_burn_in_stream_id(value: &str) -> bool {
    let value = value.trim();
    !value.is_empty()
        && value.len() <= 10
        && value.bytes().all(|byte| byte.is_ascii_digit())
        && value
            .parse::<i64>()
            .is_ok_and(|id| (1..=2_147_483_647).contains(&id))
}

/// The Plex universal transcoder query. `path` is the item metadata path, not a
/// file path. The token is never part of this query; it travels in the header.
#[allow(clippy::too_many_arguments)]
pub fn transcode_query(
    rating_key: &str,
    session_id: &str,
    offset_sec: i64,
    media_index: usize,
    part_index: usize,
    burn_in_stream_id: Option<&str>,
) -> AppResult<Vec<(&'static str, String)>> {
    let key = safe_key(rating_key, "item")?;
    if !safe_transcode_session(session_id) {
        return Err(AppError::media_playback_rejected(
            "The Plex transcode session id is not valid.",
        ));
    }
    if media_index > 999 || part_index > 999 {
        return Err(AppError::media_playback_rejected(
            "The Plex media or part index is not valid.",
        ));
    }
    let mut query = vec![
        ("path", format!("/library/metadata/{key}")),
        ("mediaIndex", media_index.to_string()),
        ("partIndex", part_index.to_string()),
        ("protocol", "hls".to_string()),
        ("directPlay", "0".to_string()),
        ("directStream", "1".to_string()),
        ("fastSeek", "1".to_string()),
        ("copyts", "1".to_string()),
        ("session", session_id.to_string()),
    ];
    if let Some(stream_id) = burn_in_stream_id {
        if !safe_burn_in_stream_id(stream_id) {
            return Err(AppError::media_playback_rejected(
                "The Plex subtitle stream id is not valid.",
            ));
        }
        query.push(("subtitles", "burn".to_string()));
        query.push(("subtitleStreamID", stream_id.trim().to_string()));
    } else {
        // Keep a stale selected image track from turning a normal HLS plan into
        // a burn-in. Text tracks are fetched separately by the player.
        query.push(("subtitles", "none".to_string()));
    }
    if offset_sec > 0 {
        query.push(("offset", offset_sec.clamp(0, 100 * 60 * 60).to_string()));
    }
    Ok(query)
}

fn burn_in_stream_id<'a>(query: &'a [(&str, String)]) -> Option<&'a str> {
    let burn = query
        .iter()
        .any(|(name, value)| *name == "subtitles" && value == "burn");
    if !burn {
        return None;
    }
    query
        .iter()
        .find(|(name, _)| *name == "subtitleStreamID")
        .map(|(_, value)| value.as_str())
}

fn safe_key<'a>(value: &'a str, label: &str) -> AppResult<&'a str> {
    if !safe_rating_key(value) {
        return Err(AppError::media_server_invalid(format!(
            "The Plex {label} id is invalid."
        )));
    }
    Ok(value)
}

/// Plex serves artwork from `/library/metadata/<ratingKey>/thumb` and
/// `/library/metadata/<ratingKey>/art`, optionally with a timestamp segment.
/// The loopback proxy accepts only this shape for a Plex session.
pub fn plex_image_path_allowed(path: &str) -> bool {
    let path = path.trim_start_matches('/');
    if path.contains('\\')
        || path.contains("%2e")
        || path.contains("%2f")
        || path.contains("%5c")
        || path
            .split('/')
            .any(|segment| segment == ".." || segment == ".")
    {
        return false;
    }
    let segments: Vec<&str> = path.split('/').collect();
    if segments.len() != 4 && segments.len() != 5 {
        return false;
    }
    if segments[0] != "library" || segments[1] != "metadata" || !safe_rating_key(segments[2]) {
        return false;
    }
    if segments[3] != "thumb" && segments[3] != "art" {
        return false;
    }
    segments.get(4).is_none_or(|value| {
        !value.is_empty() && value.chars().all(|character| character.is_ascii_digit())
    })
}

/// Plex serves a direct media part from `/library/parts/<id>/<file>` or
/// `/library/parts/<id>/<timestamp>/<file>`. The loopback proxy accepts only
/// that shape. `..`, encoded separators, another id or a query string is
/// rejected before a request is built.
pub fn plex_media_path_allowed(path: &str) -> bool {
    let path = path.trim_start_matches('/');
    if path.is_empty()
        || path.contains('\\')
        || path.contains('?')
        || path.contains('#')
        || path.chars().any(|character| character.is_control())
    {
        return false;
    }
    let lower = path.to_ascii_lowercase();
    if lower.contains("%2e")
        || lower.contains("%2f")
        || lower.contains("%5c")
        || lower.contains("%00")
    {
        return false;
    }
    if path
        .split('/')
        .any(|segment| segment == ".." || segment == ".")
    {
        return false;
    }
    let segments: Vec<&str> = path.split('/').collect();
    if segments.len() != 4 && segments.len() != 5 {
        return false;
    }
    if segments[0] != "library" || segments[1] != "parts" || !safe_rating_key(segments[2]) {
        return false;
    }
    let mut rest = &segments[3..];
    if rest.len() == 2 {
        let timestamp = rest[0];
        if timestamp.is_empty()
            || !timestamp
                .chars()
                .all(|character| character.is_ascii_digit())
        {
            return false;
        }
        rest = &rest[1..];
    }
    let Some(filename) = rest.first() else {
        return false;
    };
    if filename.is_empty()
        || !filename.chars().all(|character| {
            character.is_ascii_graphic()
                && !matches!(character, '/' | '\\' | '?' | '#' | '"' | '<' | '>')
        })
    {
        return false;
    }
    let extension = filename
        .rsplit_once('.')
        .map(|(_, value)| value.to_ascii_lowercase());
    // MKV is a direct part the native player decodes. The WebView never gets
    // it as a `<video>` source, but the loopback proxy may serve the bytes.
    matches!(extension.as_deref(), Some("mp4" | "m4v" | "webm" | "mkv"))
}

/// Plex serves a text subtitle from `/library/streams/<id>`. The loopback proxy
/// accepts only that shape and converts the SRT body to WebVTT before the
/// WebView sees it.
pub fn plex_subtitle_path_allowed(path: &str) -> bool {
    let path = path.trim_start_matches('/');
    if path.is_empty()
        || path.contains('\\')
        || path.contains('?')
        || path.contains('#')
        || path.chars().any(|character| character.is_control())
    {
        return false;
    }
    let lower = path.to_ascii_lowercase();
    if lower.contains("%2e")
        || lower.contains("%2f")
        || lower.contains("%5c")
        || lower.contains("%00")
    {
        return false;
    }
    if path
        .split('/')
        .any(|segment| segment == ".." || segment == ".")
    {
        return false;
    }
    let segments: Vec<&str> = path.split('/').collect();
    segments.len() == 3
        && segments[0] == "library"
        && segments[1] == "streams"
        && safe_rating_key(segments[2])
}

/// The Plex web item page for one stored server. The token is never part of
/// this link; the browser signs in separately.
pub fn plex_web_url(base_url: &str, machine_id: &str, rating_key: &str) -> AppResult<String> {
    if !safe_rating_key(machine_id) {
        return Err(AppError::media_server_invalid(
            "The stored Plex server identifier is invalid.",
        ));
    }
    if !safe_rating_key(rating_key) {
        return Err(AppError::media_server_invalid(
            "The Plex item id is invalid.",
        ));
    }
    let base = base_url.trim_end_matches('/');
    if base.is_empty() || base.contains('?') || base.contains('#') {
        return Err(AppError::media_server_invalid(
            "The stored Plex address is invalid.",
        ));
    }
    Ok(format!(
        "{base}/web/index.html#!/server/{machine_id}/details?key=%2Flibrary%2Fmetadata%2F{rating_key}"
    ))
}

pub fn build_image_url(
    base_url: &Url,
    rating_key: &str,
    candidate: Option<&str>,
    width: u32,
) -> Option<String> {
    if !safe_rating_key(rating_key) {
        return None;
    }
    let candidate = candidate.map(|value| value.trim()).filter(|value| {
        let relative = value.trim_start_matches('/');
        plex_image_path_allowed(relative)
            && relative
                .split('/')
                .nth(2)
                .is_some_and(|key| key == rating_key)
    });
    let path = candidate
        .map(|value| value.trim_start_matches('/').to_string())
        .unwrap_or_else(|| format!("library/metadata/{rating_key}/thumb"));
    let prefix = base_url.path().trim_end_matches('/');
    let mut url = base_url.clone();
    url.set_path(&format!("{prefix}/{path}"));
    url.set_query(None);
    url.set_fragment(None);
    url.query_pairs_mut()
        .append_pair("width", &width.clamp(64, 1920).to_string());
    Some(url.to_string())
}

pub fn section_item(server_id: &str, section: &PlexSection) -> MediaItemDto {
    MediaItemDto {
        id: media_item_boundary_id("plex", server_id, &section.key),
        server_id: server_id.to_string(),
        item_id: section.key.clone(),
        kind: "view".to_string(),
        title: section.title.clone(),
        year: None,
        overview: None,
        poster_url: None,
        backdrop_url: None,
        runtime_sec: None,
        parent_id: None,
        series_id: None,
        season: None,
        episode: None,
        played_percent: None,
        library_type: Some(section.section_type.clone()),
        last_synced_at: now_secs(),
    }
}

fn network_error(error: reqwest::Error) -> AppError {
    if let Some(refused) = crate::outbound::refusal(&error) {
        refused
    } else if error.is_timeout() {
        AppError::media_server_unreachable("The Plex server did not answer in time.")
    } else if error.is_connect() {
        AppError::media_server_unreachable(
            "Marquee cannot reach the Plex server. Check the address and the network.",
        )
    } else {
        AppError::media_server_unreachable("The Plex request failed.")
    }
}

fn status_error(status: StatusCode) -> Option<AppError> {
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return Some(AppError::media_server_auth(
            "Plex rejected the token. Check the Plex token and connect again.",
        ));
    }
    if status == StatusCode::NOT_FOUND {
        return Some(AppError::media_server_invalid(
            "The Plex server has no record for that item.",
        ));
    }
    if status == StatusCode::TOO_MANY_REQUESTS {
        return Some(AppError::media_server_unreachable(
            "Plex is busy. Try again shortly.",
        ));
    }
    if status.is_server_error() {
        return Some(AppError::media_server_unreachable(
            "The Plex server could not complete the request.",
        ));
    }
    if status.is_redirection() {
        return Some(AppError::media_server_invalid(
            "The Plex server redirected the request. Use the final server address.",
        ));
    }
    if !status.is_success() {
        return Some(AppError::media_server_invalid(
            "The Plex server rejected the request.",
        ));
    }
    None
}

#[derive(Debug, Clone, Default)]
struct Container {
    tag: String,
    attrs: BTreeMap<String, String>,
    children: Vec<Container>,
}

impl Container {
    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn attr_i64(&self, name: &str) -> Option<i64> {
        self.attr(name)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .and_then(|value| value.parse::<i64>().ok())
    }

    fn children_named(&self, names: &[&str]) -> Vec<&Container> {
        self.children
            .iter()
            .filter(|child| {
                names
                    .iter()
                    .any(|name| child.tag.eq_ignore_ascii_case(name))
            })
            .collect()
    }
}

#[derive(Debug, Clone, Default)]
struct ContainerNode {
    tag: String,
    attrs: BTreeMap<String, String>,
    children: Vec<ContainerNode>,
}

impl From<ContainerNode> for Container {
    fn from(node: ContainerNode) -> Self {
        Self {
            tag: node.tag,
            attrs: node.attrs,
            children: node.children.into_iter().map(Container::from).collect(),
        }
    }
}

fn parse_container(text: &str) -> AppResult<Container> {
    let trimmed = text.trim().trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Err(AppError::media_server_invalid(
            "Plex returned an empty response.",
        ));
    }
    let node = if trimmed.starts_with('<') {
        parse_xml(trimmed)?
    } else {
        parse_json(trimmed)?
    };
    if !node.tag.eq_ignore_ascii_case("MediaContainer") {
        return Err(AppError::media_server_invalid(
            "Plex returned an unexpected response.",
        ));
    }
    Ok(Container::from(node))
}

fn parse_json(text: &str) -> AppResult<ContainerNode> {
    let value: serde_json::Value = serde_json::from_str(text)
        .map_err(|_| AppError::media_server_invalid("Plex returned an unexpected response."))?;
    let container = value
        .get("MediaContainer")
        .or_else(|| value.get("mediaContainer"))
        .ok_or_else(|| AppError::media_server_invalid("Plex returned an unexpected response."))?;
    json_node("MediaContainer", container)
        .ok_or_else(|| AppError::media_server_invalid("Plex returned an unexpected response."))
}

fn json_node(tag: &str, value: &serde_json::Value) -> Option<ContainerNode> {
    let object = value.as_object()?;
    let mut node = ContainerNode {
        tag: tag.to_string(),
        ..ContainerNode::default()
    };
    for (key, value) in object {
        match value {
            serde_json::Value::Array(items) => {
                for item in items {
                    if let Some(child) = json_node(key, item) {
                        node.children.push(child);
                    }
                }
            }
            serde_json::Value::Object(_) => {
                if let Some(child) = json_node(key, value) {
                    node.children.push(child);
                }
            }
            serde_json::Value::String(value) => {
                node.attrs.insert(key.clone(), value.clone());
            }
            serde_json::Value::Number(value) => {
                node.attrs.insert(key.clone(), value.to_string());
            }
            serde_json::Value::Bool(value) => {
                node.attrs.insert(key.clone(), value.to_string());
            }
            serde_json::Value::Null => {}
        }
    }
    Some(node)
}

fn parse_xml(text: &str) -> AppResult<ContainerNode> {
    let document = roxmltree::Document::parse(text)
        .map_err(|_| AppError::media_server_invalid("Plex returned an unexpected response."))?;
    let root = document.root_element();
    if !root
        .tag_name()
        .name()
        .eq_ignore_ascii_case("MediaContainer")
    {
        return Err(AppError::media_server_invalid(
            "Plex returned an unexpected response.",
        ));
    }
    Ok(xml_node(root))
}

fn xml_node(element: roxmltree::Node<'_, '_>) -> ContainerNode {
    ContainerNode {
        tag: element.tag_name().name().to_string(),
        attrs: element
            .attributes()
            .map(|attribute| (attribute.name().to_string(), attribute.value().to_string()))
            .collect(),
        children: element
            .children()
            .filter(|child| child.is_element())
            .map(xml_node)
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jellyfin::mock::{MockJellyfin, Reply};

    fn client(server: &MockJellyfin) -> PlexClient {
        PlexClient::new(server.base_url().clone(), "0.67.0")
            .expect("client")
            .for_server("px_test")
    }

    #[tokio::test]
    async fn reads_server_info_and_keeps_the_token_in_the_header() {
        let server = MockJellyfin::start(|request| {
            if request.path == "/" {
                Reply::json(
                    200,
                    r#"{"MediaContainer":{"friendlyName":"Living Room Plex","version":"1.41.4.9393","machineIdentifier":"machine-1"}}"#,
                )
            } else {
                Reply::status(404)
            }
        });
        let info = client(&server)
            .server_info("plex-secret-123")
            .await
            .expect("info");
        assert_eq!(info.name, "Living Room Plex");
        assert_eq!(info.version, "1.41.4.9393");
        assert_eq!(info.machine_id, "machine-1");

        let request = server.requests().pop().expect("request");
        assert_eq!(request.path, "/");
        assert_eq!(
            request.headers.get("x-plex-token").map(String::as_str),
            Some("plex-secret-123")
        );
        assert_eq!(
            request
                .headers
                .get("x-plex-client-identifier")
                .map(String::as_str),
            Some(CLIENT_ID)
        );
        assert!(!request.path.contains("plex-secret-123"));
    }

    #[tokio::test]
    async fn falls_back_to_identity_for_the_machine_id() {
        let server = MockJellyfin::start(|request| match request.path.as_str() {
            "/" => Reply::json(200, r#"{"MediaContainer":{"friendlyName":"Plex"}}"#),
            "/identity" => Reply::json(
                200,
                r#"{"MediaContainer":{"machineIdentifier":"machine-2","version":"1.40.0"}}"#,
            ),
            _ => Reply::status(404),
        });
        let info = client(&server)
            .server_info("token")
            .await
            .expect("identity");
        assert_eq!(info.machine_id, "machine-2");
        assert_eq!(info.version, "1.40.0");
    }

    #[tokio::test]
    async fn sections_and_movie_items_keep_text_rating_keys() {
        let server = MockJellyfin::start(|request| {
            if request.path == "/library/sections" {
                Reply::json(
                    200,
                    r#"{"MediaContainer":{"size":2,"Directory":[
                        {"key":"1","type":"movie","title":"Films"},
                        {"key":"2","type":"show","title":"Shows"},
                        {"key":"3","type":"artist","title":"Music"}
                    ]}}"#,
                )
            } else if request.path.starts_with("/library/sections/1/all?") {
                Reply::json(
                    200,
                    r#"{"MediaContainer":{"size":2,"totalSize":1,"Metadata":[{
                        "ratingKey":"000123",
                        "type":"movie",
                        "title":"A Film",
                        "year":2024,
                        "summary":"A quiet film.",
                        "duration":7200000,
                        "thumb":"/library/metadata/000123/thumb/1700000000",
                        "art":"/library/metadata/000123/art/1700000000",
                        "viewOffset":3600000
                    },{
                        "ratingKey":"999",
                        "type":"collection",
                        "title":"A Collection"
                    }]}}"#,
                )
            } else {
                Reply::status(404)
            }
        });
        let client = client(&server);
        let sections = client.sections("tok").await.expect("sections");
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].key, "1");
        assert_eq!(sections[0].section_type, "movie");
        assert_eq!(sections[1].title, "Shows");

        let page = client
            .section_items("tok", &sections[0], 0, 20)
            .await
            .expect("movies");
        assert_eq!(page.total, 1);
        let film = &page.items[0];
        assert_eq!(film.item_id, "000123");
        assert_eq!(film.id, "plex:px_test:000123");
        assert_eq!(film.kind, "movie");
        assert_eq!(film.runtime_sec, Some(7200));
        assert_eq!(film.played_percent, Some(50.0));
        let poster = film.poster_url.as_deref().expect("poster");
        let backdrop = film.backdrop_url.as_deref().expect("backdrop");
        assert!(poster.contains("/library/metadata/000123/thumb"));
        assert!(poster.contains("width=300"));
        assert!(backdrop.contains("/library/metadata/000123/art"));
        assert!(!poster.contains("tok"));
        assert!(!poster.contains("X-Plex-Token"));
        assert!(!backdrop.contains("tok"));

        let item_request = server
            .requests()
            .into_iter()
            .find(|request| request.path.starts_with("/library/sections/1/all?"))
            .expect("section request");
        assert!(item_request.path.contains("X-Plex-Container-Start=0"));
        assert!(item_request.path.contains("X-Plex-Container-Size=20"));
        assert_eq!(
            item_request.headers.get("x-plex-token").map(String::as_str),
            Some("tok")
        );
        assert!(!item_request.path.contains("tok"));
    }

    #[tokio::test]
    async fn search_flattens_hubs_and_drops_duplicates() {
        let server = MockJellyfin::start(|request| {
            if request.path.starts_with("/hubs/search?") {
                Reply::json(
                    200,
                    r#"{"MediaContainer":{"size":2,"Hub":[
                        {"type":"movie","title":"Movies","size":2,"Metadata":[
                          {"ratingKey":"1","type":"movie","title":"Marquee Direct Play Test","year":2026},
                          {"ratingKey":"2","type":"movie","title":"Marquee Transcode Test","year":2026}
                        ]},
                        {"type":"show","title":"Shows","size":1,"Metadata":[
                          {"ratingKey":"1","type":"movie","title":"Duplicate"}
                        ]}
                    ]}}"#,
                )
            } else {
                Reply::status(404)
            }
        });
        let page = client(&server)
            .search("plex-secret-123", "Marquee", 20)
            .await
            .expect("search");
        assert_eq!(page.total, 2);
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.items[0].item_id, "1");
        assert_eq!(page.items[1].item_id, "2");
        assert_eq!(page.items[0].kind, "movie");
        let request = server.requests().pop().expect("search request");
        assert!(request.path.contains("query=Marquee"));
        assert!(request.path.contains("limit=20"));
        assert_eq!(
            request.headers.get("x-plex-token").map(String::as_str),
            Some("plex-secret-123")
        );
        assert!(!request.path.contains("plex-secret-123"));
    }

    #[tokio::test]
    async fn show_leaves_map_seasons_and_episodes() {
        let server = MockJellyfin::start(|request| {
            if request.path == "/library/metadata/500" {
                Reply::json(
                    200,
                    r#"{"MediaContainer":{"Metadata":[{
                        "ratingKey":"500","type":"show","title":"A Show","year":2020,
                        "leafCount":8,"viewedLeafCount":2,
                        "thumb":"/library/metadata/500/thumb",
                        "art":"/library/metadata/500/art"
                    }]}}"#,
                )
            } else if request.path == "/library/metadata/500/allLeaves" {
                Reply::json(
                    200,
                    r#"{"MediaContainer":{"size":2,"Metadata":[
                        {"ratingKey":"501","type":"episode","title":"Pilot","parentIndex":1,
                         "index":1,"parentRatingKey":"600","grandparentRatingKey":"500",
                         "duration":2700000,"thumb":"/library/metadata/501/thumb"},
                        {"ratingKey":"502","type":"episode","title":"Second","parentIndex":1,
                         "index":2,"parentRatingKey":"600","grandparentRatingKey":"500",
                         "duration":2700000,"thumb":"/library/metadata/502/thumb"}
                    ]}}"#,
                )
            } else {
                Reply::status(404)
            }
        });
        let client = client(&server);
        let show = client.metadata("tok", "500").await.expect("show");
        assert_eq!(show.kind, "series");
        assert_eq!(show.played_percent, Some(25.0));
        let episodes = client.all_leaves("tok", "500").await.expect("episodes");
        assert_eq!(episodes.len(), 2);
        assert_eq!(episodes[0].kind, "episode");
        assert_eq!(episodes[0].season, Some(1));
        assert_eq!(episodes[0].episode, Some(1));
        assert_eq!(episodes[0].parent_id.as_deref(), Some("600"));
        assert_eq!(episodes[0].series_id.as_deref(), Some("500"));
        assert!(episodes[0]
            .backdrop_url
            .as_deref()
            .is_some_and(|url| url.contains("/library/metadata/501/thumb")));
    }

    #[tokio::test]
    async fn parses_xml_when_the_server_answers_xml() {
        let server = MockJellyfin::start(|request| {
            if request.path == "/library/sections" {
                Reply::bytes(
                    200,
                    "application/xml",
                    br#"<?xml version="1.0" encoding="UTF-8"?>
<MediaContainer size="2">
  <Directory key="1" type="movie" title="Films"/>
  <Directory key="2" type="show" title="Shows"/>
</MediaContainer>"#
                        .to_vec(),
                )
            } else {
                Reply::status(404)
            }
        });
        let sections = client(&server).sections("tok").await.expect("xml");
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].title, "Films");
        assert_eq!(sections[1].section_type, "show");
    }

    #[tokio::test]
    async fn season_children_map_episodes() {
        let server = MockJellyfin::start(|request| {
            if request.path == "/library/metadata/600/children" {
                Reply::json(
                    200,
                    r#"{"MediaContainer":{"size":1,"Metadata":[{
                        "ratingKey":"601","type":"episode","title":"Pilot","parentIndex":1,
                        "index":1,"parentRatingKey":"600","grandparentRatingKey":"500",
                        "duration":2700000
                    }]}}"#,
                )
            } else {
                Reply::status(404)
            }
        });
        let episodes = client(&server)
            .children("tok", "600", "episode")
            .await
            .expect("season children");
        assert_eq!(episodes.len(), 1);
        assert_eq!(episodes[0].kind, "episode");
        assert_eq!(episodes[0].season, Some(1));
        assert_eq!(episodes[0].series_id.as_deref(), Some("500"));
    }

    #[test]
    fn client_debug_never_contains_a_token() {
        let client = PlexClient::new(
            Url::parse("http://192.168.50.20:32400").expect("base"),
            "0.67.0",
        )
        .expect("client")
        .for_server("px_test");
        let debug = format!("{client:?}");
        assert!(debug.contains("[redacted]"));
        assert!(!debug.contains("plex-secret-123"));
    }

    #[tokio::test]
    async fn a_bad_token_is_typed_and_never_echoes_the_body() {
        let server =
            MockJellyfin::start(|_| Reply::json(401, r#"{"error":"bad token plex-secret-123"}"#));
        let error = client(&server)
            .sections("plex-secret-123")
            .await
            .expect_err("auth");
        assert_eq!(error.code, crate::error::ErrorCode::MediaServerAuth);
        assert!(!error.message.contains("plex-secret-123"));
        assert!(!error.message.contains("bad token"));
    }

    #[tokio::test]
    async fn redirects_and_server_errors_are_typed() {
        let redirect = MockJellyfin::start(|_| Reply::status(302));
        let error = client(&redirect)
            .sections("tok")
            .await
            .expect_err("redirect");
        assert_eq!(error.code, crate::error::ErrorCode::MediaServerInvalid);

        let failed = MockJellyfin::start(|_| Reply::json(500, r#"{"detail":"tok exploded"}"#));
        let error = client(&failed).sections("tok").await.expect_err("server");
        assert_eq!(error.code, crate::error::ErrorCode::MediaServerUnreachable);
        assert!(!error.message.contains("exploded"));
    }

    #[test]
    fn image_paths_and_rating_keys_are_narrow() {
        assert!(plex_image_path_allowed("library/metadata/123/thumb"));
        assert!(plex_image_path_allowed(
            "library/metadata/123/art/1700000000"
        ));
        assert!(!plex_image_path_allowed("library/metadata/123"));
        assert!(!plex_image_path_allowed("library/metadata/123/children"));
        assert!(!plex_image_path_allowed("library/sections/1/all"));
        assert!(!plex_image_path_allowed("library/metadata/../thumb"));
        assert!(!plex_image_path_allowed("library/metadata/%2e%2e/thumb"));

        let base = Url::parse("http://192.168.50.20:32400/plex").expect("base");
        let url = build_image_url(
            &base,
            "123",
            Some("/library/metadata/123/thumb/1700000000"),
            300,
        )
        .expect("image");
        assert_eq!(
            url,
            "http://192.168.50.20:32400/plex/library/metadata/123/thumb/1700000000?width=300"
        );
        assert!(!url.contains("token"));
        assert!(build_image_url(&base, "../secret", None, 300).is_none());
        let fallback = build_image_url(&base, "123", Some("/library/metadata/999/thumb"), 300)
            .expect("fallback");
        assert_eq!(
            fallback,
            "http://192.168.50.20:32400/plex/library/metadata/123/thumb?width=300"
        );
    }

    #[test]
    fn media_part_paths_are_narrow_and_keep_their_encoding() {
        assert!(plex_media_path_allowed(
            "library/parts/456/1700000000/film.mp4"
        ));
        assert!(plex_media_path_allowed("library/parts/456/film.webm"));
        assert!(plex_media_path_allowed(
            "library/parts/456/1700000000/My%20Film.mp4"
        ));
        assert!(plex_media_path_allowed(
            "library/parts/456/1700000000/Marquee%20Burn-in%20Test.mkv"
        ));
        assert!(plex_media_path_allowed("library/parts/456/film.MKV"));
        assert!(!plex_media_path_allowed("library/parts/456"));
        assert!(!plex_media_path_allowed(
            "library/parts/456/1700000000/film.exe"
        ));
        assert!(!plex_media_path_allowed(
            "library/parts/456/1700000000/film.mkv/extra"
        ));
        assert!(!plex_media_path_allowed("library/parts/456/children"));
        assert!(!plex_media_path_allowed("library/metadata/456/thumb"));
        assert!(!plex_media_path_allowed(
            "library/parts/456/1700000000/../secret.mp4"
        ));
        assert!(!plex_media_path_allowed(
            "library/parts/456/1700000000/%2e%2e/secret.mp4"
        ));
        assert!(!plex_media_path_allowed(
            "library/parts/456/1700000000/film.mp4?token=1"
        ));
    }

    #[test]
    fn subtitle_paths_are_narrow() {
        assert!(plex_subtitle_path_allowed("library/streams/5"));
        assert!(plex_subtitle_path_allowed("/library/streams/5"));
        assert!(!plex_subtitle_path_allowed("library/streams/5.vtt"));
        assert!(!plex_subtitle_path_allowed("library/streams/5/extra"));
        assert!(!plex_subtitle_path_allowed("library/streams/../5"));
        assert!(!plex_subtitle_path_allowed("library/streams/%2e%2e/5"));
        assert!(!plex_subtitle_path_allowed("library/streams/5?format=vtt"));
        assert!(!plex_subtitle_path_allowed("library/metadata/5/thumb"));
    }

    #[test]
    fn web_item_url_is_token_free() {
        let url =
            plex_web_url("http://192.168.50.20:32400/plex", "machine-1", "1001").expect("web url");
        assert_eq!(
            url,
            "http://192.168.50.20:32400/plex/web/index.html#!/server/machine-1/details?key=%2Flibrary%2Fmetadata%2F1001"
        );
        assert!(!url.contains("X-Plex-Token"));
        assert!(!url.contains("token="));
        assert!(plex_web_url("http://host", "../machine", "1001").is_err());
        assert!(plex_web_url("http://host", "machine-1", "../1001").is_err());
    }

    #[tokio::test]
    async fn playback_metadata_maps_every_media_part_and_stream() {
        let server = MockJellyfin::start(|request| {
            if request.path == "/library/metadata/1001" {
                Reply::json(
                    200,
                    r#"{"MediaContainer":{"size":1,"Metadata":[{
                        "ratingKey":"1001","type":"movie","title":"A Film","year":2024,
                        "duration":7200000,"viewOffset":3600000,"lastViewedAt":1700000100,
                        "viewCount":0,"thumb":"/library/metadata/1001/thumb",
                        "librarySectionID":"1",
                        "Media":[{
                          "id":11,"container":"mkv","duration":7200000,"height":2160,
                          "videoCodec":"hevc","audioCodec":"ac3",
                          "Part":[{"id":21,"key":"/library/parts/21/1700000000/film.mkv",
                                   "container":"mkv","duration":7200000,
                                   "Stream":[
                                     {"streamType":1,"codec":"hevc","height":2160},
                                     {"streamType":2,"codec":"ac3"},
                                     {"id":31,"streamType":3,"codec":"srt","language":"English",
                                      "languageTag":"en","languageCode":"eng",
                                      "displayTitle":"English","key":"/library/streams/31"}
                                   ]}]
                        },{
                          "id":12,"container":"mp4","duration":7200000,"bitrate":8000,
                          "height":1080,"videoCodec":"h264","audioCodec":"aac",
                          "Part":[{"id":22,"key":"/library/parts/22/1700000000/film.mp4",
                                   "container":"mp4","duration":7200000,
                                   "Stream":[
                                     {"streamType":1,"codec":"h264","height":1080,"bitrate":8000},
                                     {"streamType":2,"codec":"aac","language":"en"}
                                   ]}]
                        }]
                    }]}}"#,
                )
            } else {
                Reply::status(404)
            }
        });
        let item = client(&server)
            .playback_metadata("plex-secret-123", "1001")
            .await
            .expect("playback metadata");
        assert_eq!(item.rating_key, "1001");
        assert_eq!(item.duration_ms, 7_200_000);
        assert_eq!(item.view_offset_ms, 3_600_000);
        assert_eq!(item.last_viewed_at, Some(1_700_000_100));
        assert_eq!(item.media.len(), 2);
        assert_eq!(
            item.media[0].parts[0].key,
            "/library/parts/21/1700000000/film.mkv"
        );
        assert_eq!(
            item.media[0].parts[0].streams[0].codec.as_deref(),
            Some("hevc")
        );
        assert_eq!(
            item.media[1].parts[0].streams[1].codec.as_deref(),
            Some("aac")
        );
        let subtitle = &item.media[0].parts[0].streams[2];
        assert_eq!(subtitle.id.as_deref(), Some("31"));
        assert_eq!(subtitle.stream_type, Some(3));
        assert_eq!(subtitle.codec.as_deref(), Some("srt"));
        assert_eq!(subtitle.language_tag.as_deref(), Some("en"));
        assert_eq!(subtitle.display_title.as_deref(), Some("English"));
        assert_eq!(subtitle.key.as_deref(), Some("/library/streams/31"));
        let request = server.requests().pop().expect("request");
        assert_eq!(
            request.headers.get("x-plex-token").map(String::as_str),
            Some("plex-secret-123")
        );
        assert!(!request.path.contains("plex-secret-123"));
    }

    #[tokio::test]
    async fn timeline_and_scrobble_send_query_values_and_headers() {
        let server = MockJellyfin::start(|_| Reply::json(200, "{}"));
        let client = client(&server);
        client
            .report_timeline("plex-secret-123", "1001", "playing", 125, 7200)
            .await
            .expect("timeline");
        let timeline = server.requests().pop().expect("timeline request");
        assert_eq!(timeline.method, "GET");
        assert!(timeline.path.starts_with("/:/timeline?"));
        assert!(timeline.path.contains("ratingKey=1001"));
        assert!(timeline.path.contains("state=playing"));
        assert!(timeline.path.contains("time=125000"));
        assert!(timeline.path.contains("duration=7200000"));
        assert!(timeline
            .path
            .contains("identifier=com.plexapp.plugins.library"));
        assert_eq!(
            timeline.headers.get("x-plex-token").map(String::as_str),
            Some("plex-secret-123")
        );
        assert_eq!(
            timeline
                .headers
                .get("x-plex-client-identifier")
                .map(String::as_str),
            Some(CLIENT_ID)
        );

        client
            .scrobble("plex-secret-123", "1001")
            .await
            .expect("scrobble");
        let scrobble = server.requests().pop().expect("scrobble request");
        assert!(scrobble.path.starts_with("/:/scrobble?"));
        assert!(scrobble.path.contains("key=1001"));
        assert!(scrobble
            .path
            .contains("identifier=com.plexapp.plugins.library"));
        assert_eq!(
            scrobble.headers.get("x-plex-token").map(String::as_str),
            Some("plex-secret-123")
        );
        assert!(!scrobble.path.contains("plex-secret-123"));
    }

    #[tokio::test]
    async fn an_invalid_timeline_state_is_rejected_before_a_request() {
        let server = MockJellyfin::start(|_| Reply::json(200, "{}"));
        let error = client(&server)
            .report_timeline("tok", "1001", "buffering", 0, 1)
            .await
            .expect_err("state");
        assert_eq!(error.code, crate::error::ErrorCode::MediaPlaybackRejected);
        assert!(server.requests().is_empty());
    }

    #[test]
    fn transcode_query_is_narrow_and_token_free() {
        let session = "abcdef0123456789abcdef0123456789";
        let query = transcode_query("1001", session, 60, 0, 0, None).expect("query");
        let values: BTreeMap<&str, &str> = query
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect();
        assert_eq!(values.get("path"), Some(&"/library/metadata/1001"));
        assert_eq!(values.get("mediaIndex"), Some(&"0"));
        assert_eq!(values.get("partIndex"), Some(&"0"));
        assert_eq!(values.get("protocol"), Some(&"hls"));
        assert_eq!(values.get("directPlay"), Some(&"0"));
        assert_eq!(values.get("directStream"), Some(&"1"));
        assert_eq!(values.get("fastSeek"), Some(&"1"));
        assert_eq!(values.get("copyts"), Some(&"1"));
        assert_eq!(values.get("session"), Some(&session));
        assert_eq!(values.get("offset"), Some(&"60"));
        assert_eq!(values.get("subtitles"), Some(&"none"));
        assert!(!values.contains_key("subtitleStreamID"));
        assert!(query.iter().all(|(_, value)| !value.contains("token")));
        assert!(transcode_query("../1001", session, 0, 0, 0, None).is_err());
        assert!(transcode_query("1001", "../session", 0, 0, 0, None).is_err());
        assert!(!safe_transcode_session("short"));
        assert!(!safe_transcode_session("../abcdef0123456789"));
        assert!(safe_transcode_session(session));
        assert!(!safe_burn_in_stream_id(""));
        assert!(!safe_burn_in_stream_id("0"));
        assert!(!safe_burn_in_stream_id("-7"));
        assert!(!safe_burn_in_stream_id("7abc"));
        assert!(!safe_burn_in_stream_id("99999999999"));
        assert!(safe_burn_in_stream_id("7"));
        assert!(safe_burn_in_stream_id("2147483647"));

        let burned = transcode_query("1001", session, 42, 1, 2, Some("61")).expect("burn query");
        let values: BTreeMap<&str, &str> = burned
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect();
        assert_eq!(values.get("mediaIndex"), Some(&"1"));
        assert_eq!(values.get("partIndex"), Some(&"2"));
        assert_eq!(values.get("offset"), Some(&"42"));
        assert_eq!(values.get("subtitles"), Some(&"burn"));
        assert_eq!(values.get("subtitleStreamID"), Some(&"61"));
        assert!(burned
            .iter()
            .all(|(name, value)| *name != "X-Plex-Token" && !value.contains("token")));
        assert!(transcode_query("1001", session, 0, 0, 0, Some("../61")).is_err());
        assert!(transcode_query("1001", session, 0, 0, 0, Some("0")).is_err());
    }

    #[tokio::test]
    async fn transcode_start_and_stop_keep_the_token_in_the_header() {
        let session = "abcdef0123456789abcdef0123456789";
        let server = MockJellyfin::start(|request| {
            if request
                .path
                .starts_with("/video/:/transcode/universal/decision?")
            {
                Reply::json(200, r#"{"MediaContainer":{}}"#)
            } else if request
                .path
                .starts_with("/video/:/transcode/universal/start.m3u8?")
            {
                Reply::bytes(
                    200,
                    "application/vnd.apple.mpegurl",
                    b"#EXTM3U\n#EXT-X-VERSION:3\n".to_vec(),
                )
            } else if request
                .path
                .starts_with("/video/:/transcode/universal/stop?")
            {
                Reply::status(200)
            } else {
                Reply::status(404)
            }
        });
        let client = client(&server);
        let query = transcode_query("1001", session, 0, 0, 0, None).expect("query");
        client
            .transcode_start_check("plex-secret-123", &query)
            .await
            .expect("start");
        let start = server.requests().pop().expect("start request");
        assert!(start
            .path
            .starts_with("/video/:/transcode/universal/start.m3u8?"));
        assert!(start.path.contains("path=%2Flibrary%2Fmetadata%2F1001"));
        assert!(start.path.contains(&format!("session={session}")));
        assert_eq!(
            start.headers.get("x-plex-token").map(String::as_str),
            Some("plex-secret-123")
        );
        assert_eq!(
            start
                .headers
                .get("x-plex-client-identifier")
                .map(String::as_str),
            Some(CLIENT_ID)
        );
        assert_eq!(
            start
                .headers
                .get("x-plex-session-identifier")
                .map(String::as_str),
            Some(session)
        );
        assert!(!start.path.contains("plex-secret-123"));

        client
            .stop_transcode("plex-secret-123", session)
            .await
            .expect("stop");
        let stop = server.requests().pop().expect("stop request");
        assert_eq!(
            stop.path,
            format!("/video/:/transcode/universal/stop?session={session}")
        );
        assert_eq!(
            stop.headers.get("x-plex-token").map(String::as_str),
            Some("plex-secret-123")
        );
        assert!(!stop.path.contains("plex-secret-123"));
    }

    #[tokio::test]
    async fn a_missing_transcode_session_is_an_idempotent_stop() {
        let server = MockJellyfin::start(|_| Reply::status(404));
        client(&server)
            .stop_transcode("plex-secret-123", "abcdef0123456789abcdef0123456789")
            .await
            .expect("already stopped");
        assert_eq!(server.requests().len(), 1);
    }

    #[tokio::test]
    async fn a_transcode_start_redirect_is_checked_for_the_session_path() {
        let session = "abcdef0123456789abcdef0123456789";
        let server = MockJellyfin::start(move |request| {
            if request
                .path
                .starts_with("/video/:/transcode/universal/decision?")
            {
                Reply::json(200, r#"{"MediaContainer":{}}"#)
            } else {
                Reply::bytes_with_headers(
                    302,
                    "text/plain",
                    Vec::new(),
                    vec![(
                        "Location".to_string(),
                        format!("/video/:/transcode/universal/session/{session}/base/index.m3u8"),
                    )],
                )
            }
        });
        let plex_client = client(&server);
        let query = transcode_query("1001", session, 0, 0, 0, None).expect("query");
        plex_client
            .transcode_start_check("plex-secret-123", &query)
            .await
            .expect("same origin redirect");

        let foreign = MockJellyfin::start(|request| {
            if request
                .path
                .starts_with("/video/:/transcode/universal/decision?")
            {
                Reply::json(200, r#"{"MediaContainer":{}}"#)
            } else {
                Reply::bytes_with_headers(
                    302,
                    "text/plain",
                    Vec::new(),
                    vec![(
                        "Location".to_string(),
                        "http://evil.example/video/:/transcode/universal/session/x/base/index.m3u8"
                            .to_string(),
                    )],
                )
            }
        });
        let error = client(&foreign)
            .transcode_start_check("plex-secret-123", &query)
            .await
            .expect_err("foreign redirect");
        assert_eq!(error.code, crate::error::ErrorCode::MediaPlaybackFailed);
        assert!(!error.message.contains("plex-secret-123"));
    }

    #[tokio::test]
    async fn a_non_playlist_transcode_start_is_rejected() {
        let server = MockJellyfin::start(|request| {
            if request
                .path
                .starts_with("/video/:/transcode/universal/decision?")
            {
                Reply::json(200, r#"{"MediaContainer":{}}"#)
            } else {
                Reply::json(200, r#"{"error":"not hls"}"#)
            }
        });
        let query = transcode_query("1001", "abcdef0123456789abcdef0123456789", 0, 0, 0, None)
            .expect("query");
        let error = client(&server)
            .transcode_start_check("plex-secret-123", &query)
            .await
            .expect_err("not hls");
        assert_eq!(error.code, crate::error::ErrorCode::MediaPlaybackFailed);
        assert!(!error.message.contains("plex-secret-123"));
    }

    #[test]
    fn json_numbers_become_text_attributes() {
        let container =
            parse_container(r#"{"MediaContainer":{"machineIdentifier":12345,"size":0}}"#)
                .expect("container");
        assert_eq!(container.attr("machineIdentifier"), Some("12345"));
    }
}
