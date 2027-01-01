// Headless secret store. The desktop edition kept credentials in the Windows
// credential manager. This edition keeps the same public signatures and
// stores each value encrypted with APP_SECRET_KEY (see storage_crypto) in a
// small JSON file under the deployment data directory. A missing deployment
// key fails closed: writes and reads report the store as unavailable instead
// of falling back to plaintext.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};

use crate::error::{AppError, AppResult};
use crate::storage_crypto;

pub const KEYRING_SERVICE: &str = "app.marquee.self-hosted";
pub const TMDB_KEY_USER: &str = "tmdb";
pub const SECRET_STORE_ENV: &str = "MARQUEE_SECRET_STORE_PATH";
pub const HOST_TMDB_KEY_ENV: &str = "MARQUEE_TMDB_API_KEY";

static STORE_PATH: OnceLock<PathBuf> = OnceLock::new();
static STORE_LOCK: Mutex<()> = Mutex::new(());

/// Point the store at the deployment data directory. The server calls this
/// once at startup. Later calls are ignored so the path cannot drift.
pub fn init_secret_store_path(path: PathBuf) {
    let _ = STORE_PATH.set(path);
}

fn store_path() -> PathBuf {
    if let Some(path) = STORE_PATH.get() {
        return path.clone();
    }
    match std::env::var(SECRET_STORE_ENV) {
        Ok(value) if !value.trim().is_empty() => PathBuf::from(value),
        _ => PathBuf::from("marquee-secret-store.json"),
    }
}

fn read_map_unlocked() -> AppResult<BTreeMap<String, String>> {
    let path = store_path();
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BTreeMap::new());
        }
        Err(_) => return Err(AppError::keyring_unavailable()),
    };
    if raw.trim().is_empty() {
        return Ok(BTreeMap::new());
    }
    serde_json::from_str(&raw).map_err(|_| AppError::keyring_unavailable())
}

fn write_map_unlocked(map: &BTreeMap<String, String>) -> AppResult<()> {
    let path = store_path();
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|_| AppError::keyring_unavailable())?;
        }
    }
    let raw = serde_json::to_string(map).map_err(|_| AppError::keyring_unavailable())?;
    let temp_path = path.with_extension("json.tmp");
    write_atomic_temp(&temp_path, &raw).map_err(|_| AppError::keyring_unavailable())?;
    std::fs::rename(&temp_path, &path).map_err(|_| AppError::keyring_unavailable())
}

/// Write the staging file that the atomic rename replaces the store with.
/// On Unix the staging file is created owner read-write only (0o600), and an
/// interrupted earlier write's wider staging file is narrowed before the new
/// bytes go in, so the encrypted store never has group or other access. On
/// Windows the standard library has no ACL control: the file keeps the ACL it
/// inherits from the deployment data directory under the user profile, which
/// is normally restricted to the signed-in user. Encryption at rest is
/// unchanged on both platforms.
fn write_atomic_temp(path: &std::path::Path, raw: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        // mode() only applies when the file is created, so enforce it on a
        // staging file that a previous interrupted write left behind.
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        file.write_all(raw.as_bytes())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, raw)
    }
}

fn read_entry(user: &str) -> AppResult<Option<String>> {
    decrypt_entry(&read_map()?, user)
}

fn read_map() -> AppResult<BTreeMap<String, String>> {
    let started = crate::profiling::timer();
    let result = STORE_LOCK
        .lock()
        .map_err(|_| AppError::keyring_unavailable())
        .and_then(|_guard| read_map_unlocked());
    if let Some(started) = started {
        crate::profiling::observe(
            &crate::profiling::registry::SECRET_READ,
            &[],
            started.elapsed().as_secs_f64(),
        );
    }
    result
}

fn decrypt_entry(map: &BTreeMap<String, String>, user: &str) -> AppResult<Option<String>> {
    map.get(user)
        .map(|stored| storage_crypto::decrypt(stored))
        .transpose()
        .map_err(|_| AppError::keyring_unavailable())
}

