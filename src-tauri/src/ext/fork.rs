// Fork registry import. A providers fork keeps its source list in an
// all.ts style registry file with gatherAllSources and gatherAllEmbeds.
// The importer fetches that file in Rust, reads the declared sources and
// embeds as text, and maps each usable entry through the existing Aether
// pack path. No registry JS runs. No embed proxy. No paid pages scrape.
// Entries install as community packages and stay disabled until the user
// enables them.
// A providers-api style repo is a deployable Cloudflare Worker, not a
// source list. It has no src/all.ts. Its package.json depends on the npm
// bundle @movie-web/providers. The importer falls back to that npm bundle
// through registry.npmjs.org plus unpkg plus jsdelivr and parses the same
// text markers. Preview guidance names the npm bundle and explains the
// deployed /scrape base URL. Preview never calls a deployed endpoint.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use futures_util::StreamExt;
use reqwest::{redirect::Policy, StatusCode, Url};
use serde::Serialize;

use crate::error::{AppError, AppResult};
use crate::ext::aether::{ValidEntry, MAX_PACK_BYTES, MAX_REDIRECTS};

const MAX_FORK_ENTRIES: usize = 64;

const MOVIE_WEB_PROVIDERS_NPM: &str = "@movie-web/providers";

const NPM_KNOWN_GOOD_VERSION: &str = "2.4.13";

const FETCH_HOSTS: &[&str] = &[
    "raw.githubusercontent.com",
    "registry.npmjs.org",
    "unpkg.com",
    "cdn.jsdelivr.net",
];

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForkRegistryEntryPreview {
    pub id: String,
    pub name: String,
    pub version: String,
    pub kind: String,
    pub hosts: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meta: Option<crate::ext::manifest::AetherMeta>,
    pub installable: bool,
    pub generated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForkRegistryPreview {
    pub registry: String,
    pub source_url: String,
    pub version: String,
    pub sources: Vec<ForkRegistryEntryPreview>,
    pub dropped: usize,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct RegistryEntry {
    id: String,
    name: String,
    version: String,
    kind: String,
    hosts: Vec<String>,
    code: Option<String>,
    kinds: Vec<String>,
    meta: Option<crate::ext::manifest::AetherMeta>,
    manifest_url: Option<String>,
    code_hash: Option<String>,
    raw: String,
}

#[derive(Debug, Clone)]
enum RegistryRef {
    GitHub {
        owner: String,
        repo: String,
        branch: Option<String>,
        subdir: String,
        label: String,
    },
    Npm {
        name: String,
        version: Option<String>,
        label: String,
    },
}

pub fn validate_fork_registry_source(raw: &str) -> AppResult<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::validation("Enter the fork registry URL."));
    }
    if trimmed.len() > 2048 {
        return Err(AppError::validation("That fork registry URL is too long."));
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(AppError::validation(
            "A fork registry URL cannot contain spaces or control characters.",
        ));
    }
    let url = Url::parse(trimmed)
        .map_err(|_| AppError::validation("That fork registry URL is not valid."))?;
    check_registry_origin(&url)?;
    parse_registry_ref(&url).map(|_| url)
}

fn check_registry_origin(url: &Url) -> AppResult<()> {
    if url.scheme() != "https" {
        return Err(AppError::validation("A fork registry URL must use https."));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(AppError::extension_denied(
            "A fork registry URL cannot include a username or password.",
        ));
    }
    if url.port().is_some() {
        return Err(AppError::extension_denied(
            "A fork registry URL must use the default https port.",
        ));
    }
    let Some(host) = url.host_str() else {
        return Err(AppError::validation("A fork registry URL needs a host."));
    };
    if host.is_empty() || crate::ext::net::is_private_host(host) {
        return Err(AppError::extension_denied(
            "That fork host is private. Registries must live on a public host.",
        ));
    }
    Ok(())
}

fn parse_registry_ref(url: &Url) -> AppResult<RegistryRef> {
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    let path = url.path().trim_matches('/').to_string();
    if host == "github.com" {
        parse_github_ref(&path)
    } else if host == "www.npmjs.com" || host == "registry.npmjs.org" {
        parse_npm_ref(&path)
    } else {
        Err(AppError::validation(
            "That registry host is not supported. Use a github.com repo or an npm package URL.",
        ))
    }
}

fn parse_github_ref(path: &str) -> AppResult<RegistryRef> {
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() < 2 {
        return Err(AppError::validation(
            "That repo URL needs an owner and a repo name.",
        ));
    }
    let owner = parts[0].to_string();
    let repo = parts[1]
        .strip_suffix(".git")
        .unwrap_or(parts[1])
        .to_string();
    if !is_repo_part(&owner) || !is_repo_part(&repo) {
        return Err(AppError::validation("That repo URL is not valid."));
    }
    let mut branch: Option<String> = None;
    let mut subdir = String::new();
    if parts.len() > 2 {
        if parts[2] == "tree" && parts.len() > 3 {
            branch = Some(parts[3].to_string());
            subdir = parts[4..].join("/");
        } else {
            subdir = parts[2..].join("/");
        }
        if branch.as_deref().is_some_and(|b| !is_repo_part(b)) {
            return Err(AppError::validation("That repo branch is not valid."));
        }
        if subdir.split('/').any(|s| s == ".." || s.contains('\\')) {
            return Err(AppError::validation("That repo path is not valid."));
        }
    }
    let mut label = format!("github.com/{owner}/{repo}");
    if let Some(branch) = &branch {
        label.push('@');
        label.push_str(branch);
    }
    if !subdir.is_empty() {
        label.push('/');
        label.push_str(&subdir);
    }
    Ok(RegistryRef::GitHub {
        owner,
        repo,
        branch,
        subdir,
        label,
    })
}

fn parse_npm_ref(path: &str) -> AppResult<RegistryRef> {
    let mut parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if parts.first() == Some(&"package") {
        parts.remove(0);
    }
    if parts.is_empty() {
        return Err(AppError::validation("That npm URL needs a package name."));
    }
    let name: String;
    let mut version: Option<String> = None;
    if parts[0].starts_with('@') {
        if parts.len() < 2 || parts[1].is_empty() {
            return Err(AppError::validation("That npm URL needs a package name."));
        }
        name = format!("{}/{}", parts[0], parts[1]);
        if parts.len() > 2 {
            if parts[2] == "v" && parts.len() > 3 {
                version = Some(parts[3].to_string());
            } else {
                version = Some(parts[2].to_string());
            }
        }
    } else {
        name = parts[0].to_string();
        if parts.len() > 1 {
            if parts[1] == "v" && parts.len() > 2 {
                version = Some(parts[2].to_string());
            } else {
                version = Some(parts[1].to_string());
            }
        }
    }
    if !is_npm_name(&name) {
        return Err(AppError::validation("That npm package name is not valid."));
    }
    if version
        .as_deref()
        .is_some_and(|v| v.len() > 64 || !is_npm_version(v))
    {
        return Err(AppError::validation("That npm version is not valid."));
    }
    let label = match &version {
        Some(v) => format!("npm:{name}@{v}"),
        None => format!("npm:{name}"),
    };
    Ok(RegistryRef::Npm {
        name,
        version,
        label,
    })
}

fn is_repo_part(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 100
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

fn is_npm_name(value: &str) -> bool {
    if value.is_empty() || value.len() > 214 {
        return false;
    }
    let body = value.strip_prefix('@').unwrap_or(value);
    let (scope, name) = match body.split_once('/') {
        Some((scope, name)) => (Some(scope), name),
        None => (None, body),
    };
    if let Some(scope) = scope {
        if scope.is_empty()
            || !scope
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return false;
        }
    }
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn is_npm_version(value: &str) -> bool {
    !value.is_empty()
        && value.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '.' | '-' | '_' | '+' | 'x' | '*' | '^' | '~' | ' ')
        })
}

fn check_fetch_host(url: &Url) -> AppResult<()> {
    if url.scheme() != "https" {
        return Err(AppError::extension_denied(
            "That registry file must come from https.",
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(AppError::extension_denied(
            "That registry file URL cannot include credentials.",
        ));
    }
    if url.port().is_some() {
        return Err(AppError::extension_denied(
            "That registry file must use the default https port.",
        ));
    }
    let Some(host) = url.host_str() else {
        return Err(AppError::extension_invalid(
            "That registry file has no host.",
        ));
    };
    let host = host.to_ascii_lowercase();
    if crate::ext::net::is_private_host(&host) {
        return Err(AppError::extension_denied(
            "That registry file lives on a private host.",
        ));
    }
    if !FETCH_HOSTS.iter().any(|allowed| host == *allowed) {
        return Err(AppError::extension_denied(
            "That registry file host is not allowed.",
        ));
    }
    Ok(())
}

fn next_redirect(current: &Url, location: &str, hops: usize) -> AppResult<Url> {
    if hops >= MAX_REDIRECTS {
        return Err(AppError::extension_denied(
            "That registry redirects too many times.",
        ));
    }
    let trimmed = location.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return Err(AppError::extension_invalid(
            "That registry returned a redirect Marquee cannot follow.",
        ));
    }
    let next = current
        .join(trimmed)
        .map_err(|_| AppError::extension_invalid("That registry redirect is not valid."))?;
    check_fetch_host(&next).map_err(|_| {
        AppError::extension_denied("That registry redirects to a host Marquee cannot use.")
    })?;
    Ok(next)
}

async fn fetch_text(url: &Url, version: &str, accept: &str) -> AppResult<String> {
    let http = crate::outbound::public()
        .user_agent(format!("Marquee/{version}"))
        .timeout(Duration::from_secs(10))
        .connect_timeout(Duration::from_secs(5))
        .redirect(Policy::none())
        .build()
        .map_err(|_| AppError::internal("The registry network client could not start."))?;
    let mut current = url.clone();
    let mut hops = 0;
    loop {
        let response = http
            .get(current.clone())
            .header("Accept", accept)
            .send()
            .await
            .map_err(registry_network_error)?;
        let status = response.status();
        if status.is_redirection() {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| {
                    AppError::extension_invalid("That registry redirect has no target.")
                })?
                .to_string();
            current = next_redirect(&current, &location, hops)?;
            hops += 1;
            continue;
        }
        if status != StatusCode::OK {
            return Err(AppError::fork_no_source_list());
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_PACK_BYTES)
        {
            return Err(AppError::extension_invalid(
                "That registry file is too large.",
            ));
        }
        let body = read_capped(response).await?;
        let text = String::from_utf8(body)
            .map_err(|_| AppError::extension_invalid("That registry file is not text."))?;
        return Ok(text);
    }
}

