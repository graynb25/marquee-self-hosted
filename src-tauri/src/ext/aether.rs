// Aether pack import. An Aether pack is a small JSON source list that a user
// pastes as a URL or a file path. Each entry maps to one community pstream
// package with its own media origins. All entries run through the same
// sandbox, deadlines, allowlist and proxy as other pstream packages. No pack
// is bundled. No new trust level exists.

use std::time::Duration;

use futures_util::StreamExt;
use reqwest::{redirect::Policy, StatusCode, Url};
use serde::{Deserialize, Serialize};

use crate::error::{AppError, AppResult};
use crate::ext::manifest::{AetherMeta, Manifest};
use crate::ext::net::{public_https_url, HostRule};

pub const MAX_PACK_BYTES: u64 = 5 * 1024 * 1024;
pub const MAX_REDIRECTS: usize = 3;
pub const MAX_PACK_SOURCES: usize = 64;
pub const MAX_CODE_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AetherImportResult {
    pub installed: Vec<String>,
    pub dropped: usize,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PackFile {
    sources: Option<serde_json::Value>,
}

#[derive(Debug, Clone)]
pub struct ValidEntry {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub hosts: Vec<String>,
    pub kinds: Vec<String>,
    pub code: String,
    pub meta: Option<AetherMeta>,
}

pub fn validate_pack_url(raw: &str) -> AppResult<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::validation("Enter the Aether pack URL."));
    }
    if trimmed.len() > 2048 {
        return Err(AppError::validation("That pack URL is too long."));
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(AppError::validation(
            "A pack URL cannot contain spaces or control characters.",
        ));
    }
    let url =
        Url::parse(trimmed).map_err(|_| AppError::validation("That pack URL is not valid."))?;
    check_pack_origin(&url)?;
    Ok(url)
}

fn check_pack_origin(url: &Url) -> AppResult<()> {
    if url.scheme() != "https" {
        return Err(AppError::validation("An Aether pack URL must use https."));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(AppError::extension_denied(
            "A pack URL cannot include a username or password.",
        ));
    }
    if url.port().is_some() {
        return Err(AppError::extension_denied(
            "A pack URL must use the default https port.",
        ));
    }
    let Some(host) = url.host_str() else {
        return Err(AppError::validation("A pack URL needs a host."));
    };
    if host.is_empty() || crate::ext::net::is_private_host(host) {
        return Err(AppError::extension_denied(
            "That pack host is private. Packs must live on a public host.",
        ));
    }
    Ok(())
}

/// The web pack URL rule. It keeps the desktop origin rules and adds the
/// pack allowlist: a pack may not be fetched from a paid-service or DRM
/// host. The host of the returned URL is the allowlist every redirect must
/// stay on.
pub fn validate_web_pack_url(raw: &str) -> AppResult<Url> {
    let url = validate_pack_url(raw)?;
    let host = url.host_str().unwrap_or_default();
    if host.is_empty() || denied_media_host(host) {
        return Err(AppError::extension_denied(
            "That pack host is not allowed. Packs must live on a public file host.",
        ));
    }
    Ok(url)
}

pub fn next_redirect_url(current: &Url, location: &str, hops: usize) -> AppResult<Url> {
    if hops >= MAX_REDIRECTS {
        return Err(AppError::extension_denied(
            "That pack redirects too many times.",
        ));
    }
    let trimmed = location.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return Err(AppError::extension_invalid(
            "That pack returned a redirect Marquee cannot follow.",
        ));
    }
    let next = current
        .join(trimmed)
        .map_err(|_| AppError::extension_invalid("That pack redirect is not valid."))?;
    check_pack_origin(&next).map_err(|_| {
        AppError::extension_denied("That pack redirects to a host Marquee cannot use.")
    })?;
    Ok(next)
}

/// The web redirect rule: the existing recheck runs first, then the next hop
/// must stay on the host validated for this pack and outside the denied host
/// list. A redirect is refused here, before any request to it is sent.
pub fn next_web_redirect_url(
    current: &Url,
    location: &str,
    hops: usize,
    pack_host: &str,
) -> AppResult<Url> {
    let next = next_redirect_url(current, location, hops)?;
    let next_host = next.host_str().unwrap_or_default();
    if !next_host.eq_ignore_ascii_case(pack_host) || denied_media_host(next_host) {
        return Err(AppError::extension_denied(
            "That pack redirects to a host Marquee cannot use.",
        ));
    }
    Ok(next)
}

