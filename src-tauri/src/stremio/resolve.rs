use std::time::Duration;

use reqwest::redirect::Policy;
use reqwest::{Client, StatusCode, Url};
use serde::Serialize;
use serde_json::Value;

use crate::error::{AppError, AppResult};
use crate::ext::MAX_EPISODE_NUMBER;
use crate::outbound::is_private_host;

/// Total budget for one streams query across every addon. Single addon
/// requests share the same per request timeout.
pub const STREAMS_TIMEOUT_SECS: u64 = 8;

/// Maximum addons queried at the same time.
pub const MAX_PARALLEL_ADDONS: usize = 4;

/// Cap for one stream response body. Stream lists are small JSON.
pub const MAX_STREAMS_BYTES: u64 = 2 * 1024 * 1024;

/// Stremio type for a local film.
pub const STREMIO_MOVIE: &str = "movie";
/// Stremio type for a local series or anime title.
pub const STREMIO_SERIES: &str = "series";

/// Map a local title kind to the Stremio catalogue type. Anime rides with
/// series because Stremio has no anime type.
pub fn stremio_type_for_title_kind(kind: &str) -> AppResult<&'static str> {
    match kind {
        "movie" => Ok(STREMIO_MOVIE),
        "series" | "anime" => Ok(STREMIO_SERIES),
        _ => Err(AppError::validation("That title kind has no Stremio type.")),
    }
}

/// Build the Stremio video id from a stored IMDb id. Films use the bare IMDb
/// id. Episodes use the `tt...:season:episode` shape.
pub fn video_id_for(
    imdb_id: &str,
    stremio_type: &str,
    season: Option<i64>,
    episode: Option<i64>,
) -> AppResult<String> {
    check_imdb_id(imdb_id)?;
    match stremio_type {
        STREMIO_MOVIE => {
            if season.is_some() || episode.is_some() {
                return Err(AppError::validation(
                    "A film takes no season or episode number.",
                ));
            }
            Ok(imdb_id.to_string())
        }
        STREMIO_SERIES => {
            let season =
                season.ok_or_else(|| AppError::validation("A series needs a season number."))?;
            let episode =
                episode.ok_or_else(|| AppError::validation("A series needs an episode number."))?;
            if !(0..=99).contains(&season) {
                return Err(AppError::validation("A season number must be 0 to 99."));
            }
            if !(1..=MAX_EPISODE_NUMBER).contains(&episode) {
                return Err(AppError::validation(format!(
                    "An episode number must be 1 to {MAX_EPISODE_NUMBER}."
                )));
            }
            Ok(format!("{imdb_id}:{season}:{episode}"))
        }
        _ => Err(AppError::validation("That Stremio type is not supported.")),
    }
}

fn check_imdb_id(value: &str) -> AppResult<()> {
    let trimmed = value.trim();
    if trimmed.len() < 3 || trimmed.len() > 32 {
        return Err(AppError::validation(
            "That title has no usable IMDb id yet.",
        ));
    }
    let (prefix, digits) = trimmed.split_at(2);
    if prefix != "tt" || digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return Err(AppError::validation(
            "That title has no usable IMDb id yet.",
        ));
    }
    Ok(())
}

/// Build the stream endpoint for one addon base URL.
pub fn stream_url_for(base: &str, stremio_type: &str, video_id: &str) -> String {
    let base = base.trim_end_matches('/');
    format!("{base}/stream/{stremio_type}/{video_id}.json")
}