fn write_entry(user: &str, value: &str) -> AppResult<()> {
    let encrypted = storage_crypto::encrypt(value).map_err(|_| AppError::keyring_unavailable())?;
    let _guard = STORE_LOCK
        .lock()
        .map_err(|_| AppError::keyring_unavailable())?;
    let mut map = read_map_unlocked()?;
    map.insert(user.to_string(), encrypted);
    write_map_unlocked(&map)
}

fn delete_entry(user: &str) -> AppResult<()> {
    let _guard = STORE_LOCK
        .lock()
        .map_err(|_| AppError::keyring_unavailable())?;
    let mut map = read_map_unlocked()?;
    if map.remove(user).is_some() {
        write_map_unlocked(&map)?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyKind {
    None,
    ApiKey,
    ReadToken,
}

impl KeyKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::ApiKey => "api_key",
            Self::ReadToken => "read_token",
        }
    }
}

/// A TMDB credential held in memory only. Debug is redacted so a key can never
/// reach a log line through a derived formatter.
#[derive(Clone, PartialEq, Eq, Hash)]
pub enum Credential {
    ApiKey(String),
    Bearer(String),
}

impl Credential {
    pub fn from_key(value: &str) -> AppResult<Self> {
        let key = value.trim();
        if key.is_empty() {
            return Err(AppError::validation("Enter a TMDB key first."));
        }
        if key.len() > 4096 {
            return Err(AppError::validation("That TMDB key is too long."));
        }
        if key
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
        {
            return Err(AppError::validation(
                "A TMDB key cannot contain spaces or control characters.",
            ));
        }

        match detect_key_kind(key) {
            KeyKind::ReadToken => Ok(Self::Bearer(key.to_string())),
            KeyKind::ApiKey => {
                if key.starts_with("eyJ") {
                    return Err(AppError::validation(
                        "That looks like a malformed v4 read access token.",
                    ));
                }
                if key.len() < 8 {
                    return Err(AppError::validation("That TMDB key is too short."));
                }
                Ok(Self::ApiKey(key.to_string()))
            }
            KeyKind::None => Err(AppError::validation("Enter a TMDB key first.")),
        }
    }

    pub fn kind(&self) -> KeyKind {
        match self {
            Self::ApiKey(_) => KeyKind::ApiKey,
            Self::Bearer(_) => KeyKind::ReadToken,
        }
    }

    pub fn secret(&self) -> &str {
        match self {
            Self::ApiKey(value) | Self::Bearer(value) => value,
        }
    }
}

impl fmt::Debug for Credential {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Credential")
            .field("kind", &self.kind().as_str())
            .field("secret", &"[redacted]")
            .finish()
    }
}

/// A v4 read access token is a JWT-like string with three dot separated parts
/// beginning with `eyJ`. Everything else is treated as a v3 API key.
pub fn detect_key_kind(value: &str) -> KeyKind {
    let key = value.trim();
    if key.is_empty() {
        return KeyKind::None;
    }
    let parts: Vec<&str> = key.split('.').collect();
    if key.starts_with("eyJ") && parts.len() == 3 && parts.iter().all(|part| !part.is_empty()) {
        KeyKind::ReadToken
    } else {
        KeyKind::ApiKey
    }
}

/// Per-server user key for a media server access token. The server id is a
/// public TEXT id; the token value never leaves this module except to an
/// authenticated request header.
pub fn media_server_user(kind: &str, server_id: &str) -> String {
    format!("{kind}:{server_id}")
}

pub fn read_media_server_token(kind: &str, server_id: &str) -> AppResult<Option<String>> {
    match read_entry(&media_server_user(kind, server_id))? {
        Some(value) if value.trim().is_empty() => Ok(None),
        Some(value) => Ok(Some(value)),
        None => Ok(None),
    }
}

pub fn write_media_server_token(kind: &str, server_id: &str, value: &str) -> AppResult<()> {
    write_entry(&media_server_user(kind, server_id), value)
}

pub fn delete_media_server_token(kind: &str, server_id: &str) -> AppResult<()> {
    delete_entry(&media_server_user(kind, server_id))
}

