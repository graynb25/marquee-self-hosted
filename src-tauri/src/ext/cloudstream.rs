// CloudStream plugins.json import. A plugins.json file is a JSON array of
// CloudStream CS3 JVM plugin rows. Marquee never fetches a .cs3 or .jar file
// and never runs JVM code. Each legal row maps to one disabled community
// package with official hosts only. Installer rows map to guidance only and
// never become packages. No plugins host is bundled. The user pastes a URL.

use std::time::Duration;

use futures_util::StreamExt;
use reqwest::{redirect::Policy, StatusCode, Url};
use serde::Serialize;

use crate::error::{AppError, AppResult};
use crate::ext::manifest::{LegalKind, Manifest};

pub const MAX_PLUGINS_BYTES: u64 = 5 * 1024 * 1024;
pub const MAX_REDIRECTS: usize = 3;
pub const MAX_PLUGIN_ROWS: usize = 64;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudstreamEntryPreview {
    pub id: String,
    pub name: String,
    pub version: String,
    pub kind: String,
    pub hosts: Vec<String>,
    pub legal_kind: String,
    pub installable: bool,
    pub generated: bool,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudstreamPreview {
    pub registry: String,
    pub source_url: String,
    pub version: String,
    pub entries: Vec<CloudstreamEntryPreview>,
    pub dropped: usize,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct CloudstreamPackage {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub hosts: Vec<String>,
    pub legal_kind: LegalKind,
    pub network: bool,
    pub kinds: Vec<String>,
    pub code: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BridgeKind {
    Playable,
    Handoff,
}

pub fn validate_plugins_url(raw: &str) -> AppResult<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::validation("Enter the plugins list URL."));
    }
    if trimmed.len() > 2048 {
        return Err(AppError::validation("That plugins list URL is too long."));
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(AppError::validation(
            "A plugins list URL cannot contain spaces or control characters.",
        ));
    }
    let url = Url::parse(trimmed)
        .map_err(|_| AppError::validation("That plugins list URL is not valid."))?;
    check_plugins_origin(&url)?;
    Ok(url)
}

fn check_plugins_origin(url: &Url) -> AppResult<()> {
    if url.scheme() != "https" {
        return Err(AppError::validation("A plugins list URL must use https."));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(AppError::extension_denied(
            "A plugins list URL cannot include a username or password.",
        ));
    }
    if url.port().is_some() {
        return Err(AppError::extension_denied(
            "A plugins list URL must use the default https port.",
        ));
    }
    let Some(host) = url.host_str() else {
        return Err(AppError::validation("A plugins list URL needs a host."));
    };
    if host.is_empty() || crate::ext::net::is_private_host(host) {
        return Err(AppError::extension_denied(
            "That plugins host is private. Lists must live on a public host.",
        ));
    }
    Ok(())
}

pub fn next_redirect_url(current: &Url, location: &str, hops: usize) -> AppResult<Url> {
    if hops >= MAX_REDIRECTS {
        return Err(AppError::extension_denied(
            "That plugins list redirects too many times.",
        ));
    }
    let trimmed = location.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return Err(AppError::extension_invalid(
            "That plugins list returned a redirect Marquee cannot follow.",
        ));
    }
    let next = current
        .join(trimmed)
        .map_err(|_| AppError::extension_invalid("That plugins list redirect is not valid."))?;
    check_plugins_origin(&next).map_err(|_| {
        AppError::extension_denied("That plugins list redirects to a host Marquee cannot use.")
    })?;
    Ok(next)
}