async fn try_fetch_text(url: &Url, version: &str, accept: &str) -> AppResult<Option<String>> {
    match fetch_text(url, version, accept).await {
        Ok(text) => Ok(Some(text)),
        Err(error) => {
            if error.code == crate::error::ErrorCode::ForkNoSourceList {
                Ok(None)
            } else {
                Err(error)
            }
        }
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
                    "That registry did not answer in time.",
                )
            } else {
                AppError::extension_invalid("That registry response could not be read.")
            }
        })?;
        if out.len() as u64 + chunk.len() as u64 > MAX_PACK_BYTES {
            return Err(AppError::extension_invalid(
                "That registry file is too large.",
            ));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn registry_network_error(error: reqwest::Error) -> AppError {
    if error.is_timeout() {
        AppError::new(
            crate::error::ErrorCode::NetworkTimeout,
            "That registry did not answer in time.",
        )
    } else if error.is_connect() {
        AppError::new(
            crate::error::ErrorCode::NetworkOffline,
            "Marquee cannot reach that registry. Check the connection.",
        )
    } else {
        AppError::new(
            crate::error::ErrorCode::NetworkError,
            "The registry request failed.",
        )
    }
}

fn has_registry_marker(text: &str) -> bool {
    text.contains("gatherAllSources")
        || text.contains("gatherAllEmbeds")
        || text.contains("makeSourcerer")
        || text.contains("makeEmbed")
        || (text.contains("sources") && text.contains("embeds"))
}

pub(crate) struct ResolvedRegistry {
    label: String,
    file_url: String,
    text: String,
    version: String,
    guidance: Vec<String>,
}

pub(crate) async fn resolve_registry(
    source: &Url,
    app_version: &str,
) -> AppResult<ResolvedRegistry> {
    let reference = parse_registry_ref(source)?;
    match reference {
        RegistryRef::GitHub {
            owner,
            repo,
            branch,
            subdir,
            label,
        } => resolve_github(&owner, &repo, branch, &subdir, &label, app_version).await,
        RegistryRef::Npm {
            name,
            version,
            label,
        } => resolve_npm(&name, version, &label, app_version).await,
    }
}

fn join_dir(dir: &str, file: &str) -> String {
    if dir.is_empty() {
        file.to_string()
    } else {
        format!("{}/{file}", dir.trim_matches('/'))
    }
}

async fn resolve_github(
    owner: &str,
    repo: &str,
    branch: Option<String>,
    subdir: &str,
    label: &str,
    app_version: &str,
) -> AppResult<ResolvedRegistry> {
    let branches: Vec<String> = match branch {
        Some(name) => vec![name],
        None => vec!["main".to_string(), "master".to_string()],
    };
    let paths = [join_dir(subdir, "src/all.ts"), join_dir(subdir, "all.ts")];
    for branch in &branches {
        for path in &paths {
            let raw = format!("https://raw.githubusercontent.com/{owner}/{repo}/{branch}/{path}");
            let Ok(url) = Url::parse(&raw) else {
                continue;
            };
            match try_fetch_text(&url, app_version, "text/plain").await? {
                Some(text) if has_registry_marker(&text) => {
                    let version =
                        github_package_version(owner, repo, branch, subdir, app_version).await;
                    return Ok(ResolvedRegistry {
                        label: label.to_string(),
                        file_url: raw,
                        text,
                        version,
                        guidance: Vec::new(),
                    });
                }
                _ => continue,
            }
        }
    }
    if let Some(fallback) =
        resolve_providers_api_fallback(owner, repo, &branches, subdir, label, app_version).await?
    {
        return Ok(fallback);
    }
    Err(AppError::fork_no_source_list())
}

fn clean_dependency_version(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return None;
    }
    let tokens = trimmed.split(|c: char| {
        c == ' ' || c == ',' || c == '|' || c == '&' || c == '\t' || c == '\n' || c == '\r'
    });
    for token in tokens {
        let candidate = token
            .trim()
            .trim_start_matches(['^', '~', 'v', 'V', '>', '<', '=', ' ']);
        let candidate = candidate.trim();
        if candidate.is_empty() || candidate.len() > 32 {
            continue;
        }
        if crate::ext::aether::is_semver(candidate) {
            return Some(candidate.to_string());
        }
    }
    None
}

fn providers_dependency_version(package_text: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(package_text).ok()?;
    let keys = [
        "dependencies",
        "devDependencies",
        "peerDependencies",
        "optionalDependencies",
    ];
    for key in keys {
        let version = value
            .get(key)
            .and_then(|deps| deps.get(MOVIE_WEB_PROVIDERS_NPM))
            .and_then(|v| v.as_str());
        if let Some(raw) = version {
            if let Some(cleaned) = clean_dependency_version(raw) {
                return Some(cleaned);
            }
            return Some("latest".to_string());
        }
    }
    None
}

fn providers_api_guidance(npm_name: &str, npm_version: &str) -> Vec<String> {
    vec![
        format!(
            "That repo is a deployable API, not a source list. It wraps npm {npm_name}@{npm_version}. The entries below come from that npm bundle."
        ),
        "To use the API, deploy the Worker with PROXY_URL, a CORS allowlist and Turnstile keys, then paste the deployed /scrape base URL where asked. Preview never calls a deployed endpoint.".to_string(),
    ]
}

fn npm_bundle_guidance(npm_name: &str, npm_version: &str) -> Vec<String> {
    vec![
        format!(
            "That npm bundle is {npm_name}@{npm_version}. The entries below come from that bundle."
        ),
        "To use the API, deploy the Worker with PROXY_URL, a CORS allowlist and Turnstile keys, then paste the deployed /scrape base URL where asked. Preview never calls a deployed endpoint.".to_string(),
    ]
}

async fn resolve_providers_api_fallback(
    owner: &str,
    repo: &str,
    branches: &[String],
    subdir: &str,
    label: &str,
    app_version: &str,
) -> AppResult<Option<ResolvedRegistry>> {
    let mut package_paths = vec![join_dir(subdir, "package.json")];
    if !subdir.is_empty() {
        package_paths.push("package.json".to_string());
    }
    for branch in branches {
        for path in &package_paths {
            let raw = format!("https://raw.githubusercontent.com/{owner}/{repo}/{branch}/{path}");
            let Ok(url) = Url::parse(&raw) else {
                continue;
            };
            let Some(text) = try_fetch_text(&url, app_version, "application/json").await? else {
                continue;
            };
            let Some(wanted) = providers_dependency_version(&text) else {
                continue;
            };
            match fetch_npm_bundle(MOVIE_WEB_PROVIDERS_NPM, &wanted, label, app_version).await {
                Ok(mut resolved) => {
                    let guidance =
                        providers_api_guidance(MOVIE_WEB_PROVIDERS_NPM, &resolved.version);
                    resolved.guidance = guidance;
                    return Ok(Some(resolved));
                }
                Err(error) if error.code == crate::error::ErrorCode::ForkNoSourceList => {
                    continue;
                }
                Err(error) => return Err(error),
            }
        }
    }
    Ok(None)
}

async fn github_package_version(
    owner: &str,
    repo: &str,
    branch: &str,
    subdir: &str,
    app_version: &str,
) -> String {
    for path in [join_dir(subdir, "package.json"), "package.json".to_string()] {
        let raw = format!("https://raw.githubusercontent.com/{owner}/{repo}/{branch}/{path}");
        let Ok(url) = Url::parse(&raw) else {
            continue;
        };
        let Ok(Some(text)) = try_fetch_text(&url, app_version, "application/json").await else {
            continue;
        };
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
            if let Some(version) = value.get("version").and_then(|v| v.as_str()) {
                if crate::ext::aether::is_semver(version.trim()) {
                    return version.trim().to_string();
                }
            }
        }
    }
    "1.0.0".to_string()
}

async fn resolve_npm(
    name: &str,
    version: Option<String>,
    label: &str,
    app_version: &str,
) -> AppResult<ResolvedRegistry> {
    let wanted = version.unwrap_or_else(|| "latest".to_string());
    let mut resolved = fetch_npm_bundle(name, &wanted, label, app_version).await?;
    resolved.guidance = npm_bundle_guidance(name, &resolved.version);
    Ok(resolved)
}

fn parse_npm_latest_tag(text: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let latest = value
        .get("dist-tags")?
        .get("latest")?
        .as_str()?
        .trim()
        .to_string();
    if crate::ext::aether::is_semver(&latest) {
        Some(latest)
    } else {
        None
    }
}

async fn fetch_npm_latest_tag(name: &str, app_version: &str) -> Option<String> {
    let raw = format!("https://registry.npmjs.org/{name}");
    let url = Url::parse(&raw).ok()?;
    let text = fetch_text(&url, app_version, "application/json")
        .await
        .ok()?;
    parse_npm_latest_tag(&text)
}

async fn fetch_npm_version_string(
    name: &str,
    wanted: &str,
    app_version: &str,
) -> AppResult<String> {
    let meta_raw = format!("https://registry.npmjs.org/{name}/{wanted}");
    let meta_url = Url::parse(&meta_raw)
        .map_err(|_| AppError::validation("That npm package URL is not valid."))?;
    let meta_text = fetch_text(&meta_url, app_version, "application/json").await?;
    let meta: serde_json::Value =
        serde_json::from_str(&meta_text).map_err(|_| AppError::fork_no_source_list())?;
    let resolved = meta
        .get("version")
        .and_then(|v| v.as_str())
        .map(|v| v.trim().to_string())
        .filter(|v| crate::ext::aether::is_semver(v))
        .ok_or_else(AppError::fork_no_source_list)?;
    Ok(resolved)
}

async fn try_bundle_for_version(
    name: &str,
    resolved: &str,
    label: &str,
    app_version: &str,
) -> AppResult<Option<ResolvedRegistry>> {
    let candidates = [
        format!("https://unpkg.com/{name}@{resolved}/src/all.ts"),
        format!("https://unpkg.com/{name}@{resolved}/all.ts"),
        format!("https://unpkg.com/{name}@{resolved}/lib/index.js"),
        format!("https://cdn.jsdelivr.net/npm/{name}@{resolved}/src/all.ts"),
        format!("https://cdn.jsdelivr.net/npm/{name}@{resolved}/all.ts"),
        format!("https://cdn.jsdelivr.net/npm/{name}@{resolved}/lib/index.js"),
    ];
    for raw in &candidates {
        let Ok(url) = Url::parse(raw) else {
            continue;
        };
        match try_fetch_text(&url, app_version, "text/plain").await? {
            Some(text) if has_registry_marker(&text) => {
                return Ok(Some(ResolvedRegistry {
                    label: label.to_string(),
                    file_url: raw.clone(),
                    text,
                    version: resolved.to_string(),
                    guidance: Vec::new(),
                }));
            }
            _ => continue,
        }
    }
    Ok(None)
}

fn npm_fallback_versions(latest: Option<&str>, name: &str, tried: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(latest) = latest {
        let latest = latest.trim();
        if !latest.is_empty()
            && !tried.iter().any(|v| v == latest)
            && !out.iter().any(|v| v == latest)
        {
            out.push(latest.to_string());
        }
    }
    if name == MOVIE_WEB_PROVIDERS_NPM
        && !tried.iter().any(|v| v == NPM_KNOWN_GOOD_VERSION)
        && !out.iter().any(|v| v == NPM_KNOWN_GOOD_VERSION)
    {
        out.push(NPM_KNOWN_GOOD_VERSION.to_string());
    }
    out
}

async fn fetch_npm_bundle(
    name: &str,
    wanted: &str,
    label: &str,
    app_version: &str,
) -> AppResult<ResolvedRegistry> {
    let wanted = wanted.trim();
    let wanted = if wanted.is_empty() { "latest" } else { wanted };
    let mut tried: Vec<String> = Vec::new();
    match fetch_npm_version_string(name, wanted, app_version).await {
        Ok(resolved) => {
            tried.push(resolved.clone());
            if let Some(found) = try_bundle_for_version(name, &resolved, label, app_version).await?
            {
                return Ok(found);
            }
        }
        Err(error) if error.code == crate::error::ErrorCode::ForkNoSourceList => {}
        Err(error) => return Err(error),
    }
    let latest_tag = if wanted == "latest" {
        None
    } else {
        fetch_npm_latest_tag(name, app_version).await
    };
    let fallbacks = npm_fallback_versions(latest_tag.as_deref(), name, &tried);
    for fallback in fallbacks {
        let resolved_fallback = match fetch_npm_version_string(name, &fallback, app_version).await {
            Ok(version) => version,
            Err(error) if error.code == crate::error::ErrorCode::ForkNoSourceList => {
                fallback.clone()
            }
            Err(error) => return Err(error),
        };
        if tried.iter().any(|v| v == &resolved_fallback) {
            continue;
        }
        tried.push(resolved_fallback.clone());
        if let Some(found) =
            try_bundle_for_version(name, &resolved_fallback, label, app_version).await?
        {
            return Ok(found);
        }
    }
    Err(AppError::fork_no_source_list())
}