pub async fn fetch_pack(url: &Url, version: &str) -> AppResult<String> {
    fetch_pack_with(url, version, false).await
}

/// The web fetch: every redirect is rechecked and pinned to the pack host.
pub async fn fetch_pack_web(url: &Url, version: &str) -> AppResult<String> {
    fetch_pack_with(url, version, true).await
}

async fn fetch_pack_with(url: &Url, version: &str, pin_host: bool) -> AppResult<String> {
    let pack_host = url.host_str().unwrap_or_default().to_string();
    let http = crate::outbound::public()
        .user_agent(format!("Marquee/{version}"))
        .timeout(Duration::from_secs(10))
        .connect_timeout(Duration::from_secs(5))
        .redirect(Policy::none())
        .build()
        .map_err(|_| AppError::internal("The pack network client could not start."))?;
    let mut current = url.clone();
    let mut hops = 0;
    loop {
        let response = http
            .get(current.clone())
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(pack_network_error)?;
        let status = response.status();
        if status.is_redirection() {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| AppError::extension_invalid("That pack redirect has no target."))?
                .to_string();
            current = if pin_host {
                next_web_redirect_url(&current, &location, hops, &pack_host)?
            } else {
                next_redirect_url(&current, &location, hops)?
            };
            hops += 1;
            continue;
        }
        if status != StatusCode::OK {
            return Err(AppError::extension_invalid(
                "That pack did not return a source list.",
            ));
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_PACK_BYTES)
        {
            return Err(AppError::extension_invalid("That pack is too large."));
        }
        let body = read_capped(response).await?;
        let text = String::from_utf8(body)
            .map_err(|_| AppError::extension_invalid("That pack is not text."))?;
        return Ok(text);
    }
}