pub async fn fetch_plugins(url: &Url, version: &str) -> AppResult<String> {
    let http = crate::outbound::public()
        .user_agent(format!("Marquee/{version}"))
        .timeout(Duration::from_secs(10))
        .connect_timeout(Duration::from_secs(5))
        .redirect(Policy::none())
        .build()
        .map_err(|_| AppError::internal("The plugins list network client could not start."))?;
    let mut current = url.clone();
    let mut hops = 0;
    loop {
        let response = http
            .get(current.clone())
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(plugins_network_error)?;
        let status = response.status();
        if status.is_redirection() {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| {
                    AppError::extension_invalid("That plugins list redirect has no target.")
                })?
                .to_string();
            current = next_redirect_url(&current, &location, hops)?;
            hops += 1;
            continue;
        }
        if status != StatusCode::OK {
            return Err(AppError::extension_invalid(
                "That plugins list did not return a plugin list.",
            ));
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_PLUGINS_BYTES)
        {
            return Err(AppError::extension_invalid(
                "That plugins list is too large.",
            ));
        }
        let body = read_capped(response).await?;
        let text = String::from_utf8(body)
            .map_err(|_| AppError::extension_invalid("That plugins list is not text."))?;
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
                    "That plugins list did not answer in time.",
                )
            } else {
                AppError::extension_invalid("That plugins list response could not be read.")
            }
        })?;
        if out.len() as u64 + chunk.len() as u64 > MAX_PLUGINS_BYTES {
            return Err(AppError::extension_invalid(
                "That plugins list is too large.",
            ));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn plugins_network_error(error: reqwest::Error) -> AppError {
    if error.is_timeout() {
        AppError::new(
            crate::error::ErrorCode::NetworkTimeout,
            "That plugins list did not answer in time.",
        )
    } else if error.is_connect() {
        AppError::new(
            crate::error::ErrorCode::NetworkOffline,
            "Marquee cannot reach that plugins list. Check the connection.",
        )
    } else {
        AppError::new(
            crate::error::ErrorCode::NetworkError,
            "The plugins list request failed.",
        )
    }
}

/// Fetch a plugins.json list and split it into a preview plus installable
/// packages. The preview lists every named row. Only Source rows install.
pub async fn load_plugins(
    source: &str,
    app_version: &str,
) -> AppResult<(CloudstreamPreview, Vec<CloudstreamPackage>)> {
    let url = validate_plugins_url(source)?;
    let text = fetch_plugins(&url, app_version).await?;
    parse_plugins(&text, &url)
}

pub fn parse_plugins(
    text: &str,
    source: &Url,
) -> AppResult<(CloudstreamPreview, Vec<CloudstreamPackage>)> {
    let value: serde_json::Value = serde_json::from_str(text)
        .map_err(|_| AppError::extension_invalid("That plugins list is not JSON."))?;
    let rows = value
        .as_array()
        .ok_or_else(|| AppError::extension_invalid("That plugins list is not a plugin array."))?;
    if rows.is_empty() {
        return Err(AppError::extension_invalid(
            "That plugins list has no plugins.",
        ));
    }
    if rows.len() > MAX_PLUGIN_ROWS {
        return Err(AppError::extension_invalid(
            "That plugins list has too many plugins.",
        ));
    }
    let mut entries = Vec::new();
    let mut packages = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut dropped = 0usize;
    let mut warnings = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        let row_no = index + 1;
        match parse_row(row, row_no) {
            Ok((mut entry, package)) => {
                if seen.contains(&entry.id) {
                    dropped += 1;
                    warnings.push(format!(
                        "dropped plugin row {row_no}: duplicate id {}.",
                        entry.id
                    ));
                    entry.kind = "unsupported".to_string();
                    entry.installable = false;
                    entry.generated = false;
                    entry.hosts.clear();
                    entry.note = Some("Duplicate id. Only the first row is kept.".to_string());
                    entries.push(entry);
                    continue;
                }
                seen.push(entry.id.clone());
                if let Some(package) = package {
                    packages.push(package);
                } else {
                    dropped += 1;
                    let reason = entry.note.clone().unwrap_or_default();
                    if reason.is_empty() {
                        warnings.push(format!("dropped plugin row {row_no}: guidance only."));
                    } else {
                        warnings.push(format!("dropped plugin row {row_no}: {reason}"));
                    }
                }
                entries.push(entry);
            }
            Err(reason) => {
                dropped += 1;
                warnings.push(format!("dropped plugin row {row_no}: {reason}"));
            }
        }
    }
    let host = source.host_str().unwrap_or_default();
    let registry = format!("{host}{}", source.path());
    Ok((
        CloudstreamPreview {
            registry,
            source_url: source.to_string(),
            version: "1.0.0".to_string(),
            entries,
            dropped,
            warnings,
        },
        packages,
    ))
}

