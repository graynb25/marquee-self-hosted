use rusqlite::{Connection, OptionalExtension};

use crate::db::now_secs;
use crate::error::{AppError, AppResult};
use crate::ext::manifest::Manifest;
use crate::storage_crypto;

pub const MAX_LOG_ROWS: i64 = 500;
const MAX_LOG_MESSAGE_BYTES: usize = 4000;

#[derive(Debug, Clone)]
pub struct ExtensionRow {
    pub id: String,
    pub name: String,
    pub version: String,
    pub api_version: String,
    pub manifest_json: String,
    pub code: Vec<u8>,
    pub code_sha256: String,
    pub trust: String,
    pub enabled: bool,
    pub storage_kb: u32,
    pub installed_at: i64,
    pub updated_at: i64,
    pub last_error: Option<String>,
    pub last_health_at: Option<i64>,
    pub last_health_ok: Option<bool>,
    pub last_health_message: Option<String>,
}

impl ExtensionRow {
    pub fn manifest(&self) -> AppResult<Manifest> {
        Manifest::from_json(&self.manifest_json)
    }

    pub fn code_text(&self) -> AppResult<String> {
        String::from_utf8(self.code.clone())
            .map_err(|_| AppError::extension_invalid("Stored extension code is not valid UTF-8."))
    }
}

#[derive(Debug, Clone)]
pub struct ExtensionLogRow {
    pub id: i64,
    pub level: String,
    pub message: String,
    pub created_at: i64,
}

pub fn install_builtin(
    conn: &Connection,
    tenant_id: i64,
    manifest: &Manifest,
    code: &str,
    code_sha256: &str,
) -> AppResult<()> {
    let now = now_secs();
    conn.execute(
        "INSERT INTO extensions
           (tenant_id, id, name, version, api_version, kind, manifest_json, code,
            code_sha256, trust, enabled, storage_kb, installed_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 'provider', ?6, ?7, ?8, 'builtin', 1, ?9, ?10, ?10)
         ON CONFLICT(tenant_id, id) DO UPDATE SET
           name = excluded.name,
           version = excluded.version,
           api_version = excluded.api_version,
           manifest_json = excluded.manifest_json,
           code = excluded.code,
           code_sha256 = excluded.code_sha256,
           trust = 'builtin',
           storage_kb = excluded.storage_kb,
           updated_at = excluded.updated_at,
           last_error = NULL",
        rusqlite::params![
            tenant_id,
            manifest.id,
            manifest.name,
            manifest.version,
            manifest.api_version,
            manifest.to_json()?,
            code.as_bytes(),
            code_sha256,
            manifest.permissions.storage_kb,
            now
        ],
    )?;
    Ok(())
}