pub fn media_server_token_present(kind: &str, server_id: &str) -> bool {
    matches!(read_entry(&media_server_user(kind, server_id)), Ok(Some(value)) if !value.trim().is_empty())
}

/// Tenant-scoped media server entry name. The web surface resolves the tenant
/// from the verified subject before any command runs, so a credential stored
/// for one tenant can never be read, replaced or cleared through another
/// tenant's request, even if a caller guesses a server id.
pub fn media_server_user_scoped(tenant_id: i64, kind: &str, server_id: &str) -> String {
    format!("media:{tenant_id}:{kind}:{server_id}")
}

pub fn read_media_server_token_scoped(
    tenant_id: i64,
    kind: &str,
    server_id: &str,
) -> AppResult<Option<String>> {
    match read_entry(&media_server_user_scoped(tenant_id, kind, server_id))? {
        Some(value) if value.trim().is_empty() => Ok(None),
        Some(value) => Ok(Some(value)),
        None => Ok(None),
    }
}

pub fn write_media_server_token_scoped(
    tenant_id: i64,
    kind: &str,
    server_id: &str,
    value: &str,
) -> AppResult<()> {
    write_entry(&media_server_user_scoped(tenant_id, kind, server_id), value)
}

pub fn delete_media_server_token_scoped(
    tenant_id: i64,
    kind: &str,
    server_id: &str,
) -> AppResult<()> {
    delete_entry(&media_server_user_scoped(tenant_id, kind, server_id))
}

pub fn media_server_token_present_scoped(tenant_id: i64, kind: &str, server_id: &str) -> bool {
    matches!(read_entry(&media_server_user_scoped(tenant_id, kind, server_id)), Ok(Some(value)) if !value.trim().is_empty())
}

/// Tenant-scoped Stremio manifest entry names. A manifest URL can carry a
/// per-user credential in its path, and the manifest document itself is
/// stored beside it, so both live only in the encrypted store under the
/// caller's tenant. Another tenant's entry is never readable, replaceable or
/// clearable through this tenant's requests, even for the same addon id.
pub fn stremio_manifest_url_user_scoped(tenant_id: i64, addon_id: &str) -> String {
    format!("stremio:{tenant_id}:manifest-url:{addon_id}")
}

pub fn stremio_manifest_json_user_scoped(tenant_id: i64, addon_id: &str) -> String {
    format!("stremio:{tenant_id}:manifest-json:{addon_id}")
}

pub fn read_stremio_manifest_url_scoped(
    tenant_id: i64,
    addon_id: &str,
) -> AppResult<Option<String>> {
    match read_entry(&stremio_manifest_url_user_scoped(tenant_id, addon_id))? {
        Some(value) if value.trim().is_empty() => Ok(None),
        Some(value) => Ok(Some(value)),
        None => Ok(None),
    }
}

pub fn write_stremio_manifest_url_scoped(
    tenant_id: i64,
    addon_id: &str,
    value: &str,
) -> AppResult<()> {
    write_entry(
        &stremio_manifest_url_user_scoped(tenant_id, addon_id),
        value,
    )
}

pub fn delete_stremio_manifest_url_scoped(tenant_id: i64, addon_id: &str) -> AppResult<()> {
    delete_entry(&stremio_manifest_url_user_scoped(tenant_id, addon_id))
}

pub fn read_stremio_manifest_json_scoped(
    tenant_id: i64,
    addon_id: &str,
) -> AppResult<Option<String>> {
    match read_entry(&stremio_manifest_json_user_scoped(tenant_id, addon_id))? {
        Some(value) if value.trim().is_empty() => Ok(None),
        Some(value) => Ok(Some(value)),
        None => Ok(None),
    }
}

pub fn write_stremio_manifest_json_scoped(
    tenant_id: i64,
    addon_id: &str,
    value: &str,
) -> AppResult<()> {
    write_entry(
        &stremio_manifest_json_user_scoped(tenant_id, addon_id),
        value,
    )
}