fn parse_row(
    row: &serde_json::Value,
    row_no: usize,
) -> Result<(CloudstreamEntryPreview, Option<CloudstreamPackage>), String> {
    let name = row
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .or_else(|| {
            row.get("internalName")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|v| !v.is_empty())
        })
        .ok_or("missing name")?;
    if name.len() > 80 {
        return Err("name is too long".to_string());
    }
    let url = row
        .get("url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or("missing url")?;
    if !url.to_ascii_lowercase().ends_with(".cs3")
        || crate::ext::net::public_https_url(url).is_none()
    {
        return Err("url is not a public https .cs3 link".to_string());
    }
    let version_raw = row.get("version").ok_or("missing version")?;
    let version = normalize_version(version_raw).ok_or("version is not usable")?;
    let status = row.get("status").and_then(|v| v.as_u64()).unwrap_or(0);
    let internal = row
        .get("internalName")
        .and_then(|v| v.as_str())
        .unwrap_or(name);
    let id = format!("app.marquee.cloudstream-{}", slugify(internal, row_no));
    let description = row
        .get("description")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or("A CloudStream plugin row.");
    let language = row
        .get("language")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty());
    if status != 1 {
        return Ok((
            CloudstreamEntryPreview {
                id,
                name: name.to_string(),
                version,
                kind: "unsupported".to_string(),
                hosts: Vec::new(),
                legal_kind: "unknown".to_string(),
                installable: false,
                generated: false,
                note: Some("Status is not 1, so it is skipped.".to_string()),
            },
            None,
        ));
    }
    if is_installer(name, description, language) {
        return Ok((
            CloudstreamEntryPreview {
                id,
                name: name.to_string(),
                version,
                kind: "installer".to_string(),
                hosts: Vec::new(),
                legal_kind: "unknown".to_string(),
                installable: false,
                generated: false,
                note: Some(
                    "Installer row. Guidance only. It adds repo lists and never becomes a package."
                        .to_string(),
                ),
            },
            None,
        ));
    }
    match official_plan(name, description) {
        Ok((hosts, legal, bridge)) => {
            for host in &hosts {
                let rule = crate::ext::net::HostRule::parse(host)
                    .ok_or("an official host is not a usable https rule")?;
                if crate::ext::aether::denied_media_host(rule.host()) {
                    return Err("paid-service and DRM hosts are not allowed".to_string());
                }
            }
            let network = bridge == BridgeKind::Playable;
            let kinds = match bridge {
                BridgeKind::Playable => vec!["mp4".to_string(), "hls".to_string()],
                BridgeKind::Handoff => vec!["mp4".to_string()],
            };
            let code = match bridge {
                BridgeKind::Playable => crate::ext::aether::synthesized_bridge_code(&hosts),
                BridgeKind::Handoff => handoff_bridge_code(&hosts),
            };
            let package = CloudstreamPackage {
                id: id.clone(),
                name: pretty_name(name),
                version: version.clone(),
                description: package_description(name, legal),
                hosts: hosts.clone(),
                legal_kind: legal,
                network,
                kinds,
                code,
            };
            let note = match legal {
                LegalKind::PublicDomain => {
                    "Public domain. Streams resolve inside archive.org origins.".to_string()
                }
                _ => "Official free. Opens official pages. No DRM playback.".to_string(),
            };
            Ok((
                CloudstreamEntryPreview {
                    id,
                    name: name.to_string(),
                    version,
                    kind: "source".to_string(),
                    hosts,
                    legal_kind: legal.as_str().to_string(),
                    installable: true,
                    generated: true,
                    note: Some(note),
                },
                Some(package),
            ))
        }
        Err(note) => Ok((
            CloudstreamEntryPreview {
                id,
                name: name.to_string(),
                version,
                kind: "unsupported".to_string(),
                hosts: Vec::new(),
                legal_kind: "unknown".to_string(),
                installable: false,
                generated: false,
                note: Some(note.to_string()),
            },
            None,
        )),
    }
}

