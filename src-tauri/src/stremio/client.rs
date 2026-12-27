use std::time::Duration;

use futures_util::StreamExt;
use reqwest::redirect::Policy;
use reqwest::{Client, StatusCode, Url};
use serde_json::Value;

use crate::error::{AppError, AppResult};
use crate::outbound::is_private_host;

/// Cap for one manifest download. A manifest is small JSON; anything larger is
/// rejected before it can fill memory.
pub const MAX_MANIFEST_BYTES: u64 = 5 * 1024 * 1024;

/// Cap for one meta response. Meta JSON is small and stays in memory.
pub const MAX_META_BYTES: u64 = 2 * 1024 * 1024;

/// Timeout for one meta request in seconds.
pub const META_TIMEOUT_SECS: u64 = 5;

/// Maximum redirect hops followed when fetching a manifest. Every hop is
/// rechecked against the manifest URL policy.
pub const MAX_REDIRECTS: usize = 3;

const ALLOWED_RESOURCES: &[&str] = &["catalog", "meta", "stream", "subtitles", "addon_catalog"];
const ALLOWED_TYPES: &[&str] = &["movie", "series"];

/// A manifest that passed every static check. The raw JSON travels with it so
/// the row stores exactly what the addon returned.
#[derive(Debug, Clone)]
pub struct ValidatedManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub resources: Vec<String>,
    pub types: Vec<String>,
    pub prefixes: Vec<String>,
    pub raw_json: String,
}

/// Check a user entered manifest URL. Only public HTTPS origins pass. Private
/// hosts, userinfo and non default ports are denied. No request is sent here.
pub fn validate_manifest_url(raw: &str) -> AppResult<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::validation("Enter the addon manifest URL."));
    }
    if trimmed.len() > 2048 {
        return Err(AppError::validation("That manifest URL is too long."));
    }
    if trimmed
        .chars()
        .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err(AppError::validation(
            "A manifest URL cannot contain spaces or control characters.",
        ));
    }
    let url =
        Url::parse(trimmed).map_err(|_| AppError::validation("That manifest URL is not valid."))?;
    check_manifest_origin(&url)?;
    Ok(url)
}