#[cfg(test)]
async fn first_marked_file(urls: &[Url], app_version: &str) -> AppResult<(String, Url)> {
    for url in urls {
        match try_fetch_text(url, app_version, "text/plain").await? {
            Some(text) if has_registry_marker(&text) => return Ok((text, url.clone())),
            _ => continue,
        }
    }
    Err(AppError::fork_no_source_list())
}

// Static scan of an all.ts style registry file. The file is read as text
// and never executed. Only inline object entries inside sources and embeds
// arrays are read. Scraper bodies, fetch calls and site code stay inert.
// A bundled npm runtime has no all.ts list. It defines entries with
// makeSourcerer and makeEmbed calls, so those object args are read too.
pub(crate) fn parse_registry_text(
    text: &str,
    fallback_version: &str,
) -> (Vec<RegistryEntry>, usize, Vec<String>) {
    let mut listed = Vec::new();
    let mut dropped = 0usize;
    let mut warnings = Vec::new();
    let bytes = text.as_bytes();
    let mut spans: Vec<(String, usize, usize)> = Vec::new();
    for name in ["sources", "embeds", "gatherAllSources", "gatherAllEmbeds"] {
        let kind = if name.contains("embed") {
            "embed".to_string()
        } else {
            "source".to_string()
        };
        let mut from = 0usize;
        while let Some(found) = find_ident(text, name, from) {
            if let Some(open) = find_open_bracket(bytes, found + name.len()) {
                if let Some(close) = match_bracket(bytes, open, b'[', b']') {
                    spans.push((kind.clone(), open, close));
                    from = close + 1;
                    continue;
                }
            }
            from = found + name.len();
        }
    }
    spans.sort_by_key(|(_, open, _)| *open);
    spans.dedup();
    let mut blocks: Vec<(String, usize, usize)> = Vec::new();
    for (kind, open, close) in spans {
        if open + 1 >= close || close > text.len() {
            continue;
        }
        let span = &text[open + 1..close];
        for (start, end) in top_level_objects(span) {
            blocks.push((kind.clone(), open + 1 + start, open + 1 + end));
        }
    }
    for (maker, kind) in [("makeSourcerer", "source"), ("makeEmbed", "embed")] {
        let mut from = 0usize;
        while let Some(found) = find_ident(text, maker, from) {
            if let Some(open_paren) = find_open_paren(bytes, found + maker.len()) {
                if let Some(open_brace) = find_object_arg(bytes, open_paren) {
                    if let Some(close) = match_bracket(bytes, open_brace, b'{', b'}') {
                        if close < text.len() {
                            blocks.push((kind.to_string(), open_brace, close + 1));
                        }
                        from = close + 1;
                        continue;
                    }
                }
            }
            from = found + maker.len();
        }
    }
    blocks.sort_by_key(|(_, start, _)| *start);
    blocks.dedup();
    if blocks.len() > MAX_FORK_ENTRIES {
        dropped += blocks.len() - MAX_FORK_ENTRIES;
        warnings.push(format!(
            "dropped {} registry entries past the 64 entry cap",
            blocks.len() - MAX_FORK_ENTRIES
        ));
        blocks.truncate(MAX_FORK_ENTRIES);
    }
    for (kind, start, end) in blocks {
        let block = &text[start..end];
        match parse_entry_block(block, &kind, fallback_version) {
            Ok(entry) => listed.push(entry),
            Err(reason) => {
                dropped += 1;
                warnings.push(reason);
            }
        }
    }
    (listed, dropped, warnings)
}

fn find_ident(text: &str, name: &str, from: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let wanted = name.as_bytes();
    let mut state = ScanState::Normal;
    let mut index = from.min(bytes.len());
    while index < bytes.len() {
        let byte = bytes[index];
        match state {
            ScanState::Normal => {
                if byte == wanted[0]
                    && index + wanted.len() <= bytes.len()
                    && &bytes[index..index + wanted.len()] == wanted
                {
                    let before = index.checked_sub(1).map(|i| bytes[i]);
                    let after = bytes.get(index + wanted.len()).copied();
                    let before_ok = before
                        .is_none_or(|b| !(b.is_ascii_alphanumeric() || b == b'_' || b == b'$'));
                    let after_ok = after
                        .is_none_or(|b| !(b.is_ascii_alphanumeric() || b == b'_' || b == b'$'));
                    if before_ok && after_ok {
                        return Some(index);
                    }
                }
                if byte == b'\'' {
                    state = ScanState::Single;
                } else if byte == b'"' {
                    state = ScanState::Double;
                } else if byte == b'`' {
                    state = ScanState::Template;
                } else if byte == b'/' {
                    if bytes.get(index + 1) == Some(&b'/') {
                        state = ScanState::LineComment;
                        index += 1;
                    } else if bytes.get(index + 1) == Some(&b'*') {
                        state = ScanState::BlockComment;
                        index += 1;
                    }
                }
            }
            ScanState::Single => {
                if byte == b'\\' {
                    index += 1;
                } else if byte == b'\'' {
                    state = ScanState::Normal;
                }
            }
            ScanState::Double => {
                if byte == b'\\' {
                    index += 1;
                } else if byte == b'"' {
                    state = ScanState::Normal;
                }
            }
            ScanState::Template => {
                if byte == b'\\' {
                    index += 1;
                } else if byte == b'`' {
                    state = ScanState::Normal;
                }
            }
            ScanState::LineComment => {
                if byte == b'\n' {
                    state = ScanState::Normal;
                }
            }
            ScanState::BlockComment => {
                if byte == b'*' && bytes.get(index + 1) == Some(&b'/') {
                    state = ScanState::Normal;
                    index += 1;
                }
            }
        }
        index += 1;
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanState {
    Normal,
    Single,
    Double,
    Template,
    LineComment,
    BlockComment,
}

fn find_open_bracket(bytes: &[u8], mut index: usize) -> Option<usize> {
    let mut state = ScanState::Normal;
    while index < bytes.len() {
        let byte = bytes[index];
        match state {
            ScanState::Normal => {
                if byte == b'[' {
                    return Some(index);
                }
                if byte == b'\'' {
                    state = ScanState::Single;
                } else if byte == b'"' {
                    state = ScanState::Double;
                } else if byte == b'`' {
                    state = ScanState::Template;
                } else if byte == b'/' {
                    if bytes.get(index + 1) == Some(&b'/') {
                        state = ScanState::LineComment;
                        index += 1;
                    } else if bytes.get(index + 1) == Some(&b'*') {
                        state = ScanState::BlockComment;
                        index += 1;
                    }
                } else if byte == b']' || byte == b'}' || byte == b';' {
                    return None;
                }
            }
            ScanState::Single => {
                if byte == b'\\' {
                    index += 1;
                } else if byte == b'\'' {
                    state = ScanState::Normal;
                }
            }
            ScanState::Double => {
                if byte == b'\\' {
                    index += 1;
                } else if byte == b'"' {
                    state = ScanState::Normal;
                }
            }
            ScanState::Template => {
                if byte == b'\\' {
                    index += 1;
                } else if byte == b'`' {
                    state = ScanState::Normal;
                }
            }
            ScanState::LineComment => {
                if byte == b'\n' {
                    state = ScanState::Normal;
                }
            }
            ScanState::BlockComment => {
                if byte == b'*' && bytes.get(index + 1) == Some(&b'/') {
                    state = ScanState::Normal;
                    index += 1;
                }
            }
        }
        index += 1;
    }
    None
}

fn find_open_paren(bytes: &[u8], mut index: usize) -> Option<usize> {
    let mut state = ScanState::Normal;
    while index < bytes.len() {
        let byte = bytes[index];
        match state {
            ScanState::Normal => {
                if byte == b'(' {
                    return Some(index);
                }
                if matches!(byte, b' ' | b'\t' | b'\n' | b'\r') {
                    // Skip whitespace between the maker name and its call.
                } else if byte == b'/' {
                    if bytes.get(index + 1) == Some(&b'/') {
                        state = ScanState::LineComment;
                        index += 1;
                    } else if bytes.get(index + 1) == Some(&b'*') {
                        state = ScanState::BlockComment;
                        index += 1;
                    } else {
                        return None;
                    }
                } else {
                    return None;
                }
            }
            ScanState::LineComment => {
                if byte == b'\n' {
                    state = ScanState::Normal;
                }
            }
            ScanState::BlockComment => {
                if byte == b'*' && bytes.get(index + 1) == Some(&b'/') {
                    state = ScanState::Normal;
                    index += 1;
                }
            }
            _ => return None,
        }
        index += 1;
    }
    None
}

fn find_object_arg(bytes: &[u8], open_paren: usize) -> Option<usize> {
    let mut index = open_paren.saturating_add(1);
    let mut state = ScanState::Normal;
    while index < bytes.len() {
        let byte = bytes[index];
        match state {
            ScanState::Normal => {
                if byte == b'{' {
                    return Some(index);
                }
                if matches!(byte, b' ' | b'\t' | b'\n' | b'\r') {
                    // Skip whitespace between the call and its object arg.
                } else if byte == b'/' {
                    if bytes.get(index + 1) == Some(&b'/') {
                        state = ScanState::LineComment;
                        index += 1;
                    } else if bytes.get(index + 1) == Some(&b'*') {
                        state = ScanState::BlockComment;
                        index += 1;
                    } else {
                        return None;
                    }
                } else {
                    return None;
                }
            }
            ScanState::LineComment => {
                if byte == b'\n' {
                    state = ScanState::Normal;
                }
            }
            ScanState::BlockComment => {
                if byte == b'*' && bytes.get(index + 1) == Some(&b'/') {
                    state = ScanState::Normal;
                    index += 1;
                }
            }
            _ => return None,
        }
        index += 1;
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BracketCtx {
    Single,
    Double,
    Template { expr: u32 },
    LineComment,
    BlockComment,
}

fn match_bracket(bytes: &[u8], open: usize, open_byte: u8, close_byte: u8) -> Option<usize> {
    let mut depth = 0usize;
    let mut stack: Vec<BracketCtx> = Vec::new();
    let mut index = open;
    while index < bytes.len() {
        let byte = bytes[index];
        match stack.last_mut() {
            None => {
                if byte == open_byte {
                    depth += 1;
                } else if byte == close_byte {
                    depth = depth.checked_sub(1)?;
                    if depth == 0 {
                        return Some(index);
                    }
                } else if byte == b'\'' {
                    stack.push(BracketCtx::Single);
                } else if byte == b'"' {
                    stack.push(BracketCtx::Double);
                } else if byte == b'`' {
                    stack.push(BracketCtx::Template { expr: 0 });
                } else if byte == b'/' {
                    if bytes.get(index + 1) == Some(&b'/') {
                        stack.push(BracketCtx::LineComment);
                        index += 1;
                    } else if bytes.get(index + 1) == Some(&b'*') {
                        stack.push(BracketCtx::BlockComment);
                        index += 1;
                    }
                }
            }
            Some(BracketCtx::Single) => {
                if byte == b'\\' {
                    index += 1;
                } else if byte == b'\'' {
                    stack.pop();
                }
            }
            Some(BracketCtx::Double) => {
                if byte == b'\\' {
                    index += 1;
                } else if byte == b'"' {
                    stack.pop();
                }
            }
            Some(BracketCtx::Template { expr }) => {
                if byte == b'\\' {
                    index += 1;
                } else if byte == b'$' && bytes.get(index + 1) == Some(&b'{') {
                    *expr += 1;
                    index += 1;
                } else if byte == b'}' && *expr > 0 {
                    *expr -= 1;
                } else if byte == b'`' && *expr == 0 {
                    stack.pop();
                } else if *expr > 0 {
                    if byte == open_byte {
                        depth += 1;
                    } else if byte == close_byte {
                        depth = depth.checked_sub(1)?;
                    } else if byte == b'\'' {
                        stack.push(BracketCtx::Single);
                    } else if byte == b'"' {
                        stack.push(BracketCtx::Double);
                    } else if byte == b'`' {
                        stack.push(BracketCtx::Template { expr: 0 });
                    }
                }
            }
            Some(BracketCtx::LineComment) => {
                if byte == b'\n' {
                    stack.pop();
                }
            }
            Some(BracketCtx::BlockComment) => {
                if byte == b'*' && bytes.get(index + 1) == Some(&b'/') {
                    stack.pop();
                    index += 1;
                }
            }
        }
        index += 1;
    }
    None
}

fn top_level_objects(span: &str) -> Vec<(usize, usize)> {
    let bytes = span.as_bytes();
    let mut out = Vec::new();
    let mut index = 0usize;
    while index < bytes.len() {
        let start = match find_open_brace(bytes, index) {
            Some(position) => position,
            None => break,
        };
        match match_bracket(bytes, start, b'{', b'}') {
            Some(end) => {
                out.push((start, end + 1));
                index = end + 1;
            }
            None => break,
        }
    }
    out
}

fn find_open_brace(bytes: &[u8], mut index: usize) -> Option<usize> {
    let mut state = ScanState::Normal;
    while index < bytes.len() {
        let byte = bytes[index];
        match state {
            ScanState::Normal => {
                if byte == b'{' {
                    return Some(index);
                }
                if byte == b'\'' {
                    state = ScanState::Single;
                } else if byte == b'"' {
                    state = ScanState::Double;
                } else if byte == b'`' {
                    state = ScanState::Template;
                } else if byte == b'/' {
                    if bytes.get(index + 1) == Some(&b'/') {
                        state = ScanState::LineComment;
                        index += 1;
                    } else if bytes.get(index + 1) == Some(&b'*') {
                        state = ScanState::BlockComment;
                        index += 1;
                    }
                }
            }
            ScanState::Single => {
                if byte == b'\\' {
                    index += 1;
                } else if byte == b'\'' {
                    state = ScanState::Normal;
                }
            }
            ScanState::Double => {
                if byte == b'\\' {
                    index += 1;
                } else if byte == b'"' {
                    state = ScanState::Normal;
                }
            }
            ScanState::Template => {
                if byte == b'\\' {
                    index += 1;
                } else if byte == b'`' {
                    state = ScanState::Normal;
                }
            }
            ScanState::LineComment => {
                if byte == b'\n' {
                    state = ScanState::Normal;
                }
            }
            ScanState::BlockComment => {
                if byte == b'*' && bytes.get(index + 1) == Some(&b'/') {
                    state = ScanState::Normal;
                    index += 1;
                }
            }
        }
        index += 1;
    }
    None
}

fn parse_entry_block(
    block: &str,
    kind: &str,
    fallback_version: &str,
) -> Result<RegistryEntry, String> {
    let id = get_string_field(block, &["id"])
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| "dropped a registry entry without an id".to_string())?;
    if id.len() > 128 {
        return Err(format!("dropped fork source {id}: id is too long"));
    }
    if get_bool(block, &["disabled"]).unwrap_or(false) {
        return Err(format!(
            "dropped fork source {id}: marked disabled upstream"
        ));
    }
    let name = get_string_field(block, &["name"])
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| format!("dropped fork source {id}: missing name"))?;
    if name.len() > 80 {
        return Err(format!("dropped fork source {id}: name is too long"));
    }
    let version = get_string_field(block, &["version"])
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| fallback_version.trim().to_string());
    let hosts = get_string_array(block, &["hosts", "mediaOrigins"]).unwrap_or_default();
    let code = get_string_field(block, &["code"]);
    let kinds = get_kinds(block);
    let meta = get_meta(block);
    let manifest_url = get_string_field(block, &["manifestUrl"]);
    let code_hash = get_string_field(block, &["codeSha256"]);
    Ok(RegistryEntry {
        id,
        name,
        version,
        kind: kind.to_string(),
        hosts,
        code,
        kinds,
        meta,
        manifest_url,
        code_hash,
        raw: block.to_string(),
    })
}

fn key_value_start(block: &str, key: &str) -> Option<usize> {
    let bytes = block.as_bytes();
    let mut index = 0usize;
    while index + key.len() <= bytes.len() {
        if block[index..].starts_with(key) {
            let before = if index == 0 {
                None
            } else {
                Some(bytes[index - 1])
            };
            let before_ok = before.is_none_or(|b| {
                matches!(b, b'{' | b',' | b' ' | b'\t' | b'\n' | b'\r' | b'\'' | b'"')
            });
            let mut rest = index + key.len();
            if bytes.get(rest).is_some_and(|b| *b == b'\'' || *b == b'"') {
                rest += 1;
            }
            while rest < bytes.len() && matches!(bytes[rest], b' ' | b'\t' | b'\n' | b'\r') {
                rest += 1;
            }
            if before_ok && bytes.get(rest) == Some(&b':') {
                return Some(rest + 1);
            }
        }
        index += 1;
    }
    None
}

fn get_string_field(block: &str, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(value_at) = key_value_start(block, key) {
            if let Some(value) = parse_quoted(block, value_at) {
                return Some(value);
            }
        }
    }
    None
}