pub fn delete_stremio_manifest_json_scoped(tenant_id: i64, addon_id: &str) -> AppResult<()> {
    delete_entry(&stremio_manifest_json_user_scoped(tenant_id, addon_id))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TmdbKeySource {
    Own,
    Server,
    Host,
}

pub struct TmdbKeys {
    pub in_use: Option<(TmdbKeySource, Credential)>,
    pub own_saved: bool,
    pub server_saved: bool,
}

impl TmdbKeys {
    pub fn credential(self) -> Option<Credential> {
        self.in_use.map(|(_, credential)| credential)
    }
}

pub fn resolve_tmdb_keys(
    subject: Option<&str>,
    host_key: Option<Credential>,
) -> AppResult<TmdbKeys> {
    let saved = read_map()?;
    let own = subject.map(tmdb_subject_user);
    let own_saved = own.as_ref().is_some_and(|own| saved.contains_key(own));
    let server_saved = saved.contains_key(TMDB_KEY_USER);
    let (source, credential) = match own {
        Some(own) if own_saved => (TmdbKeySource::Own, saved_credential(&saved, &own)),
        _ if server_saved => (
            TmdbKeySource::Server,
            saved_credential(&saved, TMDB_KEY_USER),
        ),
        _ => (TmdbKeySource::Host, host_key),
    };
    Ok(TmdbKeys {
        in_use: credential.map(|credential| (source, credential)),
        own_saved,
        server_saved,
    })
}

fn saved_credential(saved: &BTreeMap<String, String>, user: &str) -> Option<Credential> {
    let credential = decrypt_entry(saved, user)
        .and_then(|key| key.as_deref().map(Credential::from_key).transpose());
    credential.unwrap_or_else(|error| {
        tracing::warn!(code = error.code.as_str(), "a saved TMDB key is not usable");
        None
    })
}

pub fn write_server_tmdb_key(value: &str) -> AppResult<()> {
    write_entry(TMDB_KEY_USER, value)
}

pub fn delete_server_tmdb_key() -> AppResult<()> {
    delete_entry(TMDB_KEY_USER)
}

pub fn tmdb_subject_user(subject: &str) -> String {
    format!("{TMDB_KEY_USER}:subject:{subject}")
}

#[cfg(test)]
pub fn read_tmdb_key_for_subject(subject: &str) -> AppResult<Option<String>> {
    read_entry(&tmdb_subject_user(subject))
}

pub fn write_tmdb_key_for_subject(subject: &str, value: &str) -> AppResult<()> {
    write_entry(&tmdb_subject_user(subject), value)
}

pub fn delete_tmdb_key_for_subject(subject: &str) -> AppResult<()> {
    delete_entry(&tmdb_subject_user(subject))
}

#[cfg(test)]
mod tests {
    use super::*;

    static TMDB_RESOLVE_TEST_LOCK: Mutex<()> = Mutex::new(());

    struct TmdbKeyCleanup {
        subject: String,
    }

    impl Drop for TmdbKeyCleanup {
        fn drop(&mut self) {
            let _ = delete_server_tmdb_key();
            let _ = delete_tmdb_key_for_subject(&self.subject);
        }
    }

    #[test]
    fn broken_saved_server_tmdb_key_does_not_fall_through_to_host_key() {
        let _lock = TMDB_RESOLVE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let subject = format!("keyring-broken-server-subject-{}", std::process::id());
        let _cleanup = TmdbKeyCleanup {
            subject: subject.clone(),
        };
        write_server_tmdb_key("short").expect("write malformed server key");
        let host_key =
            Credential::from_key("0123456789abcdef0123456789abcdef").expect("host credential");

        let keys = resolve_tmdb_keys(Some(&subject), Some(host_key)).expect("resolve");

        assert!(
            keys.in_use.is_none(),
            "a saved but malformed server key must not fall through to the host key"
        );
        assert!(keys.server_saved);
        assert!(!keys.own_saved);
    }

    #[test]
    fn broken_own_tmdb_key_does_not_fall_through_to_server_or_host_key() {
        let _lock = TMDB_RESOLVE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let subject = format!("keyring-broken-own-subject-{}", std::process::id());
        let _cleanup = TmdbKeyCleanup {
            subject: subject.clone(),
        };
        write_tmdb_key_for_subject(&subject, "short").expect("write malformed own key");
        write_server_tmdb_key("0123456789abcdef0123456789abcdef").expect("write server key");
        let host_key =
            Credential::from_key("fedcba9876543210fedcba9876543210").expect("host credential");

        let keys = resolve_tmdb_keys(Some(&subject), Some(host_key)).expect("resolve");

        assert!(
            keys.in_use.is_none(),
            "a saved but malformed own key must not fall through to the server or host key"
        );
        assert!(keys.own_saved);
        assert!(keys.server_saved);
    }

    #[test]
    fn detects_v3_keys_and_v4_tokens() {
        assert_eq!(
            detect_key_kind("0123456789abcdef0123456789abcdef"),
            KeyKind::ApiKey
        );
        assert_eq!(
            detect_key_kind("eyJhbGciOiJIUzI1NiJ9.eyJhdWQiOiJhYmMifQ.c2lnbmF0dXJl"),
            KeyKind::ReadToken
        );
        assert_eq!(detect_key_kind("   "), KeyKind::None);
    }

    #[test]
    fn trims_whitespace_and_rejects_inside_spaces() {
        let credential =
            Credential::from_key("  0123456789abcdef0123456789abcdef  ").expect("trimmed key");
        assert_eq!(credential.kind(), KeyKind::ApiKey);
        assert!(Credential::from_key("abc def ghi").is_err());
        assert!(Credential::from_key("short").is_err());
    }

    #[test]
    fn credential_debug_never_contains_the_secret() {
        let credential =
            Credential::from_key("0123456789abcdef0123456789abcdef").expect("credential");
        let debug = format!("{credential:?}");
        assert!(debug.contains("redacted"));
        assert!(!debug.contains("0123456789abcdef"));
    }

    #[test]
    fn media_server_user_key_is_namespaced_per_server() {
        assert_eq!(media_server_user("jellyfin", "jf_1234"), "jellyfin:jf_1234");
        assert_eq!(media_server_user("plex", "px_1234"), "plex:px_1234");
        assert_ne!(
            media_server_user("jellyfin", "jf_a"),
            media_server_user("jellyfin", "jf_b")
        );
        assert_ne!(
            media_server_user("jellyfin", "shared"),
            media_server_user("plex", "shared")
        );
    }

    #[test]
    fn scoped_media_tokens_are_namespaced_per_tenant_and_encrypted() {
        let dir =
            std::env::temp_dir().join(format!("marquee-keyring-scoped-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        init_secret_store_path(dir.join("marquee-secret-store.json"));
        let server_id = format!("jf_scoped_{}", std::process::id());
        let token = "scoped-media-token-value";

        write_media_server_token_scoped(41, "jellyfin", &server_id, token).expect("write");
        assert_eq!(
            read_media_server_token_scoped(41, "jellyfin", &server_id).expect("read"),
            Some(token.to_string())
        );
        // Another tenant, another subject scope, and another kind never read it.
        assert_eq!(
            read_media_server_token_scoped(42, "jellyfin", &server_id).expect("read"),
            None
        );
        assert_eq!(
            read_media_server_token_scoped(41, "plex", &server_id).expect("read"),
            None
        );
        assert_eq!(
            read_media_server_token("jellyfin", &server_id).expect("read"),
            None
        );
        assert!(media_server_token_present_scoped(
            41, "jellyfin", &server_id
        ));
        assert!(!media_server_token_present_scoped(
            42, "jellyfin", &server_id
        ));
        assert_ne!(
            media_server_user_scoped(41, "jellyfin", &server_id),
            media_server_user("jellyfin", &server_id)
        );

        // Clearing one tenant's entry leaves the other tenant's entry intact.
        write_media_server_token_scoped(42, "jellyfin", &server_id, "other-tenant-token")
            .expect("write other");
        delete_media_server_token_scoped(41, "jellyfin", &server_id).expect("delete");
        assert_eq!(
            read_media_server_token_scoped(41, "jellyfin", &server_id).expect("read"),
            None
        );
        assert_eq!(
            read_media_server_token_scoped(42, "jellyfin", &server_id).expect("read"),
            Some("other-tenant-token".to_string())
        );
        delete_media_server_token_scoped(42, "jellyfin", &server_id).expect("delete other");

        let raw = std::fs::read_to_string(store_path()).expect("store file");
        assert!(
            !raw.contains(token) && !raw.contains("other-tenant-token"),
            "the encrypted store must not hold a plaintext media token"
        );
    }

    #[test]
    fn malformed_v4_token_is_rejected() {
        let error = Credential::from_key("eyJhbGciOiJIUzI1NiJ9.payload").expect_err("rejected");
        assert_eq!(error.code, crate::error::ErrorCode::Validation);
    }

    #[test]
    fn subject_tmdb_keys_are_namespaced_and_encrypted() {
        let dir = std::env::temp_dir().join(format!("marquee-keyring-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        init_secret_store_path(dir.join("marquee-secret-store.json"));
        let subject = format!("keyring-test-subject-{}", std::process::id());
        let other = format!("keyring-test-other-{}", std::process::id());
        let dummy = "0123456789abcdef0123456789abcdef";

        write_tmdb_key_for_subject(&subject, dummy).expect("write");
        assert_eq!(
            read_tmdb_key_for_subject(&subject).expect("read"),
            Some(dummy.to_string())
        );
        assert_eq!(read_tmdb_key_for_subject(&other).expect("read"), None);
        assert_ne!(tmdb_subject_user(&subject), TMDB_KEY_USER);
        let raw = std::fs::read_to_string(store_path()).expect("store file");
        assert!(
            !raw.contains(dummy),
            "the encrypted store must not hold the plaintext key"
        );
        delete_tmdb_key_for_subject(&subject).expect("delete");
        assert_eq!(read_tmdb_key_for_subject(&subject).expect("read"), None);
    }

    #[test]
    fn scoped_stremio_manifests_are_per_tenant_and_encrypted() {
        let dir =
            std::env::temp_dir().join(format!("marquee-keyring-stremio-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        init_secret_store_path(dir.join("marquee-secret-store.json"));
        let addon_id = format!("com.example.stremio{}", std::process::id());
        let secret = "stremio-manifest-secret-path-value";

        write_stremio_manifest_url_scoped(
            41,
            &addon_id,
            &format!("https://addons.example.com/{secret}/manifest.json"),
        )
        .expect("write url");
        write_stremio_manifest_json_scoped(41, &addon_id, "{\"id\":\"x\"}").expect("write json");
        assert_eq!(
            read_stremio_manifest_url_scoped(41, &addon_id).expect("read"),
            Some(format!("https://addons.example.com/{secret}/manifest.json"))
        );
        assert_eq!(
            read_stremio_manifest_json_scoped(41, &addon_id).expect("read"),
            Some("{\"id\":\"x\"}".to_string())
        );
        // Another tenant and the unscoped name never read the entry.
        assert_eq!(
            read_stremio_manifest_url_scoped(42, &addon_id).expect("read"),
            None
        );
        assert_eq!(
            read_stremio_manifest_json_scoped(42, &addon_id).expect("read"),
            None
        );

        delete_stremio_manifest_url_scoped(41, &addon_id).expect("delete url");
        delete_stremio_manifest_json_scoped(41, &addon_id).expect("delete json");
        assert_eq!(
            read_stremio_manifest_url_scoped(41, &addon_id).expect("read"),
            None
        );

        let raw = std::fs::read_to_string(store_path()).expect("store file");
        assert!(
            !raw.contains(secret),
            "the encrypted store must not hold a plaintext manifest address"
        );
    }

    #[cfg(unix)]
    #[test]
    fn secret_store_file_is_owner_only_on_unix() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("marquee-keyring-mode-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        init_secret_store_path(dir.join("marquee-secret-store.json"));
        write_media_server_token_scoped(
            77,
            "jellyfin",
            &format!("jf_mode_{}", std::process::id()),
            "mode-token-value",
        )
        .expect("write");

        let mode = std::fs::metadata(store_path())
            .expect("store metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "the encrypted store must be owner only");
    }
}