fn check_manifest_origin(url: &Url) -> AppResult<()> {
    if url.scheme() != "https" {
        return Err(AppError::validation(
            "An addon manifest URL must use https.",
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(AppError::extension_denied(
            "A manifest URL cannot include a username or password.",
        ));
    }
    if url.port().is_some() {
        return Err(AppError::extension_denied(
            "A manifest URL must use the default https port.",
        ));
    }
    let Some(host) = url.host_str() else {
        return Err(AppError::validation("A manifest URL needs a host."));
    };
    let normalized = host.trim_end_matches('.').to_ascii_lowercase();
    if normalized.is_empty() || is_private_host(&normalized) {
        return Err(AppError::extension_denied(
            "That manifest host is private. Addons must live on a public host.",
        ));
    }
    Ok(())
}

/// Resolve one redirect hop and recheck the policy. Relative locations resolve
/// against the current URL. A downgrade, a private host or a hop past the limit
/// is denied. Pure so the policy is testable without network.
pub fn next_redirect_url(current: &Url, location: &str, hops: usize) -> AppResult<Url> {
    if hops >= MAX_REDIRECTS {
        return Err(AppError::extension_denied(
            "That addon redirects too many times.",
        ));
    }
    let trimmed = location.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return Err(AppError::extension_invalid(
            "That addon returned a redirect Marquee cannot follow.",
        ));
    }
    let next = current
        .join(trimmed)
        .map_err(|_| AppError::extension_invalid("That addon redirect is not valid."))?;
    check_manifest_origin(&next).map_err(|_| {
        AppError::extension_denied("That addon redirects to a host Marquee cannot use.")
    })?;
    Ok(next)
}

/// Fetch and validate a manifest. The caller passes the already validated
/// manifest URL. Timeout is 10 seconds, the body is capped at 5 MB and every
/// redirect hop is rechecked.
pub async fn fetch_manifest(manifest_url: &Url, version: &str) -> AppResult<ValidatedManifest> {
    let http = crate::outbound::public()
        .user_agent(format!("Marquee/{version}"))
        .timeout(Duration::from_secs(10))
        .connect_timeout(Duration::from_secs(5))
        .redirect(Policy::none())
        .build()
        .map_err(|_| AppError::internal("The addon network client could not start."))?;

    let mut url = manifest_url.clone();
    let mut hops = 0;
    loop {
        let response = http
            .get(url.clone())
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(manifest_network_error)?;
        let status = response.status();
        if status.is_redirection() {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| AppError::extension_invalid("That addon redirect has no target."))?
                .to_string();
            url = next_redirect_url(&url, &location, hops)?;
            hops += 1;
            continue;
        }
        if status != StatusCode::OK {
            return Err(AppError::extension_invalid(
                "That addon did not return a manifest.",
            ));
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_MANIFEST_BYTES)
        {
            return Err(AppError::extension_invalid(
                "That addon manifest is too large.",
            ));
        }
        let body = read_capped(response).await?;
        let text = String::from_utf8(body)
            .map_err(|_| AppError::extension_invalid("That addon manifest is not text."))?;
        let json: Value = serde_json::from_str(&text)
            .map_err(|_| AppError::extension_invalid("That addon manifest is not JSON."))?;
        return validate_manifest(&json, &text);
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
                    "That addon did not answer in time.",
                )
            } else {
                AppError::extension_invalid("That addon response could not be read.")
            }
        })?;
        if out.len() as u64 + chunk.len() as u64 > MAX_MANIFEST_BYTES {
            return Err(AppError::extension_invalid(
                "That addon manifest is too large.",
            ));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn manifest_network_error(error: reqwest::Error) -> AppError {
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

/// Validate manifest JSON without network. The id is 3 to 128 chars, the
/// version is semver, resource names and types must come from the known sets,
/// and any declared id prefixes must be non empty.
pub fn validate_manifest(json: &Value, raw: &str) -> AppResult<ValidatedManifest> {
    let id = json
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| AppError::extension_invalid("That addon manifest has no id."))?;
    validate_manifest_id(id)?;

    let name = json
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AppError::extension_invalid("That addon manifest has no name."))?;
    if name.len() > 256 {
        return Err(AppError::extension_invalid("That addon name is too long."));
    }

    let version = json
        .get("version")
        .and_then(Value::as_str)
        .ok_or_else(|| AppError::extension_invalid("That addon manifest has no version."))?;
    if !is_semver(version) {
        return Err(AppError::extension_invalid(
            "That addon version is not semver.",
        ));
    }

    let resources_value = json
        .get("resources")
        .ok_or_else(|| AppError::extension_invalid("That addon manifest lists no resources."))?;
    let (resources, mut prefixes) = parse_resources(resources_value)?;
    let has_usable = resources
        .iter()
        .any(|name| name == "catalog" || name == "meta" || name == "stream" || name == "subtitles");
    if !has_usable {
        return Err(AppError::extension_invalid(
            "That addon offers no catalogue, metadata, streams or subtitles.",
        ));
    }

    let mut types = Vec::new();
    if let Some(types_value) = json.get("types") {
        let list = types_value.as_array().ok_or_else(|| {
            AppError::extension_invalid("That addon manifest types are not a list.")
        })?;
        for entry in list {
            let name = entry.as_str().ok_or_else(|| {
                AppError::extension_invalid("That addon manifest types must be strings.")
            })?;
            if !ALLOWED_TYPES.contains(&name) {
                return Err(AppError::extension_invalid(
                    "That addon lists a type Marquee does not support.",
                ));
            }
            if !types.contains(&name.to_string()) {
                types.push(name.to_string());
            }
        }
    }

    if let Some(top) = json.get("idPrefixes") {
        prefixes = parse_prefixes(top)?;
    }
    prefixes.sort();
    prefixes.dedup();

    Ok(ValidatedManifest {
        id: id.to_string(),
        name: name.to_string(),
        version: version.to_string(),
        resources,
        types,
        prefixes,
        raw_json: raw.to_string(),
    })
}