fn parse_quoted(block: &str, mut index: usize) -> Option<String> {
    let bytes = block.as_bytes();
    while index < bytes.len() && matches!(bytes[index], b' ' | b'\t' | b'\n' | b'\r') {
        index += 1;
    }
    let quote = *bytes.get(index)?;
    if quote != b'\'' && quote != b'"' && quote != b'`' {
        return None;
    }
    index += 1;
    let mut out = String::new();
    let mut brace_depth = 0usize;
    while index < bytes.len() {
        let byte = bytes[index];
        if quote == b'`' {
            if byte == b'\\' {
                let next = *bytes.get(index + 1)?;
                push_escape(&mut out, next);
                index += 2;
                continue;
            }
            if byte == b'$' && bytes.get(index + 1) == Some(&b'{') {
                brace_depth += 1;
                out.push('$');
                out.push('{');
                index += 2;
                continue;
            }
            if byte == b'}' && brace_depth > 0 {
                brace_depth -= 1;
                out.push('}');
                index += 1;
                continue;
            }
            if byte == b'`' && brace_depth == 0 {
                return Some(out);
            }
            out.push(byte as char);
            index += 1;
            continue;
        }
        if byte == b'\\' {
            let next = *bytes.get(index + 1)?;
            push_escape(&mut out, next);
            index += 2;
            continue;
        }
        if byte == quote {
            return Some(out);
        }
        if byte == b'\n' {
            return None;
        }
        out.push(byte as char);
        index += 1;
    }
    None
}

fn push_escape(out: &mut String, next: u8) {
    match next {
        b'n' => out.push('\n'),
        b't' => out.push('\t'),
        b'r' => out.push('\r'),
        b'\'' => out.push('\''),
        b'"' => out.push('"'),
        b'`' => out.push('`'),
        b'\\' => out.push('\\'),
        _ => {
            out.push('\\');
            out.push(next as char);
        }
    }
}

fn get_string_array(block: &str, keys: &[&str]) -> Option<Vec<String>> {
    for key in keys {
        let value_at = match key_value_start(block, key) {
            Some(position) => position,
            None => continue,
        };
        if let Some(items) = parse_string_list(block, value_at) {
            return Some(items);
        }
    }
    None
}

fn parse_string_list(block: &str, mut index: usize) -> Option<Vec<String>> {
    let bytes = block.as_bytes();
    while index < bytes.len() && matches!(bytes[index], b' ' | b'\t' | b'\n' | b'\r') {
        index += 1;
    }
    if bytes.get(index) != Some(&b'[') {
        return None;
    }
    index += 1;
    let mut out = Vec::new();
    loop {
        loop {
            while index < bytes.len() && matches!(bytes[index], b' ' | b'\t' | b'\n' | b'\r' | b',')
            {
                index += 1;
            }
            if bytes.get(index) == Some(&b'/') && bytes.get(index + 1) == Some(&b'/') {
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
                continue;
            }
            if bytes.get(index) == Some(&b'/') && bytes.get(index + 1) == Some(&b'*') {
                index += 2;
                while index + 1 < bytes.len() && !(bytes[index] == b'*' && bytes[index + 1] == b'/')
                {
                    index += 1;
                }
                index += 2;
                continue;
            }
            break;
        }
        if bytes.get(index) == Some(&b']') {
            return Some(out);
        }
        if index >= bytes.len() {
            return None;
        }
        let value = parse_quoted(block, index)?;
        index = skip_quoted(block, index)?;
        out.push(value);
    }
}

fn skip_quoted(block: &str, mut index: usize) -> Option<usize> {
    let bytes = block.as_bytes();
    while index < bytes.len() && matches!(bytes[index], b' ' | b'\t' | b'\n' | b'\r') {
        index += 1;
    }
    let quote = *bytes.get(index)?;
    if quote != b'\'' && quote != b'"' && quote != b'`' {
        return None;
    }
    index += 1;
    let mut brace_depth = 0usize;
    while index < bytes.len() {
        let byte = bytes[index];
        if quote == b'`' {
            if byte == b'\\' {
                index += 2;
                continue;
            }
            if byte == b'$' && bytes.get(index + 1) == Some(&b'{') {
                brace_depth += 1;
                index += 2;
                continue;
            }
            if byte == b'}' && brace_depth > 0 {
                brace_depth -= 1;
                index += 1;
                continue;
            }
            if byte == b'`' && brace_depth == 0 {
                return Some(index + 1);
            }
            index += 1;
            continue;
        }
        if byte == b'\\' {
            index += 2;
            continue;
        }
        if byte == quote {
            return Some(index + 1);
        }
        index += 1;
    }
    None
}