async fn read_capped(response: reqwest::Response) -> AppResult<Vec<u8>> {
    let mut out = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| {
            if error.is_timeout() {
                AppError::new(
                    crate::error::ErrorCode::NetworkTimeout,
                    "That pack did not answer in time.",
                )
            } else {
                AppError::extension_invalid("That pack response could not be read.")
            }
        })?;
        if out.len() as u64 + chunk.len() as u64 > MAX_PACK_BYTES {
            return Err(AppError::extension_invalid("That pack is too large."));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn pack_network_error(error: reqwest::Error) -> AppError {
    if error.is_timeout() {
        AppError::new(
            crate::error::ErrorCode::NetworkTimeout,
            "That pack did not answer in time.",
        )
    } else if error.is_connect() {
        AppError::new(
            crate::error::ErrorCode::NetworkOffline,
            "Marquee cannot reach that pack. Check the connection.",
        )
    } else {
        AppError::new(
            crate::error::ErrorCode::NetworkError,
            "The pack request failed.",
        )
    }
}

pub fn read_pack_file(path: &str) -> AppResult<String> {
    if path.is_empty() || path.len() > 4096 {
        return Err(AppError::validation("Choose a pack JSON file."));
    }
    let lower = path.to_ascii_lowercase();
    if !lower.ends_with(".json") {
        return Err(AppError::extension_package_invalid(
            "The pack must be a .json file.",
        ));
    }
    let data = std::fs::read(path)
        .map_err(|_| AppError::extension_package_invalid("The pack file could not be opened."))?;
    if data.len() as u64 > MAX_PACK_BYTES {
        return Err(AppError::extension_invalid("That pack is too large."));
    }
    String::from_utf8(data).map_err(|_| AppError::extension_invalid("That pack is not text."))
}

/// A pack uploaded through the bounded raw route. No path and no file open:
/// the route already bounds the body and the size is checked again here.
pub fn read_pack_bytes(bytes: Vec<u8>) -> AppResult<String> {
    if bytes.len() as u64 > MAX_PACK_BYTES {
        return Err(AppError::extension_invalid("That pack is too large."));
    }
    String::from_utf8(bytes).map_err(|_| AppError::extension_invalid("That pack is not text."))
}

pub fn parse_pack(text: &str) -> AppResult<(Vec<ValidEntry>, usize, Vec<String>)> {
    let value: serde_json::Value = serde_json::from_str(text)
        .map_err(|_| AppError::extension_invalid("That pack is not JSON."))?;
    let file: PackFile = serde_json::from_value(value.clone())
        .map_err(|_| AppError::extension_invalid("That pack has no sources list."))?;
    let sources = file
        .sources
        .ok_or_else(|| AppError::extension_invalid("That pack has no sources list."))?;
    let list = sources
        .as_array()
        .ok_or_else(|| AppError::extension_invalid("That pack sources must be a list."))?;
    if list.is_empty() {
        return Err(AppError::extension_invalid("That pack has no sources."));
    }
    if list.len() > MAX_PACK_SOURCES {
        return Err(AppError::extension_invalid(
            "That pack has too many sources.",
        ));
    }
    let mut valid = Vec::new();
    let mut dropped = 0usize;
    let mut warnings = Vec::new();
    for (index, entry) in list.iter().enumerate() {
        match validate_entry(entry) {
            Ok(item) => valid.push(item),
            Err(reason) => {
                dropped += 1;
                warnings.push(format!("dropped pack source {}: {reason}", index + 1));
            }
        }
    }
    if valid.is_empty() {
        return Err(AppError::extension_invalid(
            "That pack has no usable sources.",
        ));
    }
    Ok((valid, dropped, warnings))
}

fn validate_entry(value: &serde_json::Value) -> Result<ValidEntry, String> {
    let id = value
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or("missing id")?;
    check_entry_id(id).map_err(|e| e.message.clone())?;
    let name = value
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or("missing name")?;
    if name.len() > 80 {
        return Err("name is too long".to_string());
    }
    let version = value
        .get("version")
        .and_then(|v| v.as_str())
        .ok_or("missing version")?;
    if !is_semver(version) {
        return Err("version is not semver".to_string());
    }
    let description = value
        .get("description")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or("An Aether scraper. Disabled until you enable it.")
        .chars()
        .take(500)
        .collect::<String>();
    let manifest_url = value
        .get("manifestUrl")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let code = value
        .get("code")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let code_hash = value
        .get("codeSha256")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty());
    if manifest_url.is_none() && code.is_none() && code_hash.is_none() {
        return Err("a source needs a manifest URL or inline code".to_string());
    }
    if let Some(url) = manifest_url {
        if url.len() > 2048 || public_https_url(url).is_none() {
            return Err("manifest URL is not public https".to_string());
        }
    }
    if let Some(hash) = code_hash {
        if hash.len() != 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err("code hash is not 64 hex chars".to_string());
        }
    }
    let Some(code_text) = code else {
        return Err("this slice needs inline code to run".to_string());
    };
    if code_text.len() > MAX_CODE_BYTES {
        return Err("code is larger than 2 MB".to_string());
    }
    if !code_text.contains("pstream.resolve") {
        return Err("code has no pstream resolver".to_string());
    }
    let hosts_value = value
        .get("hosts")
        .or_else(|| value.get("mediaOrigins"))
        .ok_or("missing hosts")?;
    let hosts_list = hosts_value.as_array().ok_or("hosts must be a list")?;
    if hosts_list.is_empty() || hosts_list.len() > 16 {
        return Err("hosts must list 1 to 16 origins".to_string());
    }
    let mut hosts = Vec::new();
    for raw in hosts_list {
        let origin = raw.as_str().ok_or("host must be a string")?;
        let rule = HostRule::parse(origin).ok_or("host is not a usable https rule")?;
        if denied_media_host(rule.host()) {
            return Err("paid-service and DRM hosts are not allowed".to_string());
        }
        if hosts.contains(&origin.to_string()) {
            return Err("hosts contain a duplicate".to_string());
        }
        hosts.push(origin.trim().to_string());
    }
    let kinds = match value.get("kinds") {
        None => vec!["mp4".to_string(), "hls".to_string()],
        Some(list) => {
            let items = list.as_array().ok_or("kinds must be a list")?;
            if items.is_empty() {
                return Err("kinds must not be empty".to_string());
            }
            let mut out = Vec::new();
            for item in items {
                let kind = item.as_str().ok_or("kind must be a string")?;
                if kind != "mp4" && kind != "hls" {
                    return Err("kind must be mp4 or hls".to_string());
                }
                if !out.contains(&kind.to_string()) {
                    out.push(kind.to_string());
                }
            }
            out
        }
    };
    let meta = value.get("meta").and_then(|m| {
        if m.is_null() {
            return None;
        }
        let four_k = m.get("fourK").and_then(|v| v.as_bool()).unwrap_or(false);
        let dual_audio = m
            .get("dualAudio")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let subtitles = m
            .get("subtitles")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let ads = m.get("ads").and_then(|v| v.as_bool()).unwrap_or(false);
        Some(AetherMeta {
            four_k,
            dual_audio,
            subtitles,
            ads,
        })
    });
    Ok(ValidEntry {
        id: id.trim().to_string(),
        name: name.to_string(),
        version: version.trim().to_string(),
        description,
        hosts,
        kinds,
        code: code_text.to_string(),
        meta,
    })
}