fn normalize_version(raw: &serde_json::Value) -> Option<String> {
    if let Some(number) = raw.as_u64() {
        if number > 10_000 {
            return None;
        }
        return Some(format!("{number}.0.0"));
    }
    let text = raw.as_str()?.trim();
    let core = text.strip_prefix(['v', 'V']).unwrap_or(text);
    if core.is_empty() || core.len() > 64 {
        return None;
    }
    if crate::ext::aether::is_semver(core) {
        return Some(core.to_string());
    }
    let parts: Vec<&str> = core.split('.').collect();
    if parts.len() == 2
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 10 && p.chars().all(|c| c.is_ascii_digit()))
    {
        return Some(format!("{core}.0"));
    }
    if parts.len() == 1
        && parts[0].len() <= 10
        && !parts[0].is_empty()
        && parts[0].chars().all(|c| c.is_ascii_digit())
    {
        return Some(format!("{core}.0.0"));
    }
    None
}

fn slugify(raw: &str, row_no: usize) -> String {
    let lower = raw.to_ascii_lowercase();
    let stripped = lower.strip_suffix("provider").unwrap_or(&lower);
    let mut slug = String::new();
    let mut dash = false;
    for ch in stripped.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch);
            dash = false;
        } else if !slug.is_empty() && !dash {
            slug.push('-');
            dash = true;
        }
    }
    let slug = slug.trim_matches('-').to_string();
    if slug.is_empty() {
        return format!("plugin-{row_no}");
    }
    slug.chars().take(48).collect()
}

fn pretty_name(raw: &str) -> String {
    let base = raw.strip_suffix("Provider").unwrap_or(raw);
    let spaced = base
        .chars()
        .fold(String::new(), |mut out, ch| {
            if ch.is_ascii_uppercase() && !out.is_empty() {
                out.push(' ');
            }
            out.push(ch);
            out
        })
        .trim()
        .to_string();
    if spaced.is_empty() {
        return raw.chars().take(80).collect();
    }
    spaced.chars().take(80).collect()
}

fn is_installer(name: &str, description: &str, language: Option<&str>) -> bool {
    let lower_name = name.to_ascii_lowercase();
    let lower_desc = description.to_ascii_lowercase();
    let adds_repos = lower_desc.contains("repositor")
        && (lower_desc.contains("add")
            || lower_desc.contains("install")
            || lower_desc.contains("refresh"));
    if adds_repos {
        return true;
    }
    if lower_name.contains("megaprovider") || lower_name.contains("megarepo") {
        return true;
    }
    let bundle = lower_name.contains("mega")
        || lower_name.contains("installer")
        || lower_name.contains("all-repo")
        || lower_name.contains("allrepo");
    if bundle && language.is_none() {
        return true;
    }
    lower_desc.contains("uninstall after one run")
}