fn get_bool(block: &str, keys: &[&str]) -> Option<bool> {
    for key in keys {
        let value_at = match key_value_start(block, key) {
            Some(position) => position,
            None => continue,
        };
        let bytes = block.as_bytes();
        let mut index = value_at;
        while index < bytes.len() && matches!(bytes[index], b' ' | b'\t' | b'\n' | b'\r') {
            index += 1;
        }
        if block[index..].starts_with("true")
            && block[index + 4..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_')
        {
            return Some(true);
        }
        if block[index..].starts_with("false")
            && block[index + 5..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_')
        {
            return Some(false);
        }
    }
    None
}

fn get_kinds(block: &str) -> Vec<String> {
    let mut kinds = Vec::new();
    if let Some(list) = get_string_array(block, &["kinds", "streamTypes", "types"]) {
        for item in list {
            let mapped = match item.trim().to_ascii_lowercase().as_str() {
                "mp4" | "file" => Some("mp4".to_string()),
                "hls" => Some("hls".to_string()),
                _ => None,
            };
            if let Some(kind) = mapped {
                if !kinds.contains(&kind) {
                    kinds.push(kind);
                }
            }
        }
    }
    if kinds.is_empty() {
        kinds.push("mp4".to_string());
        kinds.push("hls".to_string());
    }
    kinds
}

fn get_meta(block: &str) -> Option<crate::ext::manifest::AetherMeta> {
    let mut four_k = false;
    let mut dual_audio = false;
    let mut subtitles = false;
    let mut ads = false;
    let mut found = false;
    if let Some(value_at) = key_value_start(block, "meta") {
        let bytes = block.as_bytes();
        let mut index = value_at;
        while index < bytes.len() && matches!(bytes[index], b' ' | b'\t' | b'\n' | b'\r') {
            index += 1;
        }
        if bytes.get(index) == Some(&b'{') {
            if let Some(end) = match_bracket(bytes, index, b'{', b'}') {
                let inner = &block[index..=end];
                four_k |= get_bool(inner, &["fourK", "four_k"]).unwrap_or(false);
                dual_audio |= get_bool(inner, &["dualAudio", "dual_audio"]).unwrap_or(false);
                subtitles |= get_bool(inner, &["subtitles", "subs"]).unwrap_or(false);
                ads |= get_bool(inner, &["ads"]).unwrap_or(false);
                found = true;
            }
        }
    }
    if let Some(flags) = get_string_array(block, &["flags"]) {
        for flag in flags {
            match flag.trim().to_ascii_uppercase().as_str() {
                "FOUR_K" | "4K" => {
                    four_k = true;
                    found = true;
                }
                "DUAL_AUDIO" => {
                    dual_audio = true;
                    found = true;
                }
                "SUBTITLES" | "SUBS" => {
                    subtitles = true;
                    found = true;
                }
                "ADS" => {
                    ads = true;
                    found = true;
                }
                _ => {}
            }
        }
    }
    if found {
        Some(crate::ext::manifest::AetherMeta {
            four_k,
            dual_audio,
            subtitles,
            ads,
        })
    } else {
        None
    }
}

fn is_valid_fork_id(id: &str) -> bool {
    if id.len() < 3 || id.len() > 128 {
        return false;
    }
    if !id.contains('.') {
        return false;
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '-' | '_'))
    {
        return false;
    }
    if id.starts_with(|c: char| !c.is_ascii_lowercase()) {
        return false;
    }
    if id.contains("..") {
        return false;
    }
    true
}

fn normalize_maker_id(raw: &str) -> Option<String> {
    let lowered = raw.trim().to_ascii_lowercase();
    if lowered.is_empty() || lowered.len() > 128 {
        return None;
    }
    let mut clean = String::with_capacity(lowered.len());
    for c in lowered.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-' || c == '_' {
            clean.push(c);
        } else {
            clean.push('-');
        }
    }
    while clean.contains("..") {
        clean = clean.replace("..", "-");
    }
    let clean = clean
        .trim_matches(|c| c == '-' || c == '_' || c == '.')
        .to_string();
    if clean.is_empty() {
        return None;
    }
    let with_dot = if clean.contains('.') {
        clean
    } else {
        format!("app.marquee.fork-{clean}")
    };
    if with_dot.len() < 3 || with_dot.len() > 128 {
        return None;
    }
    if is_valid_fork_id(&with_dot) {
        Some(with_dot)
    } else {
        None
    }
}

// Upstream providers declare no `hosts` field anywhere. The origin a source
// talks to lives in a module level binding that its block then references by
// identifier, for example `const baseUrl$c = "https://api.whvx.net"` used as
// `baseUrl$c` inside `scrape`. This reads those bindings so a block can be
// mapped to the hosts it actually uses. Every host still reaches the permission
// sheet for review before anything is installed.
fn collect_https_bindings(text: &str) -> HashMap<String, Vec<String>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    let bytes = text.as_bytes();
    let mut from = 0usize;
    while from < bytes.len() {
        let Some(rel) = text[from..].find("https://") else {
            break;
        };
        let at = from + rel;
        // Walk back to the quote that opened this string. Only used to find
        // the `=` before it, never sliced at, so a UTF-8 byte is harmless.
        let mut quote_at = at;
        while quote_at > 0 && bytes[quote_at - 1] != b'"' && bytes[quote_at - 1] != b'\'' {
            quote_at -= 1;
        }
        if quote_at == 0 {
            from = at + 8;
            continue;
        }
        let mut eq = quote_at - 1;
        while eq > 0 && bytes[eq - 1].is_ascii_whitespace() {
            eq -= 1;
        }
        if eq == 0 || bytes[eq - 1] != b'=' {
            from = at + 8;
            continue;
        }
        let mut assign = eq - 1;
        while assign > 0 && bytes[assign - 1].is_ascii_whitespace() {
            assign -= 1;
        }
        // Identifier chars are all single byte, so this stops on the first
        // non-ASCII byte and both ends stay on a char boundary.
        let mut start = assign;
        while start > 0
            && (bytes[start - 1].is_ascii_alphanumeric()
                || bytes[start - 1] == b'_'
                || bytes[start - 1] == b'$')
        {
            start -= 1;
        }
        if start == assign {
            from = at + 8;
            continue;
        }
        let ident = text[start..assign].to_string();
        let value_end = text[at..]
            .find(['"', '\''])
            .map(|p| at + p)
            .unwrap_or(bytes.len());
        let value = text[at..value_end].to_string();
        let slot = out.entry(ident).or_default();
        if !slot.contains(&value) {
            slot.push(value);
        }
        from = value_end.max(at + 8);
    }
    out
}

// Every identifier a block mentions, in order, without duplicates. Short
// generic tokens such as `ctx` are harmless: only identifiers that appear in
// the binding map are ever used.
fn identifier_tokens(block: &str) -> Vec<String> {
    let bytes = block.as_bytes();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let c = bytes[i];
        if c.is_ascii_alphabetic() || c == b'_' || c == b'$' {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$')
            {
                i += 1;
            }
            if i - start >= 2 {
                let token = &block[start..i];
                if !out.iter().any(|seen| seen == token) {
                    out.push(token.to_string());
                }
            }
        } else {
            i += 1;
        }
    }
    out
}

// Shared tail of host inference: turn candidate strings into origins, keeping
// the torrent refusal and the 16 origin cap.
fn origins_from_candidates(candidates: &[String]) -> Result<Vec<String>, String> {
    let mut inferred: Vec<String> = Vec::new();
    for candidate in candidates {
        if let Some(origin) = origin_from_pattern(candidate) {
            if !inferred.contains(&origin) {
                inferred.push(origin);
            }
            continue;
        }
        for found in find_https_candidates(candidate) {
            if let Some(origin) = origin_from_pattern(&found) {
                if !inferred.contains(&origin) {
                    inferred.push(origin);
                }
            } else if found.to_ascii_lowercase().contains("torrent") {
                return Err("Torrents are not supported.".to_string());
            }
        }
        if inferred.len() >= 16 {
            break;
        }
    }
    inferred.truncate(16);
    Ok(inferred)
}

fn origin_from_pattern(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let cut = trimmed
        .split(['{', '}', '*', ' ', '\t', '\n', '\r', '"', '\''])
        .next()
        .unwrap_or("")
        .trim();
    if cut.is_empty() || !cut.starts_with("https://") {
        return None;
    }
    let url = crate::ext::net::public_https_url(cut)?;
    let host = url.host_str()?.to_ascii_lowercase();
    if host.is_empty() || crate::ext::net::is_private_host(&host) {
        return None;
    }
    if crate::ext::aether::denied_media_host(&host) {
        return None;
    }
    crate::ext::net::HostRule::parse(&format!("https://{host}"))?;
    Some(format!("https://{host}"))
}

fn find_https_candidates(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut index = 0usize;
    while index + 8 < bytes.len() {
        if text[index..].starts_with("https://") {
            let mut end = index + 8;
            while end < text.len() {
                let c = text.as_bytes()[end] as char;
                if c.is_ascii_alphanumeric()
                    || matches!(
                        c,
                        '.' | '-'
                            | '_'
                            | '/'
                            | '?'
                            | '#'
                            | ':'
                            | '@'
                            | '!'
                            | '$'
                            | '&'
                            | '\''
                            | '('
                            | ')'
                            | '*'
                            | '+'
                            | ','
                            | ';'
                            | '='
                            | '%'
                            | '~'
                    )
                {
                    end += 1;
                } else {
                    break;
                }
            }
            if end > index + 8 {
                out.push(text[index..end].to_string());
            }
            index = end;
        } else {
            index += 1;
        }
    }
    out
}

fn maker_block_reject_reason(block: &str) -> Option<String> {
    let lower = block.to_ascii_lowercase();
    if lower.contains("torrent") {
        return Some("Torrents are not supported.".to_string());
    }
    for key in [
        "paid",
        "paidservice",
        "ispaid",
        "drm",
        "hasdrm",
        "widevine",
        "playready",
        "fairplay",
    ] {
        if get_bool(block, &[key]).unwrap_or(false) {
            return Some("Paid and DRM sources are rejected.".to_string());
        }
    }
    None
}

fn validate_declared_host(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().to_string();
    if trimmed.is_empty() {
        return Err("Host is not a usable HTTPS origin.".to_string());
    }
    let parsed = crate::ext::net::HostRule::parse(&trimmed);
    let Some(rule) = parsed else {
        if crate::ext::net::public_https_url(&trimmed).is_none() {
            return Err("Private hosts are rejected.".to_string());
        }
        return Err("Host is not a usable HTTPS origin.".to_string());
    };
    if crate::ext::aether::denied_media_host(rule.host()) {
        return Err("Paid and DRM hosts are rejected.".to_string());
    }
    Ok(trimmed)
}

fn maker_media_origins(
    block: &str,
    declared: &[String],
    bindings: &HashMap<String, Vec<String>>,
) -> Result<Vec<String>, String> {
    if let Some(reason) = maker_block_reject_reason(block) {
        return Err(reason);
    }
    // Tier A: hosts the registry entry declared itself.
    let mut hosts: Vec<String> = Vec::new();
    for raw in declared {
        let kept = validate_declared_host(raw)?;
        if !hosts.contains(&kept) {
            hosts.push(kept);
        }
    }
    if !hosts.is_empty() {
        hosts.truncate(16);
        return Ok(hosts);
    }
    let mut candidates: Vec<String> = Vec::new();
    for key in [
        "embedUrl",
        "embedURL",
        "baseUrl",
        "baseURL",
        "base",
        "url",
        "origin",
        "domain",
        "pattern",
        "endpoint",
        "apiUrl",
        "scrapeUrl",
        "sourceUrl",
    ] {
        if let Some(value) = get_string_field(block, &[key]) {
            candidates.push(value);
        }
    }
    for key in [
        "urls",
        "origins",
        "domains",
        "embeds",
        "patterns",
        "bases",
        "embedUrls",
        "baseUrls",
    ] {
        if let Some(list) = get_string_array(block, &[key]) {
            candidates.extend(list);
        }
    }
    // Tier B: a literal URL written under a URL shaped key in the block.
    let tier_b = origins_from_candidates(&candidates)?;
    if !tier_b.is_empty() {
        return Ok(tier_b);
    }
    // Tier C: module level bindings this block references. This is where a
    // real provider keeps its origin, since no provider declares `hosts`.
    let mut from_bindings: Vec<String> = Vec::new();
    for token in identifier_tokens(block) {
        let Some(values) = bindings.get(&token) else {
            continue;
        };
        for value in values {
            if let Some(origin) = origin_from_pattern(value) {
                if !from_bindings.contains(&origin) {
                    from_bindings.push(origin);
                }
            }
            if from_bindings.len() >= 16 {
                break;
            }
        }
        if from_bindings.len() >= 16 {
            break;
        }
    }
    if !from_bindings.is_empty() {
        from_bindings.truncate(16);
        return Ok(from_bindings);
    }
    // Tier D: any https origin written anywhere in the block itself, which
    // covers a scraper that spells its host out inside `scrape`.
    let inline = find_https_candidates(block);
    origins_from_candidates(&inline)
}

