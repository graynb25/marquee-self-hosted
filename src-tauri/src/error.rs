use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

static DIAGNOSTICS_SEQ: AtomicU64 = AtomicU64::new(1);

/// Stable error codes exposed over IPC. Codes are part of the v1 contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    NetworkOffline,
    NetworkTimeout,
    NetworkError,
    #[serde(rename = "TMDB_401")]
    Tmdb401,
    #[serde(rename = "TMDB_429")]
    Tmdb429,
    TmdbError,
    NoTmdbKey,
    KeyringUnavailable,
    DbBusy,
    DbCorrupt,
    DbError,
    NotFound,
    OfferUrlRejected,
    OfferUnavailable,
    OpenerError,
    PlaybackRejected,
    MediaPlaybackRejected,
    MediaPlaybackFailed,
    MediaPlaybackProxy,
    #[serde(rename = "JELLYFIN_TRANSCODE_REQUIRED")]
    JellyfinTranscodeRequired,
    #[serde(rename = "PLEX_TRANSCODE_REQUIRED")]
    PlexTranscodeRequired,
    #[serde(rename = "PLEX_TRANSCODE_FAILED")]
    PlexTranscodeFailed,
    MediaServerUnreachable,
    MediaServerAuth,
    MediaServerInvalid,
    MediaServerDenied,
    #[serde(rename = "EXT_TIMEOUT")]
    ExtensionTimeout,
    #[serde(rename = "EXT_OOM")]
    ExtensionOutOfMemory,
    #[serde(rename = "OWNER_ONLY")]
    OwnerOnly,
    #[serde(rename = "EXT_DENIED")]
    ExtensionDenied,
    #[serde(rename = "EXT_INVALID")]
    ExtensionInvalid,
    #[serde(rename = "EXT_DISABLED")]
    ExtensionDisabled,
    #[serde(rename = "EXT_UNTRUSTED")]
    ExtensionUntrusted,
    #[serde(rename = "EXT_PENDING_EXPIRED")]
    ExtensionPendingExpired,
    #[serde(rename = "EXT_ALREADY_BUILTIN")]
    ExtensionAlreadyBuiltin,
    #[serde(rename = "EXT_PACKAGE_INVALID")]
    ExtensionPackageInvalid,
    #[serde(rename = "EXT_CONSENT_REQUIRED")]
    ExtensionConsentRequired,
    #[serde(rename = "FORK_NO_SOURCE_LIST")]
    ForkNoSourceList,
    #[serde(rename = "NATIVE_UNAVAILABLE")]
    NativeUnavailable,
    #[serde(rename = "NATIVE_SESSION_UNKNOWN")]
    NativeSessionUnknown,
    #[serde(rename = "NATIVE_LOAD_FAILED")]
    NativeLoadFailed,
    #[serde(rename = "NATIVE_COMMAND_REJECTED")]
    NativeCommandRejected,
    Validation,
    Internal,
    NotImplemented,
    Unauthorized,
}

impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NetworkOffline => "NETWORK_OFFLINE",
            Self::NetworkTimeout => "NETWORK_TIMEOUT",
            Self::NetworkError => "NETWORK_ERROR",
            Self::Tmdb401 => "TMDB_401",
            Self::Tmdb429 => "TMDB_429",
            Self::TmdbError => "TMDB_ERROR",
            Self::NoTmdbKey => "NO_TMDB_KEY",
            Self::KeyringUnavailable => "KEYRING_UNAVAILABLE",
            Self::DbBusy => "DB_BUSY",
            Self::DbCorrupt => "DB_CORRUPT",
            Self::DbError => "DB_ERROR",
            Self::NotFound => "NOT_FOUND",
            Self::OfferUrlRejected => "OFFER_URL_REJECTED",
            Self::OfferUnavailable => "OFFER_UNAVAILABLE",
            Self::OpenerError => "OPENER_ERROR",
            Self::PlaybackRejected => "PLAYBACK_REJECTED",
            Self::MediaPlaybackRejected => "MEDIA_PLAYBACK_REJECTED",
            Self::MediaPlaybackFailed => "MEDIA_PLAYBACK_FAILED",
            Self::MediaPlaybackProxy => "MEDIA_PLAYBACK_PROXY",
            Self::JellyfinTranscodeRequired => "JELLYFIN_TRANSCODE_REQUIRED",
            Self::PlexTranscodeRequired => "PLEX_TRANSCODE_REQUIRED",
            Self::PlexTranscodeFailed => "PLEX_TRANSCODE_FAILED",
            Self::MediaServerUnreachable => "MEDIA_SERVER_UNREACHABLE",
            Self::MediaServerAuth => "MEDIA_SERVER_AUTH",
            Self::MediaServerInvalid => "MEDIA_SERVER_INVALID",
            Self::MediaServerDenied => "MEDIA_SERVER_DENIED",
            Self::ExtensionTimeout => "EXT_TIMEOUT",
            Self::ExtensionOutOfMemory => "EXT_OOM",
            Self::OwnerOnly => "OWNER_ONLY",
            Self::ExtensionDenied => "EXT_DENIED",
            Self::ExtensionInvalid => "EXT_INVALID",
            Self::ExtensionDisabled => "EXT_DISABLED",
            Self::ExtensionUntrusted => "EXT_UNTRUSTED",
            Self::ExtensionPendingExpired => "EXT_PENDING_EXPIRED",
            Self::ExtensionAlreadyBuiltin => "EXT_ALREADY_BUILTIN",
            Self::ExtensionPackageInvalid => "EXT_PACKAGE_INVALID",
            Self::ExtensionConsentRequired => "EXT_CONSENT_REQUIRED",
            Self::ForkNoSourceList => "FORK_NO_SOURCE_LIST",
            Self::NativeUnavailable => "NATIVE_UNAVAILABLE",
            Self::NativeSessionUnknown => "NATIVE_SESSION_UNKNOWN",
            Self::NativeLoadFailed => "NATIVE_LOAD_FAILED",
            Self::NativeCommandRejected => "NATIVE_COMMAND_REJECTED",
            Self::Validation => "VALIDATION",
            Self::Internal => "INTERNAL",
            Self::NotImplemented => "NOT_IMPLEMENTED",
            Self::Unauthorized => "UNAUTHORIZED",
        }
    }
}