fn check_entry_id(id: &str) -> AppResult<()> {
    if id.len() < 3 || id.len() > 128 {
        return Err(AppError::extension_invalid(
            "A pack source id is not valid.",
        ));
    }
    if !id.contains('.') {
        return Err(AppError::extension_invalid(
            "A pack source id is not valid.",
        ));
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '-' | '_'))
    {
        return Err(AppError::extension_invalid(
            "A pack source id is not valid.",
        ));
    }
    if id.starts_with(|c: char| !c.is_ascii_lowercase()) {
        return Err(AppError::extension_invalid(
            "A pack source id is not valid.",
        ));
    }
    if id.contains("..") {
        return Err(AppError::extension_invalid(
            "A pack source id is not valid.",
        ));
    }
    Ok(())
}

pub fn is_semver(value: &str) -> bool {
    if value.is_empty() || value.len() > 64 {
        return false;
    }
    let core = value.split(['-', '+']).next().unwrap_or("");
    let parts: Vec<&str> = core.split('.').collect();
    if parts.len() != 3 {
        return false;
    }
    parts.iter().all(|part| {
        !part.is_empty()
            && part.len() <= 10
            && part.chars().all(|c| c.is_ascii_digit())
            && !(part.len() > 1 && part.starts_with('0'))
    })
}

pub(crate) fn denied_media_host(host: &str) -> bool {
    const DENIED: &[&str] = &[
        "netflix.com",
        "hulu.com",
        "disneyplus.com",
        "max.com",
        "hbomax.com",
        "primevideo.com",
        "amazon.com",
        "paramountplus.com",
        "peacocktv.com",
        "tv.apple.com",
        "crunchyroll.com",
        "widevine.com",
        "playready.com",
        "fairplay.com",
    ];
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    DENIED
        .iter()
        .any(|denied| host == *denied || host.ends_with(&format!(".{denied}")))
}

pub fn entry_to_manifest(entry: &ValidEntry) -> AppResult<(Manifest, String)> {
    let value = serde_json::json!({
        "id": entry.id,
        "name": entry.name,
        "version": entry.version,
        "apiVersion": "1.1",
        "kind": "provider",
        "entry": "index.js",
        "capabilities": ["pstream"],
        "metadata": { "description": entry.description },
        "availability": { "regions": [] },
        "stream": { "kinds": entry.kinds },
        "legal": { "kind": "third-party-explicit" },
        "permissions": {
            "network": true,
            "mediaOrigins": entry.hosts,
            "storageKb": 128
        },
        "aether": entry.meta.as_ref().map(|m| serde_json::json!({
            "fourK": m.four_k,
            "dualAudio": m.dual_audio,
            "subtitles": m.subtitles,
            "ads": m.ads
        })).unwrap_or(serde_json::Value::Null)
    });
    let manifest: Manifest = serde_json::from_value({
        let mut with_aether = value.clone();
        if entry.meta.is_none() {
            if let Some(obj) = with_aether.as_object_mut() {
                obj.remove("aether");
            }
        }
        with_aether
    })
    .map_err(|_| AppError::extension_invalid("A pack source could not map to a manifest."))?;
    manifest.validate()?;
    Ok((manifest, entry.code.clone()))
}