fn synthesize_maker_entry(
    entry: &RegistryEntry,
    bindings: &HashMap<String, Vec<String>>,
) -> Result<(RegistryEntry, bool), String> {
    if entry
        .code
        .as_deref()
        .is_some_and(|code| code.contains("pstream.resolve"))
    {
        return Ok((entry.clone(), false));
    }
    if entry.id.trim().is_empty() || entry.name.trim().is_empty() {
        return Err("Missing id or name.".to_string());
    }
    let hosts = maker_media_origins(&entry.raw, &entry.hosts, bindings)?;
    if hosts.is_empty() {
        return Err("Needs review: missing hosts. No hosts were invented.".to_string());
    }
    let id = normalize_maker_id(&entry.id)
        .ok_or_else(|| "Id is not usable after cleanup.".to_string())?;
    let code = crate::ext::aether::synthesized_bridge_code(&hosts);
    if !code.contains("pstream.resolve") {
        return Err("Bridge code did not validate.".to_string());
    }
    let mut made = entry.clone();
    made.id = id;
    made.hosts = hosts;
    made.code = Some(code);
    made.manifest_url = None;
    made.code_hash = None;
    Ok((made, true))
}

fn entry_to_pack_json(entry: &RegistryEntry, description: &str) -> serde_json::Value {
    let mut item = serde_json::json!({
        "id": entry.id,
        "name": entry.name,
        "version": entry.version,
        "description": description,
        "hosts": entry.hosts,
        "kinds": entry.kinds,
        "code": entry.code.clone().unwrap_or_default(),
    });
    if let Some(url) = &entry.manifest_url {
        item["manifestUrl"] = serde_json::Value::String(url.clone());
    }
    if let Some(hash) = &entry.code_hash {
        item["codeSha256"] = serde_json::Value::String(hash.clone());
    }
    if let Some(meta) = &entry.meta {
        item["meta"] = serde_json::json!({
            "fourK": meta.four_k,
            "dualAudio": meta.dual_audio,
            "subtitles": meta.subtitles,
            "ads": meta.ads,
        });
    }
    item
}

fn validate_candidate(entry: &RegistryEntry, registry_label: &str) -> Result<ValidEntry, String> {
    let description = format!(
        "Fork {} {} from {}. Disabled until you enable it.",
        entry.kind, entry.name, registry_label
    );
    let pack = serde_json::json!({
        "version": "1.0.0",
        "sources": [entry_to_pack_json(entry, &description)],
    });
    match crate::ext::aether::parse_pack(&pack.to_string()) {
        Ok((mut valid, _, _)) => valid
            .pop()
            .ok_or_else(|| "entry did not validate".to_string()),
        Err(error) => Err(error.message.clone()),
    }
}

pub async fn load_registry(
    source: &str,
    app_version: &str,
) -> AppResult<(ForkRegistryPreview, Vec<ValidEntry>)> {
    let trimmed = source.trim().to_string();
    if trimmed.is_empty() || trimmed.len() > 4096 {
        return Err(AppError::validation("Enter the fork registry URL."));
    }
    let url = validate_fork_registry_source(&trimmed)?;
    let resolved = resolve_registry(&url, app_version).await?;
    build_preview(&resolved)
}