/// Split a video id from a prior streams call. Films are a bare IMDb id.
/// Episodes are `tt...:season:episode`. The WebView never builds this value.
pub fn parse_video_id(video_id: &str) -> AppResult<(String, Option<i64>, Option<i64>)> {
    let trimmed = video_id.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err(AppError::validation("That Stremio video id is not valid."));
    }
    let parts: Vec<&str> = trimmed.split(':').collect();
    match parts.as_slice() {
        [imdb] => {
            check_imdb_id(imdb)?;
            Ok((imdb.to_string(), None, None))
        }
        [imdb, season, episode] => {
            check_imdb_id(imdb)?;
            let season = season
                .parse::<i64>()
                .map_err(|_| AppError::validation("That Stremio video id is not valid."))?;
            let episode = episode
                .parse::<i64>()
                .map_err(|_| AppError::validation("That Stremio video id is not valid."))?;
            if !(0..=99).contains(&season) || !(1..=MAX_EPISODE_NUMBER).contains(&episode) {
                return Err(AppError::validation("That Stremio video id is not valid."));
            }
            Ok((imdb.to_string(), Some(season), Some(episode)))
        }
        _ => Err(AppError::validation("That Stremio video id is not valid.")),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StremioStreamKind {
    Mp4,
    Webm,
    Hls,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StremioSubtitle {
    pub id: String,
    pub url: String,
    pub lang: String,
    pub label: String,
}

/// One mapped stream entry. Playable entries carry a validated media URL for
/// the future player. Handoff entries carry only an external URL and must never
/// be passed to a player.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StremioStreamItem {
    pub addon_id: String,
    pub addon_name: String,
    pub name: String,
    pub title: String,
    pub playable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<StremioStreamKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_url: Option<String>,
    pub subtitles: Vec<StremioSubtitle>,
}

/// Fetch one addon stream list. No redirects are followed here; the base URL
/// already passed the manifest policy.
pub async fn fetch_addon_streams(
    http: &Client,
    base: &str,
    stremio_type: &str,
    video_id: &str,
) -> AppResult<Value> {
    let url = stream_url_for(base, stremio_type, video_id);
    let response = http
        .get(&url)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(streams_network_error)?;
    if response.status() != StatusCode::OK {
        return Err(AppError::extension_invalid(
            "That addon did not return streams.",
        ));
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_STREAMS_BYTES)
    {
        return Err(AppError::extension_invalid(
            "That addon stream list is too large.",
        ));
    }
    let mut out = Vec::new();
    let mut stream = response.bytes_stream();
    {
        use futures_util::StreamExt;
        while let Some(chunk) = stream.next().await {
            let chunk =
                chunk.map_err(|_| AppError::extension_invalid("That addon response failed."))?;
            if out.len() as u64 + chunk.len() as u64 > MAX_STREAMS_BYTES {
                return Err(AppError::extension_invalid(
                    "That addon stream list is too large.",
                ));
            }
            out.extend_from_slice(&chunk);
        }
    }
    serde_json::from_slice(&out)
        .map_err(|_| AppError::extension_invalid("That addon stream list is not JSON."))
}

fn streams_network_error(error: reqwest::Error) -> AppError {
    if error.is_timeout() {
        AppError::new(
            crate::error::ErrorCode::NetworkTimeout,
            "That addon did not answer in time.",
        )
    } else if error.is_connect() {
        AppError::new(
            crate::error::ErrorCode::NetworkOffline,
            "Marquee cannot reach that addon. Check the connection.",
        )
    } else {
        AppError::new(
            crate::error::ErrorCode::NetworkError,
            "The addon request failed.",
        )
    }
}

/// Build a shared HTTP client for stream queries: 8 seconds per request and
/// no redirects.
pub fn streams_client(version: &str) -> AppResult<Client> {
    crate::outbound::public()
        .user_agent(format!("Marquee/{version}"))
        .timeout(Duration::from_secs(STREAMS_TIMEOUT_SECS))
        .connect_timeout(Duration::from_secs(5))
        .redirect(Policy::none())
        .build()
        .map_err(|_| AppError::internal("The addon network client could not start."))
}

/// Map one addon stream response into playable and handoff entries. Items with
/// neither a valid media URL nor an external URL are dropped. A media URL that
/// fails validation falls back to the item external URL when one exists.
pub fn map_stream_response(
    addon_id: &str,
    addon_name: &str,
    body: &Value,
) -> Vec<StremioStreamItem> {
    let Some(list) = body.get("streams").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (index, entry) in list.iter().enumerate() {
        let Some(object) = entry.as_object() else {
            continue;
        };
        let name = object
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .chars()
            .take(128)
            .collect::<String>();
        let title = object
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .chars()
            .take(256)
            .collect::<String>();
        let url = object.get("url").and_then(Value::as_str);
        let external_url = object.get("externalUrl").and_then(Value::as_str);
        let subtitles = map_subtitles(object.get("subtitles"), addon_id, index);

        if let Some(raw) = url {
            if let Ok((parsed, kind)) = validate_playable_url(raw) {
                out.push(StremioStreamItem {
                    addon_id: addon_id.to_string(),
                    addon_name: addon_name.to_string(),
                    name,
                    title,
                    playable: true,
                    url: Some(parsed.to_string()),
                    kind: Some(kind),
                    external_url: None,
                    subtitles,
                });
                continue;
            }
        }
        if let Some(raw) = external_url {
            if let Ok(parsed) = validate_handoff_url(raw) {
                out.push(StremioStreamItem {
                    addon_id: addon_id.to_string(),
                    addon_name: addon_name.to_string(),
                    name,
                    title,
                    playable: false,
                    url: None,
                    kind: None,
                    external_url: Some(parsed.to_string()),
                    subtitles,
                });
            }
        }
    }
    out
}

/// Playable entries first. The order inside each group is kept.
pub fn sort_streams(items: &mut [StremioStreamItem]) {
    items.sort_by_key(|item| !item.playable);
}

fn map_subtitles(
    value: Option<&Value>,
    addon_id: &str,
    stream_index: usize,
) -> Vec<StremioSubtitle> {
    let Some(list) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (index, entry) in list.iter().enumerate() {
        let Some(object) = entry.as_object() else {
            continue;
        };
        let Some(raw) = object.get("url").and_then(Value::as_str) else {
            continue;
        };
        if validate_handoff_url(raw).is_err() {
            continue;
        }
        let lang = object
            .get("lang")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .chars()
            .take(32)
            .collect::<String>();
        let id = object
            .get("id")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(|value| value.chars().take(128).collect::<String>())
            .unwrap_or_else(|| format!("{addon_id}:{stream_index}:{index}"));
        let label = if lang.is_empty() {
            "Subtitles".to_string()
        } else {
            lang.clone()
        };
        out.push(StremioSubtitle {
            id,
            url: raw.to_string(),
            lang,
            label,
        });
    }
    out
}

/// A playable URL is public HTTPS with a media extension, no credentials and
/// no private host. Anything else is dropped by the mapper.
pub fn validate_playable_url(raw: &str) -> AppResult<(Url, StremioStreamKind)> {
    let url = check_common_url(raw)?;
    let path = url.path().to_ascii_lowercase();
    let kind = if path.ends_with(".mp4") {
        StremioStreamKind::Mp4
    } else if path.ends_with(".webm") {
        StremioStreamKind::Webm
    } else if path.ends_with(".m3u8") {
        StremioStreamKind::Hls
    } else {
        return Err(AppError::extension_invalid(
            "That addon stream is not a supported media file.",
        ));
    };
    Ok((url, kind))
}

/// A handoff URL is public HTTPS with no credentials and no private host. It
/// opens in the browser and never reaches a player.
pub fn validate_handoff_url(raw: &str) -> AppResult<Url> {
    check_common_url(raw)
}

fn check_common_url(raw: &str) -> AppResult<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return Err(AppError::extension_invalid("That addon link is not valid."));
    }
    let url = Url::parse(trimmed)
        .map_err(|_| AppError::extension_invalid("That addon link is not valid."))?;
    if url.scheme() != "https" {
        return Err(AppError::extension_denied("Addon links must use https."));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(AppError::extension_denied(
            "That addon link carries credentials.",
        ));
    }
    if url.port().is_some() {
        return Err(AppError::extension_denied(
            "That addon link must use the default https port.",
        ));
    }
    let Some(host) = url.host_str() else {
        return Err(AppError::extension_invalid("That addon link has no host."));
    };
    let normalized = host.trim_end_matches('.').to_ascii_lowercase();
    if normalized.is_empty() || is_private_host(&normalized) {
        return Err(AppError::extension_denied(
            "That addon link points at a private host.",
        ));
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn title_kinds_map_to_stremio_types() {
        assert_eq!(
            stremio_type_for_title_kind("movie").expect("movie"),
            "movie"
        );
        assert_eq!(
            stremio_type_for_title_kind("series").expect("series"),
            "series"
        );
        assert_eq!(
            stremio_type_for_title_kind("anime").expect("anime"),
            "series"
        );
        assert!(stremio_type_for_title_kind("clip").is_err());
    }

    #[test]
    fn video_ids_use_imdb_shapes() {
        assert_eq!(
            video_id_for("tt0137523", "movie", None, None).expect("film"),
            "tt0137523"
        );
        assert_eq!(
            video_id_for("tt0944947", "series", Some(1), Some(2)).expect("episode"),
            "tt0944947:1:2"
        );
        assert_eq!(
            video_id_for("tt0944947", "series", Some(0), Some(1)).expect("special"),
            "tt0944947:0:1"
        );
        // Long running anime use absolute episode numbers above 999.
        assert_eq!(
            video_id_for("tt0944947", "series", Some(23), Some(1156)).expect("long anime"),
            "tt0944947:23:1156"
        );
        assert_eq!(
            video_id_for("tt0944947", "series", Some(1), Some(MAX_EPISODE_NUMBER))
                .expect("upper bound"),
            format!("tt0944947:1:{MAX_EPISODE_NUMBER}")
        );
        assert!(video_id_for("0137523", "movie", None, None).is_err());
        assert!(video_id_for("tt0137523", "movie", Some(1), Some(1)).is_err());
        assert!(video_id_for("tt0944947", "series", None, Some(1)).is_err());
        assert!(video_id_for("tt0944947", "series", Some(100), Some(1)).is_err());
        // Zero, negative numbers and anything past the bound stay rejected.
        for rejected in [0, -1, MAX_EPISODE_NUMBER + 1] {
            assert!(
                video_id_for("tt0944947", "series", Some(1), Some(rejected)).is_err(),
                "{rejected}"
            );
        }
    }

    #[test]
    fn playable_urls_need_public_https_media() {
        let (url, kind) =
            validate_playable_url("https://cdn.example.com/clip.mp4").expect("mp4 passes");
        assert_eq!(kind, StremioStreamKind::Mp4);
        assert_eq!(url.host_str(), Some("cdn.example.com"));
        assert!(validate_playable_url("http://cdn.example.com/clip.mp4").is_err());
        assert!(validate_playable_url("https://192.168.50.20/clip.mp4").is_err());
        assert!(validate_playable_url("https://user:x@cdn.example.com/clip.mp4").is_err());
        assert!(validate_playable_url("https://cdn.example.com:8443/clip.mp4").is_err());
        assert!(validate_playable_url("https://cdn.example.com/clip.mkv").is_err());
        let (_, hls) =
            validate_playable_url("https://cdn.example.com/list.m3u8").expect("hls passes");
        assert_eq!(hls, StremioStreamKind::Hls);
    }

    #[test]
    fn stream_mapping_splits_playable_and_handoff() {
        let body = json!({
            "streams": [
                {"name": "A", "url": "https://cdn.example.com/a.mp4"},
                {"name": "B", "externalUrl": "https://watch.example.com/item"},
                {"name": "C", "url": "http://cdn.example.com/c.mp4"},
                {"name": "D"},
                {"name": "E", "url": "https://cdn.example.com/e.mkv",
                 "externalUrl": "https://watch.example.com/e"},
                {"name": "F", "url": "https://cdn.example.com/f.webm",
                 "subtitles": [
                     {"id": "en", "url": "https://cdn.example.com/en.vtt", "lang": "en"},
                     {"id": "bad", "url": "http://cdn.example.com/bad.srt", "lang": "de"}
                 ]}
            ]
        });
        let mut items = map_stream_response("com.example.addon", "Example", &body);
        assert_eq!(items.len(), 4);
        sort_streams(&mut items);
        assert!(items[0].playable);
        assert!(items[1].playable);
        assert!(!items[2].playable);
        assert!(!items[3].playable);

        let playable: Vec<&StremioStreamItem> = items.iter().filter(|item| item.playable).collect();
        assert!(playable.iter().all(|item| item.external_url.is_none()));
        assert!(playable.iter().all(|item| item.url.is_some()));

        let handoff: Vec<&StremioStreamItem> = items.iter().filter(|item| !item.playable).collect();
        assert!(handoff.iter().all(|item| item.url.is_none()));
        assert!(handoff.iter().all(|item| item.external_url.is_some()));

        let with_subs = items
            .iter()
            .find(|item| item.name == "F")
            .expect("F present");
        assert_eq!(with_subs.subtitles.len(), 1);
        assert_eq!(with_subs.subtitles[0].lang, "en");
        assert_eq!(with_subs.subtitles[0].label, "en");
        assert_eq!(with_subs.subtitles[0].url, "https://cdn.example.com/en.vtt");

        let fallback = items
            .iter()
            .find(|item| item.name == "E")
            .expect("E present");
        assert!(!fallback.playable);
        assert_eq!(
            fallback.external_url.as_deref(),
            Some("https://watch.example.com/e")
        );
    }

    #[test]
    fn stream_endpoint_shape_is_stable() {
        assert_eq!(
            stream_url_for("https://addons.example.com/", "series", "tt0944947:1:1"),
            "https://addons.example.com/stream/series/tt0944947:1:1.json"
        );
    }

    #[test]
    fn handoff_urls_reject_private_userinfo_and_ports() {
        assert!(validate_handoff_url("https://watch.example.com/item").is_ok());
        assert!(validate_handoff_url("http://watch.example.com/item").is_err());
        assert!(validate_handoff_url("https://192.168.50.20/item").is_err());
        assert!(validate_handoff_url("https://10.50.0.4/item").is_err());
        assert!(validate_handoff_url("https://user:x@watch.example.com/item").is_err());
        assert!(validate_handoff_url("https://watch.example.com:8443/item").is_err());
        assert!(validate_handoff_url("https://localhost/item").is_err());
    }

    #[test]
    fn plan_kind_rejects_non_media_files() {
        assert!(validate_playable_url("https://cdn.example.com/clip.webm").is_ok());
        assert!(validate_playable_url("https://cdn.example.com/clip.mkv").is_err());
        assert!(validate_playable_url("https://cdn.example.com/clip.avi").is_err());
        assert!(validate_playable_url("https://cdn.example.com/clip").is_err());
    }

    #[test]
    fn video_id_parsing_round_trips() {
        assert_eq!(
            parse_video_id("tt0137523").expect("film"),
            ("tt0137523".to_string(), None, None)
        );
        assert_eq!(
            parse_video_id("tt0944947:1:2").expect("episode"),
            ("tt0944947".to_string(), Some(1), Some(2))
        );
        assert_eq!(
            parse_video_id("tt0944947:23:1156").expect("long anime"),
            ("tt0944947".to_string(), Some(23), Some(1156))
        );
        assert_eq!(
            parse_video_id(&format!("tt0944947:1:{MAX_EPISODE_NUMBER}")).expect("upper bound"),
            ("tt0944947".to_string(), Some(1), Some(MAX_EPISODE_NUMBER))
        );
        assert!(parse_video_id("").is_err());
        assert!(parse_video_id("0137523").is_err());
        assert!(parse_video_id("tt0944947:1").is_err());
        assert!(parse_video_id("tt0944947:100:1").is_err());
        assert!(parse_video_id("tt0944947:1:0").is_err());
        assert!(parse_video_id("tt0944947:1:-1").is_err());
        assert!(parse_video_id(&format!("tt0944947:1:{}", MAX_EPISODE_NUMBER + 1)).is_err());
    }
}