/// The only error shape that crosses the IPC bridge.
///
/// `message` is safe for the UI. Raw reqwest and rusqlite errors stay in Rust;
/// diagnostics are correlated with a local log line by `diagnosticsId`.
#[derive(Debug, Clone, Serialize, thiserror::Error)]
#[serde(rename_all = "camelCase")]
#[error("{message}")]
pub struct AppError {
    pub code: ErrorCode,
    pub message: String,
    pub diagnostics_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_sec: Option<u64>,
    /// A safe, validated browser link that gives the user a next step. Only the
    /// transcode-required path uses it today: the item page on the Jellyfin web
    /// app, without any token.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_url: Option<String>,
}

impl AppError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            diagnostics_id: diagnostics_id(),
            retry_after_sec: None,
            external_url: None,
        }
    }

    pub fn with_retry_after(mut self, seconds: u64) -> Self {
        self.retry_after_sec = Some(seconds);
        self
    }

    pub fn with_external_url(mut self, url: impl Into<String>) -> Self {
        self.external_url = Some(url.into());
        self
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, message)
    }

    pub fn validation(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Validation, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, message)
    }

    pub fn offer_url_rejected(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::OfferUrlRejected, message)
    }

    pub fn offer_unavailable(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::OfferUnavailable, message)
    }

    pub fn opener_error(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::OpenerError, message)
    }

    pub fn playback_rejected(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::PlaybackRejected, message)
    }

    pub fn media_playback_rejected(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::MediaPlaybackRejected, message)
    }

    pub fn media_playback_failed(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::MediaPlaybackFailed, message)
    }

    pub fn media_playback_proxy(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::MediaPlaybackProxy, message)
    }

    pub fn jellyfin_transcode_required(
        message: impl Into<String>,
        external_url: impl Into<String>,
    ) -> Self {
        Self::new(ErrorCode::JellyfinTranscodeRequired, message).with_external_url(external_url)
    }

    pub fn plex_transcode_required(
        message: impl Into<String>,
        external_url: impl Into<String>,
    ) -> Self {
        Self::new(ErrorCode::PlexTranscodeRequired, message).with_external_url(external_url)
    }

    pub fn plex_transcode_failed(
        message: impl Into<String>,
        external_url: impl Into<String>,
    ) -> Self {
        Self::new(ErrorCode::PlexTranscodeFailed, message).with_external_url(external_url)
    }

    pub fn media_server_unreachable(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::MediaServerUnreachable, message)
    }

    pub fn media_server_auth(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::MediaServerAuth, message)
    }

    pub fn media_server_invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::MediaServerInvalid, message)
    }

    pub fn media_server_denied(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::MediaServerDenied, message)
    }

    pub fn extension_timeout(seconds: u64) -> Self {
        Self::new(
            ErrorCode::ExtensionTimeout,
            format!("The extension did not finish within {seconds} seconds."),
        )
    }

    pub fn extension_oom() -> Self {
        Self::new(
            ErrorCode::ExtensionOutOfMemory,
            "The extension exceeded its 64 MB memory limit.",
        )
    }

    pub fn extension_denied(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::ExtensionDenied, message)
    }

    pub fn extension_invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::ExtensionInvalid, message)
    }

    pub fn extension_disabled() -> Self {
        Self::new(
            ErrorCode::ExtensionDisabled,
            "This extension is disabled. Enable it before running an operation.",
        )
    }

    pub fn extension_untrusted() -> Self {
        Self::new(
            ErrorCode::ExtensionUntrusted,
            "This package has an unsupported trust level. Only built-in and community packages can run.",
        )
    }

    pub fn extension_pending_expired() -> Self {
        Self::new(
            ErrorCode::ExtensionPendingExpired,
            "That package inspection has expired. Choose the .mqx file again.",
        )
    }

    pub fn extension_already_builtin() -> Self {
        Self::new(
            ErrorCode::ExtensionAlreadyBuiltin,
            "That id belongs to a built-in package. Built-in packages cannot be replaced or removed.",
        )
    }

    pub fn extension_package_invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::ExtensionPackageInvalid, message)
    }

    pub fn extension_consent_required() -> Self {
        Self::new(
            ErrorCode::ExtensionConsentRequired,
            "Install needs explicit consent on the permission sheet.",
        )
    }

    pub fn fork_no_source_list() -> Self {
        Self::new(
            ErrorCode::ForkNoSourceList,
            "That registry did not publish a Marquee source list. Import a pack JSON or .mqx instead.",
        )
    }

    pub fn native_unavailable() -> Self {
        Self::new(
            ErrorCode::NativeUnavailable,
            "The native player is not available in this build.",
        )
    }

    pub fn native_session_unknown() -> Self {
        Self::new(
            ErrorCode::NativeSessionUnknown,
            "That native playback session is no longer open. Open the title again.",
        )
    }

    pub fn native_load_failed(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NativeLoadFailed, message)
    }

    pub fn native_command_rejected(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NativeCommandRejected, message)
    }

    pub fn no_tmdb_key() -> Self {
        Self::new(
            ErrorCode::NoTmdbKey,
            "No TMDB key is configured. Add one in Settings to load live metadata.",
        )
    }

    pub fn tmdb_unauthorized() -> Self {
        Self::new(
            ErrorCode::Tmdb401,
            "TMDB rejected the key. Check the key in Settings.",
        )
    }

    pub fn tmdb_rate_limited(retry_after_sec: u64) -> Self {
        Self::new(
            ErrorCode::Tmdb429,
            "TMDB is rate limiting requests. Try again shortly.",
        )
        .with_retry_after(retry_after_sec)
    }

    pub fn keyring_unavailable() -> Self {
        Self::new(
            ErrorCode::KeyringUnavailable,
            "The secret store is unavailable. The key was not saved.",
        )
    }

    pub fn not_implemented() -> Self {
        Self::new(
            ErrorCode::NotImplemented,
            "That command is not implemented in the headless server yet.",
        )
    }

    pub fn unauthorized() -> Self {
        Self::new(
            ErrorCode::Unauthorized,
            "The front proxy proof or Remote-User subject is missing or invalid.",
        )
    }

    pub fn db_busy() -> Self {
        Self::new(
            ErrorCode::DbBusy,
            "The local database is busy. Try again in a moment.",
        )
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<rusqlite::Error> for AppError {
    fn from(error: rusqlite::Error) -> Self {
        use rusqlite::ErrorCode as SqliteCode;

        match &error {
            rusqlite::Error::SqliteFailure(inner, _) => match inner.code {
                SqliteCode::DatabaseBusy | SqliteCode::DatabaseLocked => Self::db_busy(),
                SqliteCode::DatabaseCorrupt | SqliteCode::NotADatabase => Self::new(
                    ErrorCode::DbCorrupt,
                    "The local database could not be read. Restart Marquee to attempt recovery.",
                ),
                _ => Self::new(ErrorCode::DbError, "The local database operation failed."),
            },
            _ => Self::new(ErrorCode::DbError, "The local database operation failed."),
        }
    }
}

impl From<serde_json::Error> for AppError {
    fn from(_: serde_json::Error) -> Self {
        Self::internal("A local response could not be decoded.")
    }
}

impl From<std::io::Error> for AppError {
    fn from(_: std::io::Error) -> Self {
        Self::internal("A local file operation failed.")
    }
}

pub type AppResult<T> = Result<T, AppError>;

fn diagnostics_id() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_millis())
        .unwrap_or_default();
    let seq = DIAGNOSTICS_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("mdiag_{millis:x}_{seq:04x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_envelope_serializes_camel_case() {
        let error = AppError::tmdb_rate_limited(42);
        let value = serde_json::to_value(error).expect("serializes");
        assert_eq!(value["code"], "TMDB_429");
        assert_eq!(value["retryAfterSec"], 42);
        assert!(value.get("retry_after_sec").is_none());
        assert!(value.get("externalUrl").is_none());
        assert!(value["diagnosticsId"]
            .as_str()
            .is_some_and(|id| id.starts_with("mdiag_")));
    }

    #[test]
    fn transcode_error_carries_a_safe_external_url() {
        let error = AppError::jellyfin_transcode_required(
            "This file needs transcoding.",
            "http://192.168.50.20:8096/web/#/details?id=movie-1",
        );
        let value = serde_json::to_value(error).expect("serializes");
        assert_eq!(value["code"], "JELLYFIN_TRANSCODE_REQUIRED");
        assert_eq!(
            value["externalUrl"],
            "http://192.168.50.20:8096/web/#/details?id=movie-1"
        );
    }

    #[test]
    fn diagnostics_ids_are_unique() {
        let first = AppError::internal("first");
        let second = AppError::internal("second");
        assert_ne!(first.diagnostics_id, second.diagnostics_id);
    }

    #[test]
    fn sqlite_busy_maps_to_db_busy() {
        let error = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            None,
        );
        assert_eq!(AppError::from(error).code, ErrorCode::DbBusy);
    }
}