/// Map a plugin name to official hosts. Only well known official hosts are
/// returned. Anything else maps to guidance so no host is ever invented.
fn official_plan(
    name: &str,
    description: &str,
) -> Result<(Vec<String>, LegalKind, BridgeKind), &'static str> {
    let slug = name.to_ascii_lowercase();
    let paid = [
        "netflix",
        "hulu",
        "disney",
        "hbomax",
        "primevideo",
        "paramount",
        "peacock",
        "appletv",
        "crunchyroll",
        "wetv",
    ];
    if paid.iter().any(|token| slug.contains(token)) {
        return Err("Paid service. Use the official handoff instead. Nothing is installed.");
    }
    if slug == "max" || slug.contains("-max") || slug.contains("max-") {
        return Err("Paid service. Use the official handoff instead. Nothing is installed.");
    }
    let lower_desc = description.to_ascii_lowercase();
    if lower_desc.contains("widevine")
        || lower_desc.contains("playready")
        || lower_desc.contains("fairplay")
        || lower_desc.contains(" drm")
    {
        return Err("DRM rows are not allowed. Nothing is installed.");
    }
    if slug.contains("internetarchive") {
        return Ok((
            vec!["https://archive.org".to_string()],
            LegalKind::PublicDomain,
            BridgeKind::Playable,
        ));
    }
    if slug.contains("youtube") {
        return Ok((
            vec!["https://www.youtube.com".to_string()],
            LegalKind::OfficialFree,
            BridgeKind::Handoff,
        ));
    }
    if slug.contains("twitch") {
        return Ok((
            vec!["https://www.twitch.tv".to_string()],
            LegalKind::OfficialFree,
            BridgeKind::Handoff,
        ));
    }
    if slug.contains("dailymotion") {
        return Ok((
            vec!["https://www.dailymotion.com".to_string()],
            LegalKind::OfficialFree,
            BridgeKind::Handoff,
        ));
    }
    if slug.contains("invidious") {
        return Err(
            "No fixed official host. Instances vary, so nothing was invented. Open an official page instead.",
        );
    }
    Err("No verified official host. Nothing was invented.")
}

fn package_description(name: &str, legal: LegalKind) -> String {
    let base = match legal {
        LegalKind::PublicDomain => {
            format!("Mapped from CloudStream {name}. CS3 jars never run. Disabled until you enable it.")
        }
        _ => format!(
            "Mapped from CloudStream {name}. CS3 jars never run. Opens official pages. No DRM playback. Disabled until you enable it."
        ),
    };
    base.chars().take(500).collect()
}

/// Handoff bridge code. It returns official pages as embeds and no streams.
/// There is no fetch, no eval and no DRM playback. Handoff opens pages
/// through extension_open on the desktop.
pub(crate) fn handoff_bridge_code(hosts: &[String]) -> String {
    let origins = hosts
        .iter()
        .map(|h| serde_json::Value::String(h.clone()).to_string())
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        r##"globalThis.marquee = {{
  "pstream.resolve": async function () {{
    const origins = [{origins}];
    const embeds = [];
    for (const origin of origins) {{
      embeds.push(origin + "/");
    }}
    return {{ streams: [], embeds }};
  }}
}};"##
    )
}