// Shared bridge codegen for maker blocks without inline code.
// The output uses only net.fetch with declared origins.
// It runs in the existing sandbox with a 15s deadline and 64MB.
// Headers go through the proxy. Captions use WebVTT URLs.
// No eval. No ambient network. No torrents.
pub(crate) fn synthesized_bridge_code(hosts: &[String]) -> String {
    let origins = hosts
        .iter()
        .map(|h| serde_json::Value::String(h.clone()).to_string())
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        r##"globalThis.marquee = {{
  "pstream.resolve": async function (args) {{
    const origins = [{origins}];
    const streams = [];
    const embeds = [];
    const tmdbId = args && args.tmdbId;
    const mediaType = args && args.type;
    if (typeof tmdbId !== "number" || tmdbId <= 0) return {{ streams, embeds }};
    if (mediaType !== "movie" && mediaType !== "series") return {{ streams, embeds }};
    for (const origin of origins) {{
      try {{
        const res = await globalThis.net.fetch(origin + "/", {{ headers: {{ accept: "text/html" }} }});
        if (!res || res.status !== 200) continue;
        const body = String(res.body || "").slice(0, 200000);
        const found = body.match(/https:\/\/[A-Za-z0-9._~:/?#@!$&'()*+,;=%-]+/g) || [];
        const seen = new Set();
        for (const url of found) {{
          if (seen.has(url)) continue;
          seen.add(url);
          if (seen.size > 20) break;
          const clean = url.split("?")[0].split("#")[0].toLowerCase();
          const isMp4 = clean.endsWith(".mp4");
          const isHls = clean.endsWith(".m3u8");
          if (!isMp4 && !isHls) continue;
          let allowed = false;
          for (const item of origins) {{
            if (url === item || url.startsWith(item + "/")) {{ allowed = true; break; }}
          }}
          if (!allowed) continue;
          const captions = [];
          const vttList = body.match(/https:\/\/[A-Za-z0-9._~:/?#@!$&'()*+,;=%-]*\.vtt/g) || [];
          if (vttList.length > 0) {{
            const captionUrl = vttList[0];
            if (captionUrl === origin || captionUrl.startsWith(origin + "/")) {{
              captions.push({{ url: captionUrl, lang: "en", label: "English" }});
            }}
          }}
          streams.push({{ url, kind: isHls ? "hls" : "mp4", headers: {{ referer: origin + "/" }}, captions }});
          if (streams.length >= 4) break;
        }}
        if (streams.length > 0) break;
      }} catch (_) {{
        continue;
      }}
    }}
    return {{ streams, embeds }};
  }}
}};"##
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pack_with(sources: serde_json::Value) -> String {
        serde_json::json!({ "version": "1.0.0", "sources": sources }).to_string()
    }

    fn good_entry() -> serde_json::Value {
        serde_json::json!({
            "id": "app.marquee.aether-example",
            "name": "Example Scraper",
            "version": "1.0.0",
            "description": "An example Aether scraper.",
            "hosts": ["https://media.example.com"],
            "code": "globalThis.marquee = { \"pstream.resolve\"() { return { streams: [] }; } };",
            "meta": { "fourK": true, "dualAudio": false, "subtitles": true, "ads": false }
        })
    }

    #[test]
    fn pack_url_policy_rejects_private_userinfo_and_ports() {
        assert!(validate_pack_url("https://packs.example.com/list.json").is_ok());
        assert!(validate_pack_url("http://packs.example.com/list.json").is_err());
        assert!(validate_pack_url("https://user:secret@packs.example.com/list.json").is_err());
        assert!(validate_pack_url("https://packs.example.com:8080/list.json").is_err());
        for host in [
            "https://localhost/list.json",
            "https://127.0.0.1/list.json",
            "https://192.168.50.20/list.json",
            "https://10.50.0.4/list.json",
        ] {
            assert!(validate_pack_url(host).is_err(), "{host}");
        }
    }

    #[test]
    fn pack_rejects_paid_and_private_hosts() {
        let mut paid = good_entry();
        paid["hosts"] = serde_json::json!(["https://netflix.com"]);
        let text = pack_with(serde_json::json!([paid]));
        assert!(parse_pack(&text).is_err());

        let mut private = good_entry();
        private["hosts"] = serde_json::json!(["https://192.168.50.20"]);
        let text = pack_with(serde_json::json!([private]));
        assert!(parse_pack(&text).is_err());
    }

    #[test]
    fn bad_entry_is_dropped_and_good_entry_survives() {
        let bad = serde_json::json!({
            "id": "bad",
            "name": "",
            "version": "not-semver",
            "hosts": ["https://media.example.com"],
            "code": "globalThis.marquee = {};"
        });
        let text = pack_with(serde_json::json!([good_entry(), bad]));
        let (valid, dropped, warnings) = parse_pack(&text).expect("one valid");
        assert_eq!(valid.len(), 1);
        assert_eq!(dropped, 1);
        assert_eq!(warnings.len(), 1);
        assert_eq!(valid[0].id, "app.marquee.aether-example");
    }

    #[test]
    fn malformed_pack_returns_invalid() {
        assert_eq!(
            parse_pack("{}").expect_err("no sources").code.as_str(),
            "EXT_INVALID"
        );
        assert_eq!(
            parse_pack(r#"{"sources": "nope"}"#)
                .expect_err("not a list")
                .code
                .as_str(),
            "EXT_INVALID"
        );
        assert_eq!(
            parse_pack(r#"{"sources": []}"#)
                .expect_err("empty")
                .code
                .as_str(),
            "EXT_INVALID"
        );
        assert!(parse_pack("not json").is_err());
    }

    #[test]
    fn entry_maps_to_a_pstream_manifest() {
        let text = pack_with(serde_json::json!([good_entry()]));
        let (valid, _, _) = parse_pack(&text).expect("valid");
        let (manifest, code) = entry_to_manifest(&valid[0]).expect("manifest");
        assert_eq!(manifest.api_version, "1.1");
        assert!(manifest.capabilities().contains(&"pstream"));
        assert_eq!(
            manifest.legal.kind,
            crate::ext::manifest::LegalKind::ThirdPartyExplicit
        );
        assert!(code.contains("pstream.resolve"));
        let meta = manifest.aether.expect("meta");
        assert!(meta.four_k);
        assert!(meta.subtitles);
        assert!(!meta.ads);
    }

    #[test]
    fn redirect_hops_are_rechecked() {
        let current = Url::parse("https://packs.example.com/list.json").expect("url");
        let next = next_redirect_url(&current, "/other.json", 0).expect("same host");
        assert_eq!(next.as_str(), "https://packs.example.com/other.json");
        assert!(next_redirect_url(&current, "https://192.168.50.20/other.json", 0).is_err());
        assert!(next_redirect_url(&current, "/other.json", 3).is_err());
    }

    #[test]
    fn web_pack_url_keeps_the_allowlist() {
        assert!(validate_web_pack_url("https://packs.example.com/list.json").is_ok());
        for raw in [
            "http://packs.example.com/list.json",
            "https://user:secret@packs.example.com/list.json",
            "https://packs.example.com:8443/list.json",
            "https://localhost/list.json",
            "https://192.168.50.20/list.json",
            "https://netflix.com/list.json",
        ] {
            assert!(validate_web_pack_url(raw).is_err(), "{raw}");
        }
    }

    #[test]
    fn web_redirects_are_pinned_to_the_pack_host() {
        let current = Url::parse("https://packs.example.com/list.json").expect("url");
        assert!(next_web_redirect_url(&current, "/next.json", 0, "packs.example.com").is_ok());
        for target in [
            "https://elsewhere.example.com/list.json",
            "https://netflix.com/list.json",
            "https://192.168.50.20/list.json",
            "http://packs.example.com/list.json",
            "https://user:secret@packs.example.com/list.json",
            "https://packs.example.com:8443/list.json",
        ] {
            assert!(
                next_web_redirect_url(&current, target, 0, "packs.example.com").is_err(),
                "{target}"
            );
        }
        assert!(
            next_web_redirect_url(&current, "/next.json", MAX_REDIRECTS, "packs.example.com")
                .is_err()
        );
    }

    #[test]
    fn uploaded_pack_bytes_are_capped_and_must_be_text() {
        assert_eq!(
            read_pack_bytes(br#"{"sources":[]}"#.to_vec()).expect("text"),
            r#"{"sources":[]}"#
        );
        assert!(read_pack_bytes(vec![0xff]).is_err());
        assert!(read_pack_bytes(vec![0u8; MAX_PACK_BYTES as usize + 1]).is_err());
    }

    #[test]
    fn the_legal_sample_pack_parses_and_maps_to_a_valid_manifest() {
        let text = include_str!("../../../extensions/legal-aether-pack.json");
        let (entries, dropped, warnings) = parse_pack(text).expect("legal sample pack");
        assert_eq!(entries.len(), 1);
        assert_eq!(dropped, 0);
        assert!(warnings.is_empty());

        let (manifest, code) = entry_to_manifest(&entries[0]).expect("manifest");
        assert_eq!(manifest.id, "app.marquee.aether-legal-sample");
        assert_eq!(manifest.api_version, "1.1");
        assert!(manifest.capabilities().contains(&"pstream"));
        assert_eq!(
            manifest.legal.kind,
            crate::ext::manifest::LegalKind::ThirdPartyExplicit
        );

        let urls = [
            "https://archive.org/download/night-of-the-living-dead-1968_202508/Night%20of%20the%20Living%20Dead%201968.mp4",
            "https://media.w3.org/2010/05/sintel/trailer.mp4",
            "https://interactive-examples.mdn.mozilla.net/media/cc0-videos/flower.mp4",
        ];
        for url in urls {
            assert!(code.contains(url), "the resolver should return {url}");
            assert!(
                manifest.allows_media_url(url),
                "the manifest should allow {url}"
            );
        }
    }

    #[test]
    fn the_embed_pack_declares_both_stages_a_link_source_needs() {
        let text = include_str!("../../../extensions/embed-aether-pack.json");
        let (entries, dropped, warnings) = parse_pack(text).expect("embed sample pack");
        assert_eq!(entries.len(), 1);
        assert_eq!(dropped, 0);
        assert!(warnings.is_empty());

        let (manifest, code) = entry_to_manifest(&entries[0]).expect("manifest");
        assert_eq!(manifest.id, "app.marquee.aether-embed-sample");
        assert_eq!(manifest.api_version, "1.1");
        assert!(manifest.capabilities().contains(&"pstream"));

        // The contract a link-only source has to meet: a resolve stage that
        // returns the link, and an embed stage that turns it into a file.
        assert!(
            code.contains("pstream.resolve"),
            "a source must find a link"
        );
        assert!(
            code.contains("pstream.embed"),
            "a source that only finds a link must also resolve it"
        );

        let embed = "https://archive.org/details/night-of-the-living-dead-1968_202508";
        assert!(code.contains(embed), "the resolver should return {embed}");

        let stream =
            "https://archive.org/download/night-of-the-living-dead-1968_202508/Night%20of%20the%20Living%20Dead%201968.mp4";
        assert!(
            code.contains(stream),
            "the embed stage should return {stream}"
        );
        assert!(
            manifest.allows_media_url(stream),
            "the manifest should allow {stream}"
        );
    }

    #[test]
    fn the_template_pack_exercises_every_stage_a_source_needs() {
        let text = include_str!("../../../extensions/template-source-pack.json");
        let (entries, dropped, warnings) = parse_pack(text).expect("template pack");
        assert_eq!(entries.len(), 1);
        assert_eq!(dropped, 0);
        assert!(warnings.is_empty());

        let (manifest, code) = entry_to_manifest(&entries[0]).expect("manifest");
        assert_eq!(manifest.id, "app.marquee.source-template");
        assert_eq!(manifest.api_version, "1.1");
        assert!(manifest.capabilities().contains(&"pstream"));

        // Both stages, so a title whose resolve only finds a link still plays.
        assert!(code.contains("pstream.resolve"));
        assert!(code.contains("pstream.embed"));
        // Season and episode have to reach the resolver.
        assert!(code.contains("args.season"));
        assert!(code.contains("args.episode"));
        // A header routes through the loopback proxy; a caption needs an origin.
        assert!(code.contains("headers"));
        assert!(code.contains("captions"));

        // Every asset the template hands back sits inside the declared hosts.
        for url in [
            "https://archive.org/download/night-of-the-living-dead-1968_202508/Night%20of%20the%20Living%20Dead%201968.mp4",
            "https://media.w3.org/2010/05/sintel/trailer.mp4",
            "https://archive.org/download/Sintel/sintel-2048-surround_512kb.mp4",
            "https://interactive-examples.mdn.mozilla.net/media/examples/friday.vtt",
        ] {
            assert!(
                manifest.allows_media_url(url),
                "the template must allow {url}"
            );
        }
    }
}