pub fn list(conn: &Connection, tenant_id: i64) -> AppResult<Vec<ExtensionRow>> {
    let mut statement = conn.prepare(
        "SELECT id, name, version, api_version, manifest_json, code, code_sha256,
                trust, enabled, storage_kb, installed_at, updated_at, last_error,
                last_health_at, last_health_ok, last_health_message
         FROM extensions
         WHERE tenant_id = ?1
         ORDER BY trust = 'builtin' DESC, name COLLATE NOCASE ASC",
    )?;
    let rows = statement.query_map([tenant_id], map_row)?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

pub fn get(conn: &Connection, tenant_id: i64, id: &str) -> AppResult<Option<ExtensionRow>> {
    let row = conn
        .query_row(
            "SELECT id, name, version, api_version, manifest_json, code, code_sha256,
                    trust, enabled, storage_kb, installed_at, updated_at, last_error,
                    last_health_at, last_health_ok, last_health_message
             FROM extensions WHERE tenant_id = ?1 AND id = ?2",
            rusqlite::params![tenant_id, id],
            map_row,
        )
        .optional()?;
    Ok(row)
}

pub(crate) fn map_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ExtensionRow> {
    Ok(ExtensionRow {
        id: row.get(0)?,
        name: row.get(1)?,
        version: row.get(2)?,
        api_version: row.get(3)?,
        manifest_json: row.get(4)?,
        code: row.get(5)?,
        code_sha256: row.get(6)?,
        trust: row.get(7)?,
        enabled: row.get::<_, i64>(8)? != 0,
        storage_kb: row.get(9)?,
        installed_at: row.get(10)?,
        updated_at: row.get(11)?,
        last_error: row.get(12)?,
        last_health_at: row.get(13)?,
        last_health_ok: row.get::<_, Option<i64>>(14)?.map(|value| value != 0),
        last_health_message: row.get(15)?,
    })
}

pub fn set_enabled(conn: &Connection, tenant_id: i64, id: &str, enabled: bool) -> AppResult<()> {
    conn.execute(
        "UPDATE extensions SET enabled = ?3, updated_at = ?4
         WHERE tenant_id = ?1 AND id = ?2",
        rusqlite::params![tenant_id, id, i64::from(enabled), now_secs()],
    )?;
    Ok(())
}

/// Store a sideloaded package. A same-id community update keeps its storage,
/// logs and enabled flag; only the code, manifest and quotas change. A built-in
/// row is never overwritten.
pub fn install_community(
    conn: &Connection,
    tenant_id: i64,
    manifest: &Manifest,
    code: &str,
    code_sha256: &str,
) -> AppResult<ExtensionRow> {
    if let Some(existing) = get(conn, tenant_id, &manifest.id)? {
        if existing.trust == "builtin" {
            return Err(AppError::extension_already_builtin());
        }
        if existing.trust != "community" {
            return Err(AppError::extension_untrusted());
        }
    }
    let now = now_secs();
    conn.execute(
        "INSERT INTO extensions
           (tenant_id, id, name, version, api_version, kind, manifest_json, code,
            code_sha256, trust, enabled, storage_kb, installed_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 'provider', ?6, ?7, ?8, 'community', 1, ?9, ?10, ?10)
         ON CONFLICT(tenant_id, id) DO UPDATE SET
           name = excluded.name,
           version = excluded.version,
           api_version = excluded.api_version,
           manifest_json = excluded.manifest_json,
           code = excluded.code,
           code_sha256 = excluded.code_sha256,
           trust = 'community',
           storage_kb = excluded.storage_kb,
           updated_at = excluded.updated_at,
           last_error = NULL,
           last_health_at = NULL,
           last_health_ok = NULL,
           last_health_message = NULL",
        rusqlite::params![
            tenant_id,
            manifest.id,
            manifest.name,
            manifest.version,
            manifest.api_version,
            manifest.to_json()?,
            code.as_bytes(),
            code_sha256,
            manifest.permissions.storage_kb,
            now
        ],
    )?;
    get(conn, tenant_id, &manifest.id)?.ok_or_else(|| {
        AppError::internal("The installed extension could not be read back from the local store.")
    })
}

/// Delete a community package. Storage and logs cascade through their foreign
/// keys. The built-in row is protected.
pub fn remove_community(conn: &Connection, tenant_id: i64, id: &str) -> AppResult<()> {
    let row = get(conn, tenant_id, id)?
        .ok_or_else(|| AppError::not_found("That extension is not installed."))?;
    if row.trust == "builtin" {
        return Err(AppError::extension_already_builtin());
    }
    conn.execute(
        "DELETE FROM extensions WHERE tenant_id = ?1 AND id = ?2",
        rusqlite::params![tenant_id, id],
    )?;
    Ok(())
}

/// Copy community rows from the source tenant into other tenants, so a package
/// the install owner added is usable by everyone. The code and manifest come
/// from the source row in the same statement. A new copy starts disabled. An
/// existing copy keeps its enabled flag, storage and logs, and changes only
/// when the code or manifest differs. Built-in rows and the maintenance tenant
/// are never written. `extension_id` and `target_tenant_id` narrow the copy to
/// one package or one tenant; `None` means all of them.
pub fn share_community(
    conn: &Connection,
    source_tenant_id: i64,
    extension_id: Option<&str>,
    target_tenant_id: Option<i64>,
) -> AppResult<usize> {
    let changed = conn.execute(
        "INSERT INTO extensions
           (tenant_id, id, name, version, api_version, kind, manifest_json, code,
            code_sha256, trust, enabled, storage_kb, installed_at, updated_at)
         SELECT t.id, src.id, src.name, src.version, src.api_version, src.kind,
                src.manifest_json, src.code, src.code_sha256, 'community', 0,
                src.storage_kb, ?4, ?4
         FROM extensions src
         JOIN tenants t ON t.id <> src.tenant_id AND t.id <> ?5
         WHERE src.tenant_id = ?1
           AND src.trust = 'community'
           AND (?2 IS NULL OR src.id = ?2)
           AND (?3 IS NULL OR t.id = ?3)
         ON CONFLICT(tenant_id, id) DO UPDATE SET
           name = excluded.name,
           version = excluded.version,
           api_version = excluded.api_version,
           manifest_json = excluded.manifest_json,
           code = excluded.code,
           code_sha256 = excluded.code_sha256,
           storage_kb = excluded.storage_kb,
           updated_at = excluded.updated_at,
           last_error = NULL,
           last_health_at = NULL,
           last_health_ok = NULL,
           last_health_message = NULL
         WHERE extensions.trust = 'community'
           AND (extensions.code IS NOT excluded.code
                OR extensions.code_sha256 IS NOT excluded.code_sha256
                OR extensions.manifest_json IS NOT excluded.manifest_json)",
        rusqlite::params![
            source_tenant_id,
            extension_id,
            target_tenant_id,
            now_secs(),
            crate::db::scoped::MAINTENANCE_TENANT_ID
        ],
    )?;
    Ok(changed)
}

/// Delete one community package from every tenant except the source tenant
/// and the maintenance tenant. Storage and logs cascade per tenant. Built-in
/// rows are never touched.
pub fn unshare_community(
    conn: &Connection,
    source_tenant_id: i64,
    extension_id: &str,
) -> AppResult<usize> {
    let removed = conn.execute(
        "DELETE FROM extensions
         WHERE id = ?1 AND trust = 'community' AND tenant_id <> ?2 AND tenant_id <> ?3",
        rusqlite::params![
            extension_id,
            source_tenant_id,
            crate::db::scoped::MAINTENANCE_TENANT_ID
        ],
    )?;
    Ok(removed)
}

pub fn set_last_error(
    conn: &Connection,
    tenant_id: i64,
    id: &str,
    message: Option<&str>,
) -> AppResult<()> {
    conn.execute(
        "UPDATE extensions SET last_error = ?3 WHERE tenant_id = ?1 AND id = ?2",
        rusqlite::params![tenant_id, id, message],
    )?;
    Ok(())
}

pub fn record_health(
    conn: &Connection,
    tenant_id: i64,
    id: &str,
    ok: bool,
    message: &str,
) -> AppResult<()> {
    conn.execute(
        "UPDATE extensions
         SET last_health_at = ?3, last_health_ok = ?4, last_health_message = ?5,
             last_error = CASE WHEN ?4 = 0 THEN ?5 ELSE NULL END
         WHERE tenant_id = ?1 AND id = ?2",
        rusqlite::params![tenant_id, id, now_secs(), i64::from(ok), message],
    )?;
    Ok(())
}

pub fn storage_get(
    conn: &Connection,
    tenant_id: i64,
    extension_id: &str,
    key: &str,
) -> AppResult<Option<String>> {
    validate_storage_key(key)?;
    let stored = conn
        .query_row(
            "SELECT value FROM extension_storage
             WHERE tenant_id = ?1 AND extension_id = ?2 AND key = ?3",
            rusqlite::params![tenant_id, extension_id, key],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .optional()?;
    let Some(stored) = stored else {
        return Ok(None);
    };
    let raw = String::from_utf8(stored)
        .map_err(|_| AppError::extension_invalid("Extension storage is not valid UTF-8."))?;
    if !storage_crypto::is_encrypted(&raw) {
        return Err(AppError::extension_invalid(
            "Extension storage is not encrypted.",
        ));
    }
    storage_crypto::decrypt(&raw)
        .map(Some)
        .map_err(|_| AppError::extension_invalid("Extension storage could not be decrypted."))
}

pub fn storage_set(
    conn: &Connection,
    tenant_id: i64,
    extension_id: &str,
    key: &str,
    value: &str,
    limit_kb: u32,
) -> AppResult<()> {
    validate_storage_key(key)?;
    if value.len() > limit_kb as usize * 1024 {
        return Err(AppError::extension_denied(
            "Extension storage limit reached.",
        ));
    }
    let used: i64 = conn.query_row(
        "SELECT COALESCE(SUM(value_bytes), 0) FROM extension_storage
         WHERE tenant_id = ?1 AND extension_id = ?2 AND key <> ?3",
        rusqlite::params![tenant_id, extension_id, key],
        |row| row.get(0),
    )?;
    let limit = limit_kb as i64 * 1024;
    if used + value.len() as i64 > limit {
        return Err(AppError::extension_denied(
            "Extension storage limit reached.",
        ));
    }
    let encrypted = storage_crypto::encrypt(value)
        .map_err(|_| AppError::extension_invalid("Extension storage could not be encrypted."))?;
    conn.execute(
        "INSERT INTO extension_storage
           (tenant_id, extension_id, key, value, value_bytes, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(tenant_id, extension_id, key) DO UPDATE SET
           value = excluded.value,
           value_bytes = excluded.value_bytes,
           updated_at = excluded.updated_at",
        rusqlite::params![
            tenant_id,
            extension_id,
            key,
            encrypted.as_bytes(),
            value.len() as i64,
            now_secs()
        ],
    )?;
    Ok(())
}

pub fn storage_remove(
    conn: &Connection,
    tenant_id: i64,
    extension_id: &str,
    key: &str,
) -> AppResult<()> {
    validate_storage_key(key)?;
    conn.execute(
        "DELETE FROM extension_storage WHERE tenant_id = ?1 AND extension_id = ?2 AND key = ?3",
        rusqlite::params![tenant_id, extension_id, key],
    )?;
    Ok(())
}

fn validate_storage_key(key: &str) -> AppResult<()> {
    if key.is_empty() || key.len() > 128 {
        return Err(AppError::extension_invalid(
            "Extension storage keys must be 1 to 128 characters.",
        ));
    }
    if key.chars().any(|c| c.is_control()) {
        return Err(AppError::extension_invalid(
            "Extension storage keys cannot contain control characters.",
        ));
    }
    Ok(())
}

pub fn insert_log(
    conn: &Connection,
    tenant_id: i64,
    extension_id: &str,
    level: &str,
    message: &str,
) -> AppResult<()> {
    let level = match level {
        "warn" | "error" => level,
        _ => "info",
    };
    let message = sanitize_log_message(message);
    conn.execute(
        "INSERT INTO extension_logs (tenant_id, extension_id, level, message, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![tenant_id, extension_id, level, message, now_secs()],
    )?;
    conn.execute(
        "DELETE FROM extension_logs
         WHERE tenant_id = ?1 AND extension_id = ?2
           AND id NOT IN (
             SELECT id FROM extension_logs
             WHERE tenant_id = ?1 AND extension_id = ?2
             ORDER BY id DESC
             LIMIT ?3
           )",
        rusqlite::params![tenant_id, extension_id, MAX_LOG_ROWS],
    )?;
    Ok(())
}

pub fn list_logs(
    conn: &Connection,
    tenant_id: i64,
    extension_id: &str,
    limit: u32,
) -> AppResult<Vec<ExtensionLogRow>> {
    let limit = limit.clamp(1, 200) as i64;
    let mut statement = conn.prepare(
        "SELECT id, level, message, created_at
         FROM extension_logs
         WHERE tenant_id = ?1 AND extension_id = ?2
         ORDER BY id DESC
         LIMIT ?3",
    )?;
    let rows = statement.query_map(rusqlite::params![tenant_id, extension_id, limit], |row| {
        Ok(ExtensionLogRow {
            id: row.get(0)?,
            level: row.get(1)?,
            message: row.get(2)?,
            created_at: row.get(3)?,
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

pub fn sanitize_log_message(message: &str) -> String {
    let mut cleaned: String = message
        .chars()
        .map(|c| {
            if c.is_control() && c != '\n' && c != '\t' {
                ' '
            } else {
                c
            }
        })
        .collect();
    let lower = cleaned.to_ascii_lowercase();
    for marker in [
        "authorization:",
        "authorization=",
        "bearer ",
        "token=",
        "api_key=",
        "apikey=",
        "access_token=",
        "refresh_token=",
    ] {
        if let Some(start) = lower.find(marker) {
            let value_start = start + marker.len();
            let rest = &cleaned[value_start..];
            let end = rest
                .find([' ', '\n', '\t', '&', ','])
                .map(|offset| value_start + offset)
                .unwrap_or(cleaned.len());
            if end > value_start {
                cleaned.replace_range(value_start..end, "[redacted]");
            }
        }
    }
    if cleaned.len() > MAX_LOG_MESSAGE_BYTES {
        let mut end = MAX_LOG_MESSAGE_BYTES;
        while end > 0 && !cleaned.is_char_boundary(end) {
            end -= 1;
        }
        cleaned.truncate(end);
    }
    cleaned
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::scoped::MAINTENANCE_TENANT_ID;
    use crate::db::Db;
    use crate::ext::manifest::valid_manifest;

    fn installed() -> Db {
        let db = Db::open_in_memory().expect("db");
        let manifest = valid_manifest();
        let code = "globalThis.marquee = {};";
        db.with_conn(|conn| install_builtin(conn, MAINTENANCE_TENANT_ID, &manifest, code, "hash"))
            .expect("install");
        db
    }

    #[test]
    fn builtin_install_is_idempotent_and_enabled() {
        let db = installed();
        let row = db
            .with_conn(|conn| get(conn, MAINTENANCE_TENANT_ID, "app.marquee.test"))
            .expect("lookup")
            .expect("row");
        assert!(row.enabled);
        assert_eq!(row.trust, "builtin");
        assert_eq!(row.storage_kb, 128);

        db.with_conn(|conn| set_enabled(conn, MAINTENANCE_TENANT_ID, "app.marquee.test", false))
            .expect("disable");
        let manifest = valid_manifest();
        db.with_conn(|conn| {
            install_builtin(
                conn,
                MAINTENANCE_TENANT_ID,
                &manifest,
                "globalThis.marquee = {};",
                "hash2",
            )
        })
        .expect("reinstall");
        let row = db
            .with_conn(|conn| get(conn, MAINTENANCE_TENANT_ID, "app.marquee.test"))
            .expect("lookup")
            .expect("row");
        assert!(
            !row.enabled,
            "a built-in update must keep the user's enabled flag"
        );
        assert_eq!(row.code_sha256, "hash2");
    }

    #[test]
    fn storage_round_trips_encrypted_at_rest() {
        let db = installed();
        db.with_conn(|conn| {
            storage_set(
                conn,
                MAINTENANCE_TENANT_ID,
                "app.marquee.test",
                "cursor",
                "abc",
                128,
            )
        })
        .expect("set");
        let stored: Vec<u8> = db
            .with_conn(|conn| {
                Ok(conn
                    .query_row(
                        "SELECT value FROM extension_storage WHERE extension_id = ?1",
                        ["app.marquee.test"],
                        |row| row.get::<_, Vec<u8>>(0),
                    )
                    .expect("row"))
            })
            .expect("query");
        let raw = String::from_utf8(stored).expect("utf8");
        assert!(raw.starts_with(storage_crypto::PREFIX));
        assert!(!raw.contains("abc"));
        let value = db
            .with_conn(|conn| {
                storage_get(conn, MAINTENANCE_TENANT_ID, "app.marquee.test", "cursor")
            })
            .expect("get");
        assert_eq!(value.as_deref(), Some("abc"));

        db.with_conn(|conn| {
            storage_remove(conn, MAINTENANCE_TENANT_ID, "app.marquee.test", "cursor")
        })
        .expect("remove");
        let value = db
            .with_conn(|conn| {
                storage_get(conn, MAINTENANCE_TENANT_ID, "app.marquee.test", "cursor")
            })
            .expect("get");
        assert!(value.is_none());
    }

    #[test]
    fn storage_quota_is_enforced() {
        let db = installed();
        let error = db
            .with_conn(|conn| {
                storage_set(
                    conn,
                    MAINTENANCE_TENANT_ID,
                    "app.marquee.test",
                    "big",
                    &"x".repeat(129 * 1024),
                    128,
                )
            })
            .expect_err("over quota");
        assert_eq!(error.code.as_str(), "EXT_DENIED");
    }

    #[test]
    fn log_messages_are_redacted_and_capped() {
        let db = installed();
        db.with_conn(|conn| {
            insert_log(
                conn,
                MAINTENANCE_TENANT_ID,
                "app.marquee.test",
                "info",
                "fetched token=secret123 and Authorization: Bearer abc",
            )
        })
        .expect("log");
        let logs = db
            .with_conn(|conn| list_logs(conn, MAINTENANCE_TENANT_ID, "app.marquee.test", 10))
            .expect("logs");
        assert_eq!(logs.len(), 1);
        assert!(!logs[0].message.contains("secret123"));
        assert!(!logs[0].message.contains("Bearer abc"));
        assert!(logs[0].message.contains("[redacted]"));
    }

    #[test]
    fn empty_storage_values_are_encrypted_markers() {
        let db = installed();
        db.with_conn(|conn| {
            storage_set(
                conn,
                MAINTENANCE_TENANT_ID,
                "app.marquee.test",
                "empty",
                "",
                128,
            )
        })
        .expect("set");
        let value = db
            .with_conn(|conn| storage_get(conn, MAINTENANCE_TENANT_ID, "app.marquee.test", "empty"))
            .expect("get");
        assert_eq!(value.as_deref(), Some(""));
    }
}