fn validate_manifest_id(id: &str) -> AppResult<()> {
    if id.len() < 3 || id.len() > 128 {
        return Err(AppError::extension_invalid(
            "That addon id must be 3 to 128 characters.",
        ));
    }
    let ok = id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-');
    if !ok {
        return Err(AppError::extension_invalid(
            "That addon id uses characters Marquee does not accept.",
        ));
    }
    Ok(())
}

fn parse_resources(value: &Value) -> AppResult<(Vec<String>, Vec<String>)> {
    let list = value.as_array().ok_or_else(|| {
        AppError::extension_invalid("That addon manifest resources are not a list.")
    })?;
    if list.is_empty() {
        return Err(AppError::extension_invalid(
            "That addon manifest lists no resources.",
        ));
    }
    let mut names = Vec::new();
    let mut prefixes = Vec::new();
    for entry in list {
        if let Some(name) = entry.as_str() {
            check_resource_name(name)?;
            if !names.contains(&name.to_string()) {
                names.push(name.to_string());
            }
            continue;
        }
        let object = entry.as_object().ok_or_else(|| {
            AppError::extension_invalid("That addon resource entry is not valid.")
        })?;
        let name = object
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| AppError::extension_invalid("That addon resource entry has no name."))?;
        check_resource_name(name)?;
        if !names.contains(&name.to_string()) {
            names.push(name.to_string());
        }
        if let Some(types_value) = object.get("types") {
            let items = types_value.as_array().ok_or_else(|| {
                AppError::extension_invalid("That addon resource types are not a list.")
            })?;
            for item in items {
                let name = item.as_str().ok_or_else(|| {
                    AppError::extension_invalid("That addon resource types must be strings.")
                })?;
                if !ALLOWED_TYPES.contains(&name) {
                    return Err(AppError::extension_invalid(
                        "That addon lists a type Marquee does not support.",
                    ));
                }
            }
        }
        if let Some(prefix_value) = object.get("idPrefixes") {
            prefixes.extend(parse_prefixes(prefix_value)?);
        }
    }
    names.sort();
    prefixes.sort();
    prefixes.dedup();
    Ok((names, prefixes))
}

fn check_resource_name(name: &str) -> AppResult<()> {
    if !ALLOWED_RESOURCES.contains(&name) {
        return Err(AppError::extension_invalid(
            "That addon lists a resource Marquee does not support.",
        ));
    }
    Ok(())
}

fn parse_prefixes(value: &Value) -> AppResult<Vec<String>> {
    let list = value
        .as_array()
        .ok_or_else(|| AppError::extension_invalid("That addon id prefixes are not a list."))?;
    if list.is_empty() {
        return Err(AppError::extension_invalid(
            "That addon id prefixes must not be empty.",
        ));
    }
    let mut out = Vec::new();
    for entry in list {
        let prefix = entry.as_str().ok_or_else(|| {
            AppError::extension_invalid("That addon id prefixes must be strings.")
        })?;
        if prefix.trim().is_empty() || prefix.len() > 128 {
            return Err(AppError::extension_invalid(
                "That addon id prefixes must not be empty.",
            ));
        }
        out.push(prefix.to_string());
    }
    Ok(out)
}