pub fn package_to_manifest(package: &CloudstreamPackage) -> AppResult<(Manifest, String)> {
    let value = serde_json::json!({
        "id": package.id,
        "name": package.name,
        "version": package.version,
        "apiVersion": "1.1",
        "kind": "provider",
        "entry": "index.js",
        "capabilities": ["pstream"],
        "metadata": { "description": package.description },
        "availability": { "regions": [] },
        "stream": { "kinds": package.kinds },
        "legal": { "kind": package.legal_kind.as_str() },
        "permissions": {
            "network": package.network,
            "mediaOrigins": package.hosts,
            "storageKb": 128
        }
    });
    let manifest: Manifest = serde_json::from_value(value)
        .map_err(|_| AppError::extension_invalid("A plugin row could not map to a manifest."))?;
    manifest.validate()?;
    Ok((manifest, package.code.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plugins_url() -> Url {
        Url::parse("https://example.com/plugins.json").expect("url")
    }

    fn recloudstream_fixture() -> String {
        serde_json::json!([
            {
                "name": "DailymotionProvider",
                "internalName": "DailymotionProvider",
                "url": "https://example.com/builds/DailymotionProvider.cs3",
                "jarUrl": "https://example.com/builds/DailymotionProvider.jar",
                "version": 4,
                "status": 1,
                "description": "Watch content from Dailymotion"
            },
            {
                "name": "InternetArchiveProvider",
                "internalName": "InternetArchiveProvider",
                "url": "https://example.com/builds/InternetArchiveProvider.cs3",
                "jarUrl": "https://example.com/builds/InternetArchiveProvider.jar",
                "version": 1,
                "status": 1,
                "description": "Watch content from the Internet Archive at archive.org"
            },
            {
                "name": "InvidiousProvider",
                "internalName": "InvidiousProvider",
                "url": "https://example.com/builds/InvidiousProvider.cs3",
                "jarUrl": "https://example.com/builds/InvidiousProvider.jar",
                "version": 9,
                "status": 1,
                "description": "Watch content from any invidious instance"
            },
            {
                "name": "TwitchProvider",
                "internalName": "TwitchProvider",
                "url": "https://example.com/builds/TwitchProvider.cs3",
                "jarUrl": "https://example.com/builds/TwitchProvider.jar",
                "version": 2,
                "status": 1,
                "description": "Watch livestreams from Twitch"
            },
            {
                "name": "YoutubeProvider",
                "internalName": "YoutubeProvider",
                "url": "https://example.com/builds/YoutubeProvider.cs3",
                "jarUrl": "https://example.com/builds/YoutubeProvider.jar",
                "version": 1,
                "status": 1,
                "description": "Watch Youtube in Cloudstream"
            }
        ])
        .to_string()
    }

    fn megarepo_fixture() -> String {
        serde_json::json!([
            {
                "name": "MegaProvider",
                "internalName": "MegaProvider",
                "url": "https://example.com/builds/MegaProvider.cs3",
                "version": 2,
                "status": 1,
                "language": "en",
                "description": "This plugin adds all repositories each time the app is opened. Uninstall after one run if you do not want all repositories."
            }
        ])
        .to_string()
    }

    #[test]
    fn plugins_url_policy_rejects_private_userinfo_and_ports() {
        assert!(validate_plugins_url("https://example.com/plugins.json").is_ok());
        assert!(validate_plugins_url("http://example.com/plugins.json").is_err());
        assert!(validate_plugins_url("https://user:secret@example.com/plugins.json").is_err());
        assert!(validate_plugins_url("https://example.com:8080/plugins.json").is_err());
        for host in [
            "https://localhost/plugins.json",
            "https://127.0.0.1/plugins.json",
            "https://192.168.50.20/plugins.json",
        ] {
            assert!(validate_plugins_url(host).is_err(), "{host}");
        }
    }

    #[test]
    fn recloudstream_rows_map_to_four_usable_and_one_guidance() {
        let (preview, packages) =
            parse_plugins(&recloudstream_fixture(), &plugins_url()).expect("parse");
        assert_eq!(packages.len(), 4);
        assert_eq!(preview.entries.len(), 5);
        assert_eq!(preview.dropped, 1);
        let ids: Vec<&str> = packages.iter().map(|p| p.id.as_str()).collect();
        assert!(ids.contains(&"app.marquee.cloudstream-dailymotion"));
        assert!(ids.contains(&"app.marquee.cloudstream-internetarchive"));
        assert!(ids.contains(&"app.marquee.cloudstream-twitch"));
        assert!(ids.contains(&"app.marquee.cloudstream-youtube"));
        let archive = packages
            .iter()
            .find(|p| p.id == "app.marquee.cloudstream-internetarchive")
            .expect("archive");
        assert_eq!(archive.legal_kind, LegalKind::PublicDomain);
        assert_eq!(archive.hosts, vec!["https://archive.org".to_string()]);
        assert!(archive.network);
        let youtube = packages
            .iter()
            .find(|p| p.id == "app.marquee.cloudstream-youtube")
            .expect("youtube");
        assert_eq!(youtube.legal_kind, LegalKind::OfficialFree);
        assert!(!youtube.network);
        assert!(youtube.code.contains("pstream.resolve"));
        let guidance = preview
            .entries
            .iter()
            .find(|e| e.id == "app.marquee.cloudstream-invidious")
            .expect("invidious");
        assert_eq!(guidance.kind, "unsupported");
        assert!(!guidance.installable);
        assert!(guidance
            .note
            .as_deref()
            .unwrap_or_default()
            .contains("host"));
        for package in &packages {
            let (manifest, code) = package_to_manifest(package).expect("manifest");
            assert_eq!(manifest.api_version, "1.1");
            assert!(manifest.capabilities().contains(&"pstream"));
            assert!(code.contains("pstream.resolve"));
        }
    }

    #[test]
    fn megarepo_installer_maps_to_guidance_only() {
        let (preview, packages) =
            parse_plugins(&megarepo_fixture(), &plugins_url()).expect("parse");
        assert!(packages.is_empty());
        assert_eq!(preview.entries.len(), 1);
        assert_eq!(preview.dropped, 1);
        let entry = &preview.entries[0];
        assert_eq!(entry.kind, "installer");
        assert!(!entry.installable);
        assert!(!entry.generated);
        assert!(entry
            .note
            .as_deref()
            .unwrap_or_default()
            .contains("Guidance only"));
    }

    #[test]
    fn bad_rows_are_dropped_and_a_good_row_survives() {
        let text = serde_json::json!([
            {
                "name": "YoutubeProvider",
                "url": "https://example.com/builds/YoutubeProvider.cs3",
                "version": 1,
                "status": 1,
                "description": "Watch Youtube in Cloudstream"
            },
            {
                "name": "MissingUrl",
                "version": 1,
                "status": 1,
                "description": "No url row."
            },
            {
                "name": "DisabledProvider",
                "url": "https://example.com/builds/DisabledProvider.cs3",
                "version": 1,
                "status": 0,
                "description": "Disabled row."
            },
            {
                "name": "BadVersion",
                "url": "https://example.com/builds/BadVersion.cs3",
                "version": "not-a-version!!!!!!!!!!",
                "status": 1,
                "description": "Bad version row."
            }
        ])
        .to_string();
        let (preview, packages) = parse_plugins(&text, &plugins_url()).expect("parse");
        assert_eq!(packages.len(), 1);
        assert_eq!(packages[0].id, "app.marquee.cloudstream-youtube");
        assert_eq!(preview.dropped, 3);
        assert_eq!(preview.warnings.len(), 3);
    }

    #[test]
    fn paid_rows_are_rejected() {
        let text = serde_json::json!([
            {
                "name": "NetflixProvider",
                "url": "https://example.com/builds/NetflixProvider.cs3",
                "version": 1,
                "status": 1,
                "description": "Watch Netflix."
            }
        ])
        .to_string();
        let (preview, packages) = parse_plugins(&text, &plugins_url()).expect("parse");
        assert!(packages.is_empty());
        assert_eq!(preview.entries.len(), 1);
        assert_eq!(preview.entries[0].kind, "unsupported");
        assert!(preview.entries[0]
            .note
            .as_deref()
            .unwrap_or_default()
            .contains("Paid service"));
    }

    #[test]
    fn malformed_lists_return_invalid() {
        assert_eq!(
            parse_plugins("{}", &plugins_url())
                .expect_err("not an array")
                .code
                .as_str(),
            "EXT_INVALID"
        );
        assert_eq!(
            parse_plugins("[]", &plugins_url())
                .expect_err("empty")
                .code
                .as_str(),
            "EXT_INVALID"
        );
        assert!(parse_plugins("not json", &plugins_url()).is_err());
    }

    #[test]
    fn version_numbers_normalize_to_semver() {
        assert_eq!(
            normalize_version(&serde_json::json!(4)).as_deref(),
            Some("4.0.0")
        );
        assert_eq!(
            normalize_version(&serde_json::json!("1.2")).as_deref(),
            Some("1.2.0")
        );
        assert_eq!(
            normalize_version(&serde_json::json!("1.2.3")).as_deref(),
            Some("1.2.3")
        );
        assert!(normalize_version(&serde_json::json!("nope!!!!!!!!")).is_none());
        assert!(normalize_version(&serde_json::json!(99999999)).is_none());
    }

    #[test]
    fn redirect_hops_are_rechecked() {
        let current = Url::parse("https://example.com/plugins.json").expect("url");
        let next = next_redirect_url(&current, "/other.json", 0).expect("same host");
        assert_eq!(next.as_str(), "https://example.com/other.json");
        assert!(next_redirect_url(&current, "https://192.168.50.20/other.json", 0).is_err());
        assert!(next_redirect_url(&current, "/other.json", 3).is_err());
    }
}