fn build_preview(resolved: &ResolvedRegistry) -> AppResult<(ForkRegistryPreview, Vec<ValidEntry>)> {
    let (listed, mut dropped, mut warnings) =
        parse_registry_text(&resolved.text, &resolved.version);
    // Origins are declared once for the whole bundle and referenced from each
    // block, so read them before any entry is mapped.
    let bindings = collect_https_bindings(&resolved.text);
    if listed.is_empty() && dropped == 0 {
        return Err(AppError::fork_no_source_list());
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut previews = Vec::new();
    let mut valid_entries = Vec::new();
    for entry in &listed {
        let preview_id = normalize_maker_id(&entry.id).unwrap_or_else(|| entry.id.clone());
        if !seen.insert(preview_id.clone()) {
            dropped += 1;
            warnings.push(format!("dropped duplicate fork source {}", entry.id));
            previews.push(ForkRegistryEntryPreview {
                id: preview_id,
                name: entry.name.clone(),
                version: entry.version.clone(),
                kind: entry.kind.clone(),
                hosts: entry.hosts.clone(),
                meta: entry.meta.clone(),
                installable: false,
                generated: false,
                note: Some("Duplicate id. The first entry wins.".to_string()),
            });
            continue;
        }
        let (candidate, generated) = match synthesize_maker_entry(entry, &bindings) {
            Ok((made, was_made)) => (made, was_made),
            Err(note) => {
                dropped += 1;
                warnings.push(format!("dropped fork source {}: {note}", entry.id));
                previews.push(ForkRegistryEntryPreview {
                    id: preview_id,
                    name: entry.name.clone(),
                    version: entry.version.clone(),
                    kind: entry.kind.clone(),
                    hosts: entry.hosts.clone(),
                    meta: entry.meta.clone(),
                    installable: false,
                    generated: false,
                    note: Some(note),
                });
                continue;
            }
        };
        match validate_candidate(&candidate, &resolved.label) {
            Ok(valid) => {
                let note = if generated {
                    Some("Generated bridge code. Review hosts before enabling.".to_string())
                } else {
                    None
                };
                previews.push(ForkRegistryEntryPreview {
                    id: valid.id.clone(),
                    name: entry.name.clone(),
                    version: entry.version.clone(),
                    kind: entry.kind.clone(),
                    hosts: valid.hosts.clone(),
                    meta: valid.meta.clone(),
                    installable: true,
                    generated,
                    note,
                });
                valid_entries.push(valid);
            }
            Err(reason) => {
                dropped += 1;
                warnings.push(format!("dropped fork source {}: {reason}", entry.id));
                previews.push(ForkRegistryEntryPreview {
                    id: preview_id,
                    name: entry.name.clone(),
                    version: entry.version.clone(),
                    kind: entry.kind.clone(),
                    hosts: candidate.hosts.clone(),
                    meta: entry.meta.clone(),
                    installable: false,
                    generated: false,
                    note: Some(reason),
                });
            }
        }
    }
    warnings.sort();
    warnings.dedup();
    let mut final_warnings = resolved.guidance.clone();
    final_warnings.extend(warnings);
    let preview = ForkRegistryPreview {
        registry: resolved.label.clone(),
        source_url: resolved.file_url.clone(),
        version: resolved.version.clone(),
        sources: previews,
        dropped,
        warnings: final_warnings,
    };
    Ok((preview, valid_entries))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    fn good_code() -> String {
        "globalThis.marquee = { \"pstream.resolve\"() { return { streams: [] }; } };".to_string()
    }

    fn registry_with(blocks: &str) -> String {
        format!(
            "// Fork registry sample.\nexport const sources = [{blocks}];\nexport function gatherAllSources() {{ return sources; }}\nexport const embeds = [];\nexport function gatherAllEmbeds() {{ return embeds; }}\n"
        )
    }

    fn source_block(id: &str, hosts: &str, extra: &str) -> String {
        format!(
            "{{ id: \"{id}\", name: \"Example\", version: \"1.0.0\", hosts: [{hosts}], code: `{code}`, {extra} }}",
            code = good_code()
        )
    }

    fn start_server(routes: std::collections::HashMap<String, (u16, String, String)>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        thread::spawn(move || {
            for stream in listener.incoming().take(routes.len() + 4) {
                let Ok(mut stream) = stream else { break };
                let mut buf = [0u8; 8192];
                let Ok(read) = stream.read(&mut buf) else {
                    break;
                };
                let request = String::from_utf8_lossy(&buf[..read]).to_string();
                let path = request
                    .lines()
                    .next()
                    .unwrap_or("")
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .to_string();
                let path_key = path.split('?').next().unwrap_or("/").to_string();
                let (status, body, content_type) = routes.get(&path_key).cloned().unwrap_or((
                    404,
                    "missing".to_string(),
                    "text/plain".to_string(),
                ));
                let reason = match status {
                    200 => "OK",
                    302 => "Found",
                    404 => "Not Found",
                    _ => "OK",
                };
                let mut response = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    body.len()
                );
                if status == 302 {
                    response.push_str(&format!("Location: {body}\r\n"));
                    response.push_str("\r\n");
                } else {
                    response.push_str("\r\n");
                    response.push_str(&body);
                }
                let _ = stream.write_all(response.as_bytes());
            }
        });
        format!("http://127.0.0.1:{}/", addr.port())
    }

    #[test]
    fn registry_policy_rejects_bad_inputs() {
        assert!(validate_fork_registry_source("https://github.com/example/fork").is_ok());
        assert!(
            validate_fork_registry_source("https://github.com/example/fork/tree/main/src").is_ok()
        );
        assert!(
            validate_fork_registry_source("https://www.npmjs.com/package/example-fork").is_ok()
        );
        assert!(validate_fork_registry_source("https://registry.npmjs.org/example-fork").is_ok());
        assert!(validate_fork_registry_source("http://github.com/example/fork").is_err());
        assert!(
            validate_fork_registry_source("https://user:secret@github.com/example/fork").is_err()
        );
        assert!(validate_fork_registry_source("https://github.com:8443/example/fork").is_err());
        assert!(validate_fork_registry_source("https://127.0.0.1/example/fork").is_err());
        assert!(validate_fork_registry_source("https://example.com/some/repo").is_err());
        assert!(validate_fork_registry_source("https://github.com/only-owner").is_err());
    }

    #[test]
    fn ref_parsing_reads_branches_and_versions() {
        let url = Url::parse("https://github.com/example/fork/tree/next/packages").expect("url");
        match parse_registry_ref(&url).expect("ref") {
            RegistryRef::GitHub {
                owner,
                repo,
                branch,
                subdir,
                ..
            } => {
                assert_eq!(owner, "example");
                assert_eq!(repo, "fork");
                assert_eq!(branch, Some("next".to_string()));
                assert_eq!(subdir, "packages");
            }
            RegistryRef::Npm { .. } => panic!("wrong kind"),
        }
        let url = Url::parse("https://www.npmjs.com/package/example-fork/v/1.2.3").expect("url");
        match parse_registry_ref(&url).expect("ref") {
            RegistryRef::Npm { name, version, .. } => {
                assert_eq!(name, "example-fork");
                assert_eq!(version, Some("1.2.3".to_string()));
            }
            RegistryRef::GitHub { .. } => panic!("wrong kind"),
        }
    }

    #[test]
    fn static_parse_lists_sources_and_embeds() {
        let text = format!(
            "export const sources = [{s}];\nexport const embeds = [{e}];",
            s = source_block(
                "app.marquee.fork-example",
                "\"https://media.example.com\"",
                "meta: { fourK: true, subtitles: true }"
            ),
            e = "{ id: \"app.marquee.fork-embed\", name: \"Example embed\", version: \"1.0.0\", hosts: [\"https://cdn.example.com\"], code: `globalThis.marquee = { \"pstream.resolve\"() { return { streams: [] }; } };` }"
        );
        let (entries, dropped, _) = parse_registry_text(&text, "1.0.0");
        assert_eq!(dropped, 0);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].kind, "source");
        assert_eq!(entries[1].kind, "embed");
        assert!(entries[0].meta.as_ref().is_some_and(|m| m.four_k));
    }

    #[test]
    fn static_parse_ignores_scripts_and_comments() {
        let text = format!(
            "// sources = [{{ fake }}];\n/* embeds = [{{ fake }}]; */\nexport const sources = [{s}];\n",
            s = source_block("app.marquee.fork-real", "\"https://media.example.com\"", "")
        );
        let (entries, dropped, _) = parse_registry_text(&text, "1.0.0");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "app.marquee.fork-real");
        assert_eq!(dropped, 0);
    }

    #[tokio::test]
    async fn marked_file_found_and_missing_lists_nothing() {
        let body = registry_with(&source_block(
            "app.marquee.fork-example",
            "\"https://media.example.com\"",
            "",
        ));
        let mut routes = std::collections::HashMap::new();
        routes.insert(
            "/src/all.ts".to_string(),
            (200, body, "text/plain".to_string()),
        );
        let base = start_server(routes);
        let found_url = Url::parse(&format!("{base}src/all.ts")).expect("url");
        let missing_url = Url::parse(&format!("{base}nope.ts")).expect("url");
        let (text, url) = first_marked_file(&[found_url], "test")
            .await
            .expect("found");
        assert!(has_registry_marker(&text));
        assert!(url.as_str().contains("all.ts"));
        let error = first_marked_file(&[missing_url], "test")
            .await
            .expect_err("missing");
        assert_eq!(error.code.as_str(), "FORK_NO_SOURCE_LIST");
    }

    #[test]
    fn paid_host_is_rejected() {
        let text = registry_with(
            &[
                source_block("app.marquee.fork-good", "\"https://media.example.com\"", ""),
                source_block("app.marquee.fork-paid", "\"https://netflix.com\"", ""),
            ]
            .join(","),
        );
        let resolved = ResolvedRegistry {
            label: "github.com/example/fork".to_string(),
            file_url: "https://raw.githubusercontent.com/example/fork/main/src/all.ts".to_string(),
            text,
            version: "1.0.0".to_string(),
            guidance: Vec::new(),
        };
        let (preview, valid) = build_preview(&resolved).expect("preview");
        assert_eq!(valid.len(), 1);
        assert_eq!(valid[0].id, "app.marquee.fork-good");
        assert_eq!(preview.dropped, 1);
        assert!(preview.sources.iter().any(|s| !s.installable));
    }

    #[tokio::test]
    async fn redirect_to_private_fails_closed() {
        let mut routes = std::collections::HashMap::new();
        routes.insert(
            "/src/all.ts".to_string(),
            (
                302,
                "https://192.168.50.20/all.ts".to_string(),
                "text/plain".to_string(),
            ),
        );
        let base = start_server(routes);
        let url = Url::parse(&format!("{base}src/all.ts")).expect("url");
        let error = fetch_text(&url, "test", "text/plain")
            .await
            .expect_err("denied");
        assert_eq!(error.code.as_str(), "EXT_DENIED");
    }

    #[test]
    fn bad_entries_drop_and_duplicates_dedupe() {
        let text = format!(
            "export const sources = [{good}, {{ name: \"No id\" }}, {dup}, {dup}];",
            good = source_block("app.marquee.fork-good", "\"https://media.example.com\"", ""),
            dup = source_block("app.marquee.fork-same", "\"https://media.example.com\"", ""),
        );
        let resolved = ResolvedRegistry {
            label: "github.com/example/fork".to_string(),
            file_url: "https://raw.githubusercontent.com/example/fork/main/src/all.ts".to_string(),
            text,
            version: "1.0.0".to_string(),
            guidance: Vec::new(),
        };
        let (preview, valid) = build_preview(&resolved).expect("preview");
        assert_eq!(valid.len(), 2);
        assert!(preview.dropped >= 2);
        assert!(preview.warnings.iter().any(|w| w.contains("duplicate")));
    }

    #[test]
    fn upstream_disabled_entries_are_dropped() {
        let text = "export const sources = [{ id: \"app.marquee.fork-old\", name: \"Old\", version: \"1.0.0\", disabled: true }];"
            .to_string();
        let (entries, dropped, warnings) = parse_registry_text(&text, "1.0.0");
        assert_eq!(entries.len(), 0);
        assert_eq!(dropped, 1);
        assert!(warnings.iter().any(|w| w.contains("disabled upstream")));
    }

    #[test]
    fn package_json_dep_hop_reads_movie_web_version() {
        let api_package = r#"{
            "name": "example-providers-api",
            "version": "1.0.0",
            "dependencies": { "@movie-web/providers": "^2.2.0" }
        }"#;
        assert_eq!(
            providers_dependency_version(api_package).as_deref(),
            Some("2.2.0")
        );
        let tilde_package = r#"{
            "dependencies": { "@movie-web/providers": "~2.4.13" }
        }"#;
        assert_eq!(
            providers_dependency_version(tilde_package).as_deref(),
            Some("2.4.13")
        );
        let no_dep = r#"{"name": "example", "dependencies": {"other": "^1.0.0"}}"#;
        assert!(providers_dependency_version(no_dep).is_none());
        assert_eq!(clean_dependency_version("^2.2.0").as_deref(), Some("2.2.0"));
        assert_eq!(
            clean_dependency_version(">=2.2.0 <3.0.0").as_deref(),
            Some("2.2.0")
        );
        assert!(clean_dependency_version("").is_none());
    }

    #[test]
    fn npm_bundle_text_parses_with_same_markers() {
        let bundled = format!(
            "\"use strict\";var sources=[{s}];var embeds=[{e}];exports.gatherAllSources=function(){{return sources}};",
            s = source_block(
                "app.marquee.fork-bundle",
                "\"https://media.example.com\"",
                ""
            ),
            e = "{ id: \"app.marquee.fork-bundle-embed\", name: \"Example embed\", version: \"1.0.0\", hosts: [\"https://cdn.example.com\"], code: `globalThis.marquee = { \"pstream.resolve\"() { return { streams: [] }; } };` }"
        );
        assert!(has_registry_marker(&bundled));
        let (entries, dropped, _) = parse_registry_text(&bundled, "2.4.13");
        assert_eq!(dropped, 0);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, "app.marquee.fork-bundle");
        assert_eq!(entries[0].version, "1.0.0");
    }

    #[test]
    fn api_repo_guidance_names_npm_and_scrape() {
        let guidance = providers_api_guidance("@movie-web/providers", "2.2.0");
        assert!(guidance.iter().any(|w| w.contains("@movie-web/providers")));
        assert!(guidance.iter().any(|w| w.contains("2.2.0")));
        assert!(guidance
            .iter()
            .any(|w| w.contains("deployable API") || w.contains("deployable")));
        assert!(guidance.iter().any(|w| w.contains("/scrape")));
        assert!(guidance.iter().any(|w| w.contains("PROXY_URL")));
        let text = registry_with(&source_block(
            "app.marquee.fork-good",
            "\"https://media.example.com\"",
            "",
        ));
        let resolved = ResolvedRegistry {
            label: "github.com/example/providers-api".to_string(),
            file_url: "https://cdn.jsdelivr.net/npm/@movie-web/providers@2.2.0/lib/index.js"
                .to_string(),
            text,
            version: "2.2.0".to_string(),
            guidance: guidance.clone(),
        };
        let (preview, valid) = build_preview(&resolved).expect("preview");
        assert_eq!(valid.len(), 1);
        assert!(preview
            .warnings
            .iter()
            .any(|w| w.contains("@movie-web/providers")));
        assert!(preview.warnings.iter().any(|w| w.contains("/scrape")));
        assert!(preview.warnings[0].contains("@movie-web/providers"));
    }

    fn maker_block(id: &str, maker: &str, hosts: &str) -> String {
        format!(
            "{maker}({{ id: \"{id}\", name: \"Example\", rank: 160, hosts: [{hosts}], code: `{code}` }})",
            code = good_code()
        )
    }

    #[test]
    fn bundled_maker_blocks_parse_with_example_hosts() {
        let text = format!(
            "const a = {};\nconst b = {};\n",
            maker_block(
                "app.marquee.fork-bundle-source",
                "makeSourcerer",
                "\"https://media.example.com\""
            ),
            maker_block(
                "app.marquee.fork-bundle-embed",
                "makeEmbed",
                "\"https://cdn.example.com\""
            ),
        );
        assert!(has_registry_marker(&text));
        let (entries, dropped, _) = parse_registry_text(&text, "2.4.13");
        assert_eq!(dropped, 0);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].kind, "source");
        assert_eq!(entries[1].kind, "embed");
        assert_eq!(entries[0].id, "app.marquee.fork-bundle-source");
        let resolved = ResolvedRegistry {
            label: "npm:@movie-web/providers@2.4.13".to_string(),
            file_url: "https://cdn.jsdelivr.net/npm/@movie-web/providers@2.4.13/lib/index.js"
                .to_string(),
            text,
            version: "2.4.13".to_string(),
            guidance: npm_bundle_guidance("@movie-web/providers", "2.4.13"),
        };
        let (preview, valid) = build_preview(&resolved).expect("preview");
        assert_eq!(valid.len(), 2);
        assert!(preview.sources.iter().all(|s| s.installable));
        assert!(preview
            .warnings
            .iter()
            .any(|w| w.contains("@movie-web/providers")));
    }

    #[test]
    fn bundled_runtime_without_hosts_drops_with_note() {
        let text = "const whvxScraper = makeSourcerer({ id: \"whvx\", name: \"WHVX\", rank: 160, disabled: false, scrapeMovie: comboScraper, scrapeShow: comboScraper });".to_string();
        assert!(has_registry_marker(&text));
        let (entries, _, _) = parse_registry_text(&text, "2.4.13");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "whvx");
        let resolved = ResolvedRegistry {
            label: "npm:@movie-web/providers@2.4.13".to_string(),
            file_url: "https://cdn.jsdelivr.net/npm/@movie-web/providers@2.4.13/lib/index.js"
                .to_string(),
            text,
            version: "2.4.13".to_string(),
            guidance: npm_bundle_guidance("@movie-web/providers", "2.4.13"),
        };
        let (preview, valid) = build_preview(&resolved).expect("preview");
        assert!(valid.is_empty());
        assert_eq!(preview.sources.len(), 1);
        assert!(!preview.sources[0].installable);
    }

    #[test]
    fn bundled_maker_blocks_reject_paid_and_dedupe() {
        let text = format!(
            "{}, {}, {}",
            maker_block(
                "app.marquee.fork-good",
                "makeSourcerer",
                "\"https://media.example.com\""
            ),
            maker_block(
                "app.marquee.fork-paid",
                "makeEmbed",
                "\"https://netflix.com\""
            ),
            maker_block(
                "app.marquee.fork-good",
                "makeSourcerer",
                "\"https://media.example.com\""
            ),
        );
        let resolved = ResolvedRegistry {
            label: "npm:@movie-web/providers@2.4.13".to_string(),
            file_url: "https://cdn.jsdelivr.net/npm/@movie-web/providers@2.4.13/lib/index.js"
                .to_string(),
            text,
            version: "2.4.13".to_string(),
            guidance: Vec::new(),
        };
        let (preview, valid) = build_preview(&resolved).expect("preview");
        assert_eq!(valid.len(), 1);
        assert_eq!(valid[0].id, "app.marquee.fork-good");
        assert!(preview.dropped >= 2);
        assert!(preview.warnings.iter().any(|w| w.contains("duplicate")));
    }

    #[test]
    fn latest_tag_parse_reads_dist_tag() {
        let packument = r#"{
            "name": "@movie-web/providers",
            "dist-tags": { "latest": "2.4.13" }
        }"#;
        assert_eq!(parse_npm_latest_tag(packument).as_deref(), Some("2.4.13"));
        let missing = r#"{"name": "example", "dist-tags": {}}"#;
        assert!(parse_npm_latest_tag(missing).is_none());
        assert!(parse_npm_latest_tag("not json").is_none());
        let bad = r#"{"dist-tags": {"latest": "not-a-version"}}"#;
        assert!(parse_npm_latest_tag(bad).is_none());
    }

    #[test]
    fn fallback_versions_order_latest_then_known_good() {
        let tried: Vec<String> = Vec::new();
        let out = npm_fallback_versions(Some("2.4.13"), MOVIE_WEB_PROVIDERS_NPM, &tried);
        assert_eq!(out, vec!["2.4.13".to_string()]);
        let out = npm_fallback_versions(Some("2.3.1"), MOVIE_WEB_PROVIDERS_NPM, &tried);
        assert_eq!(out, vec!["2.3.1".to_string(), "2.4.13".to_string()]);
        let out = npm_fallback_versions(None, MOVIE_WEB_PROVIDERS_NPM, &tried);
        assert_eq!(out, vec!["2.4.13".to_string()]);
        let out = npm_fallback_versions(Some("1.0.0"), "example-pkg", &tried);
        assert_eq!(out, vec!["1.0.0".to_string()]);
        let tried = vec!["2.4.13".to_string()];
        let out = npm_fallback_versions(Some("2.4.13"), MOVIE_WEB_PROVIDERS_NPM, &tried);
        assert!(out.is_empty());
    }

    #[test]
    fn npm_bundle_guidance_names_bundle_and_scrape() {
        let guidance = npm_bundle_guidance("@movie-web/providers", "2.4.13");
        assert!(guidance.iter().any(|w| w.contains("@movie-web/providers")));
        assert!(guidance.iter().any(|w| w.contains("2.4.13")));
        assert!(guidance.iter().any(|w| w.contains("/scrape")));
        assert!(guidance.iter().any(|w| w.contains("Preview never calls")));
    }

    fn maker_without_code(id: &str, maker: &str, fields: &str) -> String {
        format!("{maker}({{ id: \"{id}\", name: \"Example\", rank: 10, {fields} }})")
    }

    #[test]
    fn maker_without_code_builds_bridge_when_hosts_exist() {
        let text = maker_without_code(
            "app.marquee.fork-bridge",
            "makeSourcerer",
            "hosts: [\"https://media.example.com\"]",
        );
        let resolved = ResolvedRegistry {
            label: "npm:@movie-web/providers@2.4.13".to_string(),
            file_url: "https://cdn.jsdelivr.net/npm/@movie-web/providers@2.4.13/lib/index.js"
                .to_string(),
            text,
            version: "2.4.13".to_string(),
            guidance: Vec::new(),
        };
        let (preview, valid) = build_preview(&resolved).expect("preview");
        assert_eq!(valid.len(), 1);
        assert_eq!(preview.sources.len(), 1);
        assert!(preview.sources[0].installable);
        assert!(preview.sources[0].generated);
        assert!(preview.sources[0]
            .note
            .as_deref()
            .unwrap_or("")
            .contains("Generated"));
        assert!(valid[0].code.contains("pstream.resolve"));
        assert!(valid[0].code.contains("net.fetch"));
        assert!(!valid[0].code.contains("eval"));
        assert_eq!(
            valid[0].hosts,
            vec!["https://media.example.com".to_string()]
        );
    }

    #[test]
    fn maker_without_hosts_stays_not_installable() {
        let text = maker_without_code("app.marquee.fork-missing", "makeEmbed", "rank: 10");
        let resolved = ResolvedRegistry {
            label: "npm:@movie-web/providers@2.4.13".to_string(),
            file_url: "https://cdn.jsdelivr.net/npm/@movie-web/providers@2.4.13/lib/index.js"
                .to_string(),
            text,
            version: "2.4.13".to_string(),
            guidance: Vec::new(),
        };
        let (preview, valid) = build_preview(&resolved).expect("preview");
        assert!(valid.is_empty());
        assert_eq!(preview.sources.len(), 1);
        assert!(!preview.sources[0].installable);
        assert!(!preview.sources[0].generated);
        assert!(preview.sources[0]
            .note
            .as_deref()
            .unwrap_or("")
            .contains("missing hosts"));
    }

    // Shaped like the published @movie-web/providers bundle: the origin lives
    // in a module level binding and the block only mentions the identifier.
    fn provider_bundle_fixture() -> String {
        [
            r#"const baseUrl$1 = "https://mp4hydra.org/";"#,
            r#"const headers$4 = { Origin: "https://www.vidbinge.com" };"#,
            r#"const mp4hydraScraper = makeSourcerer({
  id: "mp4hydra",
  name: "Mp4Hydra",
  rank: 35,
  flags: [flags.CORS_ALLOWED],
  async scrapeMovie(ctx) {
    const page = await ctx.fetcher(`${baseUrl$1}/search?query=${encodeURIComponent(ctx.url)}`);
    return { embeds: [], stream: [] };
  }
});"#,
            r#"const streamtapeScraper = makeEmbed({
  id: "streamtape",
  name: "Streamtape",
  rank: 160,
  async scrape(ctx) {
    const html = await ctx.fetcher(ctx.url);
    return { stream: [] };
  }
});"#,
        ]
        .join("\n")
    }

    #[test]
    fn module_level_bindings_supply_the_hosts_a_block_only_references() {
        let bindings = collect_https_bindings(&provider_bundle_fixture());
        assert_eq!(
            bindings.get("baseUrl$1"),
            Some(&vec!["https://mp4hydra.org/".to_string()])
        );
        assert!(
            !bindings.contains_key("headers$4"),
            "only scalar bindings are read; a URL inside an object literal is \
             not attributed to the object it sits in"
        );
        assert!(!bindings.contains_key("ctx"));

        let resolved = ResolvedRegistry {
            label: "npm:@movie-web/providers@2.4.13".to_string(),
            file_url: "https://cdn.jsdelivr.net/npm/@movie-web/providers@2.4.13/lib/index.js"
                .to_string(),
            text: provider_bundle_fixture(),
            version: "2.4.13".to_string(),
            guidance: Vec::new(),
        };
        let (preview, valid) = build_preview(&resolved).expect("preview");
        let installable: Vec<&str> = preview
            .sources
            .iter()
            .filter(|s| s.installable)
            .map(|s| s.id.as_str())
            .collect();
        assert_eq!(
            installable,
            vec!["app.marquee.fork-mp4hydra"],
            "the block that references baseUrl$1 resolves its host"
        );
        assert_eq!(valid.len(), 1);
        assert_eq!(
            valid[0].hosts,
            vec!["https://mp4hydra.org".to_string()],
            "the trailing slash is dropped and only the referenced host is allowed"
        );
        assert!(valid[0].code.contains("pstream.resolve"));
        assert!(
            !valid[0]
                .hosts
                .contains(&"https://www.vidbinge.com".to_string()),
            "a binding the block never mentions is not granted"
        );

        // An embed that only rewrites a URL handed to it has no host of its
        // own, so it stays a review note rather than a guessed install.
        let rejected = preview
            .sources
            .iter()
            .find(|s| s.id == "app.marquee.fork-streamtape")
            .expect("streamtape listed");
        assert!(!rejected.installable);
        assert!(rejected
            .note
            .as_deref()
            .unwrap_or("")
            .contains("missing hosts"));
    }

    #[test]
    fn a_declared_host_still_wins_over_a_binding() {
        let text = format!(
            "const baseUrl$1 = \"https://mp4hydra.org/\";\n{}",
            maker_without_code(
                "app.marquee.fork-declared",
                "makeSourcerer",
                "hosts: [\"https://media.example.com\"]"
            )
        );
        let resolved = ResolvedRegistry {
            label: "npm:@movie-web/providers@2.4.13".to_string(),
            file_url: "https://cdn.jsdelivr.net/npm/@movie-web/providers@2.4.13/lib/index.js"
                .to_string(),
            text,
            version: "2.4.13".to_string(),
            guidance: Vec::new(),
        };
        let (_, valid) = build_preview(&resolved).expect("preview");
        assert_eq!(
            valid[0].hosts,
            vec!["https://media.example.com".to_string()],
            "an explicit declaration is the strongest signal and is not widened"
        );
    }

    #[test]
    fn identifier_tokens_keep_dollar_names_and_skip_short_words() {
        let tokens = identifier_tokens("await ctx.fetcher(`${baseUrl$1}/x`); flags.CORS_ALLOWED");
        assert!(tokens.contains(&"baseUrl$1".to_string()));
        assert!(tokens.contains(&"CORS_ALLOWED".to_string()));
        assert!(tokens.contains(&"fetcher".to_string()));
        assert!(
            !tokens.iter().any(|t| t.as_str() == "x"),
            "single letter names are skipped"
        );
        assert!(!tokens.iter().any(|t| t.as_str() == "ctxx"));
    }

    #[test]
    fn maker_paid_host_is_rejected() {
        let text = maker_without_code(
            "app.marquee.fork-paid",
            "makeSourcerer",
            "hosts: [\"https://netflix.com\"]",
        );
        let resolved = ResolvedRegistry {
            label: "npm:@movie-web/providers@2.4.13".to_string(),
            file_url: "https://cdn.jsdelivr.net/npm/@movie-web/providers@2.4.13/lib/index.js"
                .to_string(),
            text,
            version: "2.4.13".to_string(),
            guidance: Vec::new(),
        };
        let (preview, valid) = build_preview(&resolved).expect("preview");
        assert!(valid.is_empty());
        assert!(!preview.sources[0].installable);
        assert!(preview.sources[0]
            .note
            .as_deref()
            .unwrap_or("")
            .contains("Paid"));
    }

    #[test]
    fn maker_private_host_is_rejected() {
        let text = maker_without_code(
            "app.marquee.fork-private",
            "makeEmbed",
            "hosts: [\"https://192.168.50.20\"]",
        );
        let resolved = ResolvedRegistry {
            label: "npm:@movie-web/providers@2.4.13".to_string(),
            file_url: "https://cdn.jsdelivr.net/npm/@movie-web/providers@2.4.13/lib/index.js"
                .to_string(),
            text,
            version: "2.4.13".to_string(),
            guidance: Vec::new(),
        };
        let (preview, valid) = build_preview(&resolved).expect("preview");
        assert!(valid.is_empty());
        assert!(!preview.sources[0].installable);
        assert!(preview.sources[0]
            .note
            .as_deref()
            .unwrap_or("")
            .contains("Private"));
    }

    #[test]
    fn maker_embed_pattern_maps_to_origin() {
        let text = maker_without_code(
            "app.marquee.fork-pattern",
            "makeEmbed",
            "embedUrl: \"https://media.example.com/embed/{id}\"",
        );
        let resolved = ResolvedRegistry {
            label: "npm:@movie-web/providers@2.4.13".to_string(),
            file_url: "https://cdn.jsdelivr.net/npm/@movie-web/providers@2.4.13/lib/index.js"
                .to_string(),
            text,
            version: "2.4.13".to_string(),
            guidance: Vec::new(),
        };
        let (preview, valid) = build_preview(&resolved).expect("preview");
        assert_eq!(valid.len(), 1);
        assert!(preview.sources[0].installable);
        assert!(preview.sources[0].generated);
        assert_eq!(
            valid[0].hosts,
            vec!["https://media.example.com".to_string()]
        );
    }
}