/// Accept strict X.Y.Z with optional prerelease and build parts.
pub fn is_semver(value: &str) -> bool {
    if value.is_empty() || value.len() > 64 {
        return false;
    }
    let without_build = match value.split_once('+') {
        Some((core, build)) => {
            if build.is_empty() || !build_identifiers_valid(build) {
                return false;
            }
            core
        }
        None => value,
    };
    let core = match without_build.split_once('-') {
        Some((core, pre)) => {
            if pre.is_empty() || !build_identifiers_valid(pre) {
                return false;
            }
            core
        }
        None => without_build,
    };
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

fn build_identifiers_valid(value: &str) -> bool {
    !value.is_empty()
        && value.split('.').all(|part| {
            !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

/// Strip a trailing manifest.json segment to get the addon base URL.
pub fn addon_base_url(manifest_url: &Url) -> String {
    let mut base = manifest_url.to_string();
    for suffix in ["/manifest.json", "manifest.json"] {
        if let Some(stripped) = base.strip_suffix(suffix) {
            base = stripped.to_string();
            break;
        }
    }
    base.trim_end_matches('/').to_string()
}

/// Build the meta endpoint for one addon base URL.
pub fn meta_url_for(base: &str, stremio_type: &str, item_id: &str) -> String {
    let base = base.trim_end_matches('/');
    format!("{base}/meta/{stremio_type}/{item_id}.json")
}

/// True when the stored resources include a stream resource.
pub fn has_stream_resource(resources: &[String]) -> bool {
    resources.iter().any(|name| name == "stream")
}

/// True when the stored resources include a meta resource.
pub fn has_meta_resource(resources: &[String]) -> bool {
    resources.iter().any(|name| name == "meta")
}

/// Build a shared HTTP client for meta lookups. Timeout is 5 seconds and
/// no redirects are followed here. Redirects are handled manually.
pub fn meta_client(version: &str) -> AppResult<Client> {
    crate::outbound::public()
        .user_agent(format!("Marquee/{version}"))
        .timeout(Duration::from_secs(META_TIMEOUT_SECS))
        .connect_timeout(Duration::from_secs(META_TIMEOUT_SECS))
        .redirect(Policy::none())
        .build()
        .map_err(|_| AppError::internal("The addon network client could not start."))
}

/// Fetch one addon meta document. Only public HTTPS origins pass. Every
/// redirect hop is rechecked with the same policy as manifests.
pub async fn fetch_meta_json(
    http: &Client,
    base: &str,
    stremio_type: &str,
    item_id: &str,
) -> AppResult<Value> {
    let start = meta_url_for(base, stremio_type, item_id);
    let mut url = validate_manifest_url(&start)
        .map_err(|_| AppError::extension_invalid("That addon meta link is not usable."))?;
    let mut hops = 0;
    loop {
        let response = http
            .get(url.clone())
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|error| {
                if error.is_timeout() {
                    AppError::new(
                        crate::error::ErrorCode::NetworkTimeout,
                        "That addon did not answer in time.",
                    )
                } else {
                    AppError::new(
                        crate::error::ErrorCode::NetworkError,
                        "The addon request failed.",
                    )
                }
            })?;
        let status = response.status();
        if status.is_redirection() {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| AppError::extension_invalid("That addon redirect has no target."))?
                .to_string();
            url = next_redirect_url(&url, &location, hops)?;
            hops += 1;
            continue;
        }
        if status != StatusCode::OK {
            return Err(AppError::extension_invalid(
                "That addon did not return metadata.",
            ));
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_META_BYTES)
        {
            return Err(AppError::extension_invalid(
                "That addon metadata is too large.",
            ));
        }
        let body = read_capped_meta(response).await?;
        let json: Value = serde_json::from_slice(&body)
            .map_err(|_| AppError::extension_invalid("That addon metadata is not JSON."))?;
        return Ok(json);
    }
}

async fn read_capped_meta(response: reqwest::Response) -> AppResult<Vec<u8>> {
    let mut out = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|_| AppError::extension_invalid("That addon response failed."))?;
        if out.len() as u64 + chunk.len() as u64 > MAX_META_BYTES {
            return Err(AppError::extension_invalid(
                "That addon metadata is too large.",
            ));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Parse an IMDb id from a meta response. Checks meta.imdb_id, meta.id,
/// imdb_id and id in order. Returns None when no valid tt id is present.
pub fn parse_meta_imdb_id(body: &Value) -> Option<String> {
    if let Some(meta) = body.get("meta") {
        for key in ["imdb_id", "id"] {
            if let Some(candidate) = meta.get(key).and_then(Value::as_str) {
                if is_imdb_id(candidate) {
                    return Some(candidate.to_string());
                }
            }
        }
    }
    for key in ["imdb_id", "id"] {
        if let Some(candidate) = body.get(key).and_then(Value::as_str) {
            if is_imdb_id(candidate) {
                return Some(candidate.to_string());
            }
        }
    }
    None
}

fn is_imdb_id(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.len() < 3 || trimmed.len() > 32 {
        return false;
    }
    let (prefix, digits) = trimmed.split_at(2);
    if prefix != "tt" {
        return false;
    }
    !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;

    fn manifest_json() -> Value {
        serde_json::json!({
            "id": "com.example.streams",
            "name": "Example Streams",
            "version": "1.2.0",
            "resources": ["stream"],
            "types": ["movie", "series"],
            "idPrefixes": ["tt"]
        })
    }

    #[test]
    fn manifest_url_policy_rejects_private_userinfo_and_ports() {
        assert!(validate_manifest_url("https://addons.example.com/manifest.json").is_ok());
        assert_eq!(
            validate_manifest_url("http://addons.example.com/manifest.json")
                .expect_err("http rejected")
                .code,
            ErrorCode::Validation
        );
        assert_eq!(
            validate_manifest_url("https://user:secret@addons.example.com/manifest.json")
                .expect_err("userinfo rejected")
                .code,
            ErrorCode::ExtensionDenied
        );
        assert_eq!(
            validate_manifest_url("https://addons.example.com:8080/manifest.json")
                .expect_err("port rejected")
                .code,
            ErrorCode::ExtensionDenied
        );
        for host in [
            "https://localhost/manifest.json",
            "https://127.0.0.1/manifest.json",
            "https://192.168.50.20/manifest.json",
            "https://10.50.0.4/manifest.json",
            "https://addon.local/manifest.json",
            "https://nas/manifest.json",
        ] {
            assert_eq!(
                validate_manifest_url(host)
                    .expect_err("private rejected")
                    .code,
                ErrorCode::ExtensionDenied,
                "{host}"
            );
        }
    }

    #[test]
    fn manifest_validation_accepts_a_stream_addon() {
        let json = manifest_json();
        let validated = validate_manifest(&json, "{}").expect("valid manifest");
        assert_eq!(validated.id, "com.example.streams");
        assert_eq!(validated.resources, vec!["stream"]);
        assert_eq!(validated.types, vec!["movie", "series"]);
        assert_eq!(validated.prefixes, vec!["tt"]);
    }

    #[test]
    fn manifest_accepts_catalog_plus_meta_without_stream() {
        let json = serde_json::json!({
            "id": "com.example.catalog",
            "name": "Example Catalog",
            "version": "1.0.0",
            "resources": ["catalog", "meta"],
            "types": ["movie", "series"],
            "idPrefixes": ["tt"]
        });
        let validated = validate_manifest(&json, "{}").expect("catalog plus meta");
        assert!(validated.resources.contains(&"catalog".to_string()));
        assert!(validated.resources.contains(&"meta".to_string()));
        assert!(!has_stream_resource(&validated.resources));
        assert!(has_meta_resource(&validated.resources));

        let cinemeta = serde_json::json!({
            "id": "com.example.cinemeta",
            "name": "Example Cinemeta",
            "version": "3.0.14",
            "resources": ["catalog", "meta", "addon_catalog"],
            "types": ["movie", "series"],
            "idPrefixes": ["tt"]
        });
        let validated = validate_manifest(&cinemeta, "{}").expect("cinemeta shape");
        assert!(!has_stream_resource(&validated.resources));
    }

    #[test]
    fn meta_url_shape_is_stable() {
        assert_eq!(
            meta_url_for("https://addons.example.com/", "movie", "tt0371746"),
            "https://addons.example.com/meta/movie/tt0371746.json"
        );
        assert_eq!(
            meta_url_for("https://addons.example.com/sub/", "series", "tmdb:1726"),
            "https://addons.example.com/sub/meta/series/tmdb:1726.json"
        );
    }

    #[test]
    fn meta_imdb_parsing_fills_imdb() {
        let body = serde_json::json!({
            "meta": {"id": "tt0371746", "imdb_id": "tt0371746", "moviedb_id": 1726}
        });
        assert_eq!(parse_meta_imdb_id(&body).as_deref(), Some("tt0371746"));
        let bare = serde_json::json!({"imdb_id": "tt0944947"});
        assert_eq!(parse_meta_imdb_id(&bare).as_deref(), Some("tt0944947"));
        let bad = serde_json::json!({"meta": {"id": "tmdb:1726"}});
        assert!(parse_meta_imdb_id(&bad).is_none());
    }

    #[test]
    fn manifest_validation_rejects_bad_id_version_resource_and_type() {
        let mut json = manifest_json();
        json["id"] = serde_json::json!("ab");
        assert_eq!(
            validate_manifest(&json, "{}").expect_err("short id").code,
            ErrorCode::ExtensionInvalid
        );

        let mut json = manifest_json();
        json["id"] = serde_json::json!("not a valid id!!");
        assert_eq!(
            validate_manifest(&json, "{}").expect_err("bad id").code,
            ErrorCode::ExtensionInvalid
        );

        let mut json = manifest_json();
        json["version"] = serde_json::json!("1.2");
        assert_eq!(
            validate_manifest(&json, "{}")
                .expect_err("bad version")
                .code,
            ErrorCode::ExtensionInvalid
        );

        let mut json = manifest_json();
        json["resources"] = serde_json::json!(["torrent"]);
        assert_eq!(
            validate_manifest(&json, "{}")
                .expect_err("bad resource")
                .code,
            ErrorCode::ExtensionInvalid
        );

        let mut json = manifest_json();
        json["resources"] = serde_json::json!(["addon_catalog"]);
        assert_eq!(
            validate_manifest(&json, "{}")
                .expect_err("catalog only list")
                .code,
            ErrorCode::ExtensionInvalid
        );

        let mut json = manifest_json();
        json["types"] = serde_json::json!(["movie", "channel"]);
        assert_eq!(
            validate_manifest(&json, "{}").expect_err("bad type").code,
            ErrorCode::ExtensionInvalid
        );

        let mut json = manifest_json();
        json["idPrefixes"] = serde_json::json!([]);
        assert_eq!(
            validate_manifest(&json, "{}")
                .expect_err("empty prefixes")
                .code,
            ErrorCode::ExtensionInvalid
        );

        let mut json = manifest_json();
        json["resources"] = serde_json::json!([
            {"name": "stream", "types": ["movie"], "idPrefixes": [""]}
        ]);
        assert_eq!(
            validate_manifest(&json, "{}")
                .expect_err("empty entry prefix")
                .code,
            ErrorCode::ExtensionInvalid
        );
    }

    #[test]
    fn semver_accepts_release_and_prerelease_shapes() {
        for good in ["0.0.1", "1.2.0", "2.10.3-alpha.1", "1.0.0+build.5"] {
            assert!(is_semver(good), "{good}");
        }
        for bad in ["", "1.2", "v1.2.3", "1.2.3.4", "1.02.3", "1.2.x", "1.2.3-"] {
            assert!(!is_semver(bad), "{bad}");
        }
    }

    #[test]
    fn redirect_hops_are_rechecked() {
        let current = Url::parse("https://addons.example.com/manifest.json").expect("base url");
        let next = next_redirect_url(&current, "/other/manifest.json", 0).expect("same host");
        assert_eq!(
            next.as_str(),
            "https://addons.example.com/other/manifest.json"
        );

        let absolute = next_redirect_url(&current, "https://cdn.example.com/manifest.json", 1)
            .expect("public host");
        assert_eq!(absolute.host_str(), Some("cdn.example.com"));

        assert_eq!(
            next_redirect_url(&current, "http://addons.example.com/manifest.json", 0)
                .expect_err("downgrade")
                .code,
            ErrorCode::ExtensionDenied
        );
        assert_eq!(
            next_redirect_url(&current, "https://192.168.50.20/manifest.json", 0)
                .expect_err("private")
                .code,
            ErrorCode::ExtensionDenied
        );
        assert_eq!(
            next_redirect_url(&current, "/other/manifest.json", 3)
                .expect_err("too many hops")
                .code,
            ErrorCode::ExtensionDenied
        );
    }

    #[test]
    fn addon_base_strips_the_manifest_segment() {
        let url = Url::parse("https://addons.example.com/sub/manifest.json").expect("url");
        assert_eq!(addon_base_url(&url), "https://addons.example.com/sub");
    }
}
