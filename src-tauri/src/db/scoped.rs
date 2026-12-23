// The one scoped data access module for the web surface.
//
// Every statement here that touches a user-owned row binds the resolved scope
// in the same statement as the read or write. The scope comes only from the
// verified Remote-User subject, resolved against the users and tenant_members
// tables. It is never taken from a header, a query string or a request body.
//
// The copied desktop core modules (db::library, db::media, db::extensions,
// db::stremio) are the named maintenance bypass. They are not reachable from
// the web server and they operate in the reserved maintenance scope (user 1,
// tenant 1), which no request subject can resolve to.

use std::collections::{HashMap, HashSet};

use rusqlite::types::Value;
use rusqlite::{params_from_iter, Connection, OptionalExtension, TransactionBehavior};

use crate::db::catalog::{escape_like, load_summaries_with_user_state, resolve_title_id};
use crate::db::extensions::{map_row, ExtensionRow};
use crate::db::media::{MediaContinueRecord, MediaPlaybackRecord, MediaServerRecord};
use crate::db::now_secs;
use crate::db::settings::AppSettings;
use crate::domain::{
    completion_threshold, episode_boundary_id, is_complete, media_item_boundary_id,
    parse_episode_boundary_id, percent, valid_library_status, ContinueEntryDto, ContinueListInput,
    HistoryClearResult, HistoryEntryDto, HistoryListInput, LibraryEntryDto, LibraryListInput,
    LibraryUpsertInput, MediaItemDto, NextUpDto, ProgressSetInput, ProgressSummary,
    SeasonDetailDto, TitleDetail, TitleSummary,
};
use crate::error::{AppError, AppResult};

pub const MAINTENANCE_USER_ID: i64 = 1;
pub const MAINTENANCE_TENANT_ID: i64 = 1;
pub const MAINTENANCE_SUBJECT: &str = "maintenance:local";
pub const SETTINGS_KEY: &str = "app";
const MAX_SUBJECT_LEN: usize = 256;

/// The resolved identity for one request: the user row and the tenant row.
///
/// The scope is created only by [`resolve_or_claim`] from a verified subject.
/// Handlers receive it, never raw headers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scope {
    pub user_id: i64,
    pub tenant_id: i64,
}

impl Scope {
    /// The reserved scope for maintenance code and pre-identity rows.
    ///
    /// It is not a tenant for any person: the maintenance user has no tenant
    /// membership, so [`resolve_or_claim`] can never return this scope.
    pub fn maintenance() -> Self {
        Self {
            user_id: MAINTENANCE_USER_ID,
            tenant_id: MAINTENANCE_TENANT_ID,
        }
    }
}

fn validate_subject(subject: &str) -> AppResult<&str> {
    let subject = subject.trim();
    if subject.is_empty()
        || subject.len() > MAX_SUBJECT_LEN
        || subject.chars().any(|character| character.is_control())
    {
        return Err(AppError::unauthorized());
    }
    if subject == MAINTENANCE_SUBJECT {
        return Err(AppError::unauthorized());
    }
    Ok(subject)
}

fn find_scope(conn: &Connection, subject: &str) -> AppResult<Option<Scope>> {
    let mut statement = conn.prepare(
        "SELECT u.id, tm.tenant_id
         FROM users u
         JOIN tenant_members tm ON tm.user_id = u.id
         WHERE u.subject = ?1
         ORDER BY tm.tenant_id ASC
         LIMIT 2",
    )?;
    let rows = statement
        .query_map([subject], |row| {
            Ok(Scope {
                user_id: row.get(0)?,
                tenant_id: row.get(1)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    match rows.len() {
        0 => Ok(None),
        1 => Ok(Some(rows[0])),
        _ => Err(AppError::internal(
            "A subject resolved to more than one tenant. One request must resolve to exactly one.",
        )),
    }
}

/// Resolve a verified subject to exactly one user row and tenant.
pub fn resolve(conn: &Connection, subject: &str) -> AppResult<Option<Scope>> {
    let subject = validate_subject(subject)?;
    find_scope(conn, subject)
}

/// Resolve a verified subject, claiming the install as owner on the first
/// subject when no owner exists, and joining as a member afterwards.
///
/// The claim runs in one immediate transaction, so two requests cannot both
/// create an owner. A request without a subject is rejected before any write.
pub fn resolve_or_claim(conn: &mut Connection, subject: &str) -> AppResult<Scope> {
    let subject = validate_subject(subject)?.to_string();
    let transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(scope) = find_scope(&transaction, &subject)? {
        transaction.commit()?;
        return Ok(scope);
    }
    let owner_exists: bool = transaction.query_row(
        "SELECT EXISTS (SELECT 1 FROM users WHERE role = 'owner')",
        [],
        |row| row.get(0),
    )?;
    let scope = if owner_exists {
        join_member(&transaction, &subject)?
    } else {
        claim_owner(&transaction, &subject)?
    };
    transaction.commit()?;
    Ok(scope)
}

fn claim_owner(conn: &Connection, subject: &str) -> AppResult<Scope> {
    let now = now_secs();
    conn.execute(
        "INSERT INTO users (subject, role, created_at, updated_at)
         VALUES (?1, 'owner', ?2, ?2)",
        rusqlite::params![subject, now],
    )?;
    let user_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO tenants (name, created_at, updated_at) VALUES ('Personal', ?1, ?1)",
        [now],
    )?;
    let tenant_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO tenant_members (tenant_id, user_id, created_at) VALUES (?1, ?2, ?3)",
        rusqlite::params![tenant_id, user_id, now],
    )?;
    adopt_maintenance_rows(conn, user_id, tenant_id)?;
    crate::ext::builtin::install_for_tenant(conn, tenant_id)?;
    Ok(Scope { user_id, tenant_id })
}

fn join_member(conn: &Connection, subject: &str) -> AppResult<Scope> {
    let now = now_secs();
    conn.execute(
        "INSERT INTO users (subject, role, created_at, updated_at)
         VALUES (?1, 'member', ?2, ?2)",
        rusqlite::params![subject, now],
    )?;
    let user_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO tenants (name, created_at, updated_at) VALUES ('Personal', ?1, ?1)",
        [now],
    )?;
    let tenant_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO tenant_members (tenant_id, user_id, created_at) VALUES (?1, ?2, ?3)",
        rusqlite::params![tenant_id, user_id, now],
    )?;
    crate::ext::builtin::install_for_tenant(conn, tenant_id)?;
    share_owner_packs(conn, Some(tenant_id))?;
    Ok(Scope { user_id, tenant_id })
}

/// Move pre-identity rows into the first owner's scope. The reserved
/// maintenance rows stay in place for the maintenance code that keeps using
/// them, but the copied data becomes visible to the person who claimed it.
///
/// Extensions and their storage are not adopted: a package id is now owned per
/// tenant, the owner already gets a seeded built-in row on claim, and moving
/// the maintenance rows could collide with it under (tenant_id, id).
fn adopt_maintenance_rows(conn: &Connection, user_id: i64, tenant_id: i64) -> AppResult<()> {
    conn.execute(
        "UPDATE settings SET user_id = ?1 WHERE user_id = ?2",
        rusqlite::params![user_id, MAINTENANCE_USER_ID],
    )?;
    for table in [
        "library",
        "playback_state",
        "history",
        "media_servers",
        "media_playback",
        "stremio_addons",
    ] {
        // Table names are the fixed list above, never caller input.
        conn.execute(
            &format!("UPDATE {table} SET tenant_id = ?1 WHERE tenant_id = ?2"),
            rusqlite::params![tenant_id, MAINTENANCE_TENANT_ID],
        )?;
    }
    Ok(())
}

/// Local console only: change an owner or a role. No web route reaches this.
///
/// At most one owner exists. Giving someone the owner role transfers it from
/// the current owner. Removing the last owner is refused so the claim window
/// cannot reopen.
pub fn console_set_role(conn: &mut Connection, subject: &str, role: &str) -> AppResult<Scope> {
    let subject = validate_subject(subject)?.to_string();
    let role = match role {
        "owner" | "member" => role.to_string(),
        _ => return Err(AppError::validation("The role must be owner or member.")),
    };
    let transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let user_id: Option<i64> = transaction
        .query_row(
            "SELECT id FROM users WHERE subject = ?1",
            [&subject],
            |row| row.get(0),
        )
        .optional()?;
    let Some(user_id) = user_id else {
        return Err(AppError::not_found("No user has that subject."));
    };
    let scope = find_scope(&transaction, &subject)?
        .ok_or_else(|| AppError::not_found("That user has no tenant."))?;
    let is_owner: bool = transaction.query_row(
        "SELECT role = 'owner' FROM users WHERE id = ?1",
        [user_id],
        |row| row.get(0),
    )?;
    let now = now_secs();
    if role == "member" {
        if is_owner {
            return Err(AppError::validation(
                "The install must keep an owner. Give another user the owner role first.",
            ));
        }
    } else {
        transaction.execute(
            "UPDATE users SET role = 'member', updated_at = ?1
             WHERE role = 'owner' AND id <> ?2",
            rusqlite::params![now, user_id],
        )?;
    }
    transaction.execute(
        "UPDATE users SET role = ?2, updated_at = ?1 WHERE id = ?3",
        rusqlite::params![now, role, user_id],
    )?;
    transaction.commit()?;
    Ok(scope)
}

// ---------------------------------------------------------------------------
// Scoped reads and writes. Every statement binds the scope itself.
// ---------------------------------------------------------------------------

pub fn settings_get(conn: &Connection, scope: Scope) -> AppResult<AppSettings> {
    let raw = conn
        .query_row(
            "SELECT value_json FROM settings WHERE user_id = ?1 AND key = ?2",
            rusqlite::params![scope.user_id, SETTINGS_KEY],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    match raw {
        Some(value) => match serde_json::from_str(&value) {
            Ok(settings) => Ok(settings),
            Err(error) => {
                tracing::warn!(%error, "settings row is not valid JSON; using defaults");
                Ok(AppSettings::default())
            }
        },
        None => Ok(AppSettings::default()),
    }
}

pub fn settings_save(conn: &Connection, scope: Scope, settings: &AppSettings) -> AppResult<()> {
    let value = serde_json::to_string(settings)?;
    conn.execute(
        "INSERT INTO settings (user_id, key, value_json, updated_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(user_id, key) DO UPDATE SET
           value_json = excluded.value_json,
           updated_at = excluded.updated_at",
        rusqlite::params![scope.user_id, SETTINGS_KEY, value, now_secs()],
    )?;
    Ok(())
}

fn load_library_entry(
    conn: &Connection,
    scope: Scope,
    title_id: i64,
) -> AppResult<Option<LibraryEntryDto>> {
    conn.query_row(
        "SELECT status, rating, favorite, notes, added_at, updated_at, last_activity_at
         FROM library WHERE tenant_id = ?1 AND title_id = ?2",
        rusqlite::params![scope.tenant_id, title_id],
        |row| {
            Ok(LibraryEntryDto {
                title_id: format!("title:{title_id}"),
                status: row.get(0)?,
                rating: row.get(1)?,
                favorite: row.get::<_, i64>(2)? == 1,
                notes: row.get(3)?,
                added_at: row.get(4)?,
                updated_at: row.get(5)?,
                last_activity_at: row.get(6)?,
                title: None,
                progress: None,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

fn load_progress_map(
    conn: &Connection,
    scope: Scope,
    ids: &[i64],
) -> AppResult<HashMap<i64, ProgressSummary>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = vec!["?"; ids.len()].join(", ");
    let sql = format!(
        "SELECT title_id, episode_id, season_number, episode_number, position_sec,
                duration_sec, updated_at
         FROM (
           SELECT ps.title_id, ps.episode_id, e.season_number, e.episode_number,
                  ps.position_sec, ps.duration_sec, ps.updated_at,
                  ROW_NUMBER() OVER (PARTITION BY ps.title_id ORDER BY ps.updated_at DESC) AS rn
           FROM playback_state ps
           LEFT JOIN episodes e ON e.id = ps.episode_id
           WHERE ps.tenant_id = ? AND ps.title_id IN ({placeholders})
         )
         WHERE rn = 1"
    );
    let mut values: Vec<Value> = Vec::with_capacity(ids.len() + 1);
    values.push(Value::Integer(scope.tenant_id));
    values.extend(ids.iter().copied().map(Value::Integer));
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map(params_from_iter(values.iter()), |row| {
        let episode_id: i64 = row.get(1)?;
        Ok((
            row.get::<_, i64>(0)?,
            ProgressSummary {
                episode_id: (episode_id > 0).then(|| episode_boundary_id(episode_id)),
                season: row.get(2)?,
                episode: row.get(3)?,
                position_sec: row.get(4)?,
                duration_sec: row.get(5)?,
                percent: percent(row.get(4)?, row.get(5)?),
                updated_at: row.get(6)?,
            },
        ))
    })?;
    Ok(rows.collect::<Result<HashMap<_, _>, _>>()?)
}

pub fn library_list(
    conn: &Connection,
    scope: Scope,
    settings: &AppSettings,
    input: LibraryListInput,
) -> AppResult<Vec<LibraryEntryDto>> {
    let limit = input.limit.unwrap_or(100).clamp(1, 200) as i64;
    let mut sql = String::from(
        "SELECT l.title_id FROM library l JOIN titles t ON t.id = l.title_id
         WHERE l.tenant_id = ?",
    );
    let mut values: Vec<Value> = vec![Value::Integer(scope.tenant_id)];

    if let Some(status) = input.status.filter(|status| !status.trim().is_empty()) {
        if !valid_library_status(&status) {
            return Err(AppError::validation("Unknown library status."));
        }
        sql.push_str(" AND l.status = ?");
        values.push(Value::Text(status));
    }

    if let Some(query) = input.query.filter(|query| !query.trim().is_empty()) {
        let pattern = format!("%{}%", escape_like(&query.trim().to_lowercase()));
        sql.push_str(" AND (t.sort_title LIKE ? ESCAPE '\\' OR lower(t.title) LIKE ? ESCAPE '\\')");
        values.push(Value::Text(pattern.clone()));
        values.push(Value::Text(pattern));
    }

    sql.push_str(" ORDER BY l.updated_at DESC, l.title_id ASC LIMIT ?");
    values.push(Value::Integer(limit));

    let mut statement = conn.prepare(&sql)?;
    let ids = statement
        .query_map(params_from_iter(values.iter()), |row| row.get(0))?
        .collect::<Result<Vec<i64>, _>>()?;

    let summaries = title_summaries(conn, scope, &ids, &settings.region)?;
    let summary_map: HashMap<i64, TitleSummary> = ids.iter().copied().zip(summaries).collect();
    let progress = load_progress_map(conn, scope, &ids)?;

    let mut entries = Vec::new();
    for title_id in ids {
        let Some(mut entry) = load_library_entry(conn, scope, title_id)? else {
            continue;
        };
        let Some(summary) = summary_map.get(&title_id) else {
            continue;
        };
        entry.title_id = summary.id.clone();
        entry.title = Some(summary.clone());
        entry.progress = progress.get(&title_id).cloned();
        entries.push(entry);
    }

    Ok(entries)
}

fn extension_source_labels(conn: &Connection, scope: Scope) -> AppResult<HashMap<String, String>> {
    let mut statement = conn.prepare("SELECT id, name FROM extensions WHERE tenant_id = ?1")?;
    let rows = statement.query_map([scope.tenant_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut labels = HashMap::new();
    for row in rows {
        let (id, name) = row?;
        labels.insert(id, name);
    }
    Ok(labels)
}

fn extension_source_label(
    labels: &HashMap<String, String>,
    source: Option<&str>,
) -> Option<String> {
    source.and_then(|source| labels.get(source).cloned())
}

/// The columns an ExtensionInfo is built from. Stored code and manifest JSON
/// are read only to derive DTO fields (capabilities, legal kind, description,
/// embed resolver). ExtensionInfo has no field for either, and storage values
/// are never selected, so no raw value can reach the wire.
const EXTENSION_SAFE_COLUMNS: &str = "id, name, version, api_version, manifest_json, code, \
     code_sha256, trust, enabled, storage_kb, installed_at, updated_at, \
     last_error, last_health_at, last_health_ok, last_health_message";

/// The caller's tenant extensions, builtin rows first and then by name,
/// case-insensitive. Only the tenant id binds, never a request value.
pub fn extensions_list(conn: &Connection, scope: Scope) -> AppResult<Vec<ExtensionRow>> {
    let sql = format!(
        "SELECT {EXTENSION_SAFE_COLUMNS}
         FROM extensions
         WHERE tenant_id = ?1
         ORDER BY trust = 'builtin' DESC, name COLLATE NOCASE ASC"
    );
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map([scope.tenant_id], map_row)?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// One extension row for the caller's tenant, or none. A cross-tenant id
/// answers as absent, the same rule as every other scoped target.
pub fn extension_get(
    conn: &Connection,
    scope: Scope,
    extension_id: &str,
) -> AppResult<Option<ExtensionRow>> {
    let sql = format!(
        "SELECT {EXTENSION_SAFE_COLUMNS}
         FROM extensions
         WHERE tenant_id = ?1 AND id = ?2"
    );
    let row = conn
        .query_row(
            &sql,
            rusqlite::params![scope.tenant_id, extension_id],
            map_row,
        )
        .optional()?;
    Ok(row)
}

/// The caller's extension row or a not found error. Cross-tenant targets take
/// the same not found path as a missing package.
fn require_extension(
    conn: &Connection,
    scope: Scope,
    extension_id: &str,
) -> AppResult<ExtensionRow> {
    extension_get(conn, scope, extension_id)?
        .ok_or_else(|| AppError::not_found("That extension is not installed."))
}

/// Store a community package in the caller's tenant. Trust is assigned by the
/// server and a built-in id already owned by this tenant is refused by the
/// core installer. A same-id update keeps storage and the enabled flag.
pub fn extension_install_community(
    conn: &Connection,
    scope: Scope,
    manifest: &crate::ext::manifest::Manifest,
    code: &str,
    code_sha256: &str,
) -> AppResult<ExtensionRow> {
    crate::db::extensions::install_community(conn, scope.tenant_id, manifest, code, code_sha256)
}

/// Whether the caller's user row holds the owner role. The answer comes from
/// users.role for the resolved scope, never from a header or a request body.
pub fn user_is_owner(conn: &Connection, scope: Scope) -> AppResult<bool> {
    let owner: bool = conn.query_row(
        "SELECT role = 'owner' FROM users WHERE id = ?1",
        [scope.user_id],
        |row| row.get(0),
    )?;
    Ok(owner)
}

/// The tenant of the install owner, read from users.role and tenant_members.
/// None when no owner exists or the owner does not resolve to exactly one
/// tenant, so an ambiguous owner shares nothing.
pub fn owner_tenant_id(conn: &Connection) -> AppResult<Option<i64>> {
    let mut statement = conn.prepare(
        "SELECT tm.tenant_id
         FROM users u
         JOIN tenant_members tm ON tm.user_id = u.id
         WHERE u.role = 'owner'
         LIMIT 2",
    )?;
    let tenants = statement
        .query_map([], |row| row.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(match tenants.as_slice() {
        [tenant_id] if *tenant_id != MAINTENANCE_TENANT_ID => Some(*tenant_id),
        _ => None,
    })
}

/// Whether the caller is the install owner acting in the owner's tenant. Only
/// then may a change to a community package reach other tenants.
fn is_owner_tenant(conn: &Connection, scope: Scope) -> AppResult<bool> {
    if scope.tenant_id == MAINTENANCE_TENANT_ID || !user_is_owner(conn, scope)? {
        return Ok(false);
    }
    Ok(owner_tenant_id(conn)? == Some(scope.tenant_id))
}

/// Copy the owner's community packages into other tenants. Startup passes
/// `None` to backfill every tenant, and a member join passes the new tenant.
/// The source is always the owner's tenant, never a request value.
pub fn share_owner_packs(conn: &Connection, target_tenant_id: Option<i64>) -> AppResult<usize> {
    let Some(owner_tenant) = owner_tenant_id(conn)? else {
        return Ok(0);
    };
    crate::db::extensions::share_community(conn, owner_tenant, None, target_tenant_id)
}

/// The caller's community package ids that the owner's tenant also holds.
/// Empty for the owner. Only ids the caller already has are returned, so
/// nothing else about the owner's tenant is revealed.
pub fn owner_managed_ids(
    conn: &Connection,
    scope: Scope,
) -> AppResult<std::collections::HashSet<String>> {
    let Some(owner_tenant) = owner_tenant_id(conn)? else {
        return Ok(Default::default());
    };
    if owner_tenant == scope.tenant_id {
        return Ok(Default::default());
    }
    let mut statement = conn.prepare(
        "SELECT mine.id
         FROM extensions mine
         JOIN extensions owner ON owner.tenant_id = ?2 AND owner.id = mine.id
         WHERE mine.tenant_id = ?1
           AND mine.trust = 'community'
           AND owner.trust = 'community'",
    )?;
    let ids = statement
        .query_map(rusqlite::params![scope.tenant_id, owner_tenant], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<Result<_, _>>()?;
    Ok(ids)
}

/// After the owner installs or updates a community package, copy it to every
/// other tenant. A caller who is not the owner shares nothing.
pub fn extension_share_from_owner(
    conn: &Connection,
    scope: Scope,
    extension_id: &str,
) -> AppResult<usize> {
    if !is_owner_tenant(conn, scope)? {
        return Ok(0);
    }
    crate::db::extensions::share_community(conn, scope.tenant_id, Some(extension_id), None)
}

/// Toggle one extension in the caller's tenant and return the updated row.
pub fn extension_set_enabled(
    conn: &Connection,
    scope: Scope,
    extension_id: &str,
    enabled: bool,
) -> AppResult<ExtensionRow> {
    require_extension(conn, scope, extension_id)?;
    crate::db::extensions::set_enabled(conn, scope.tenant_id, extension_id, enabled)?;
    require_extension(conn, scope, extension_id)
}

/// Remove one community extension from the caller's tenant. The built-in row
/// is protected and a cross-tenant id answers as not found. When the owner
/// removes a package from the owner's tenant, every other tenant's copy goes
/// too, with its storage and logs. Run it inside a transaction so the tenants
/// change together.
pub fn extension_remove_community(
    conn: &Connection,
    scope: Scope,
    extension_id: &str,
) -> AppResult<()> {
    let shared = is_owner_tenant(conn, scope)?;
    crate::db::extensions::remove_community(conn, scope.tenant_id, extension_id)?;
    if shared {
        crate::db::extensions::unshare_community(conn, scope.tenant_id, extension_id)?;
    }
    Ok(())
}

pub fn extension_storage_get(
    conn: &Connection,
    scope: Scope,
    extension_id: &str,
    key: &str,
) -> AppResult<Option<String>> {
    require_extension(conn, scope, extension_id)?;
    crate::db::extensions::storage_get(conn, scope.tenant_id, extension_id, key)
}

pub fn extension_storage_set(
    conn: &Connection,
    scope: Scope,
    extension_id: &str,
    key: &str,
    value: &str,
    limit_kb: u32,
) -> AppResult<()> {
    require_extension(conn, scope, extension_id)?;
    crate::db::extensions::storage_set(conn, scope.tenant_id, extension_id, key, value, limit_kb)
}

pub fn extension_storage_remove(
    conn: &Connection,
    scope: Scope,
    extension_id: &str,
    key: &str,
) -> AppResult<()> {
    require_extension(conn, scope, extension_id)?;
    crate::db::extensions::storage_remove(conn, scope.tenant_id, extension_id, key)
}

pub fn extension_list_logs(
    conn: &Connection,
    scope: Scope,
    extension_id: &str,
    limit: u32,
) -> AppResult<Vec<crate::db::extensions::ExtensionLogRow>> {
    require_extension(conn, scope, extension_id)?;
    crate::db::extensions::list_logs(conn, scope.tenant_id, extension_id, limit)
}

pub fn extension_insert_log(
    conn: &Connection,
    scope: Scope,
    extension_id: &str,
    level: &str,
    message: &str,
) -> AppResult<()> {
    require_extension(conn, scope, extension_id)?;
    crate::db::extensions::insert_log(conn, scope.tenant_id, extension_id, level, message)
}

pub fn extension_set_last_error(
    conn: &Connection,
    scope: Scope,
    extension_id: &str,
    message: Option<&str>,
) -> AppResult<()> {
    require_extension(conn, scope, extension_id)?;
    crate::db::extensions::set_last_error(conn, scope.tenant_id, extension_id, message)
}

pub fn extension_record_health(
    conn: &Connection,
    scope: Scope,
    extension_id: &str,
    ok: bool,
    message: &str,
) -> AppResult<()> {
    require_extension(conn, scope, extension_id)?;
    crate::db::extensions::record_health(conn, scope.tenant_id, extension_id, ok, message)
}

/// Save extension playback progress for the caller's tenant. The copied
/// player path writes the maintenance tenant by default; this wrapper names
/// the resolved tenant on every playback, history and library row.
pub fn extension_progress_set(
    conn: &mut Connection,
    scope: Scope,
    write: crate::db::stremio::ProgressWrite<'_>,
) -> AppResult<ProgressSummary> {
    crate::db::stremio::stremio_progress_set_for_tenant(conn, scope.tenant_id, write)
}

// ---------------------------------------------------------------------------
// Stremio addons. Every statement binds the resolved tenant in the same
// statement as the read or write, so a cross-tenant addon id answers exactly
// like an unknown one. The manifest URL itself is never stored in these rows
// on the web surface: the row keeps a non-secret digest placeholder and the
// address lives in the encrypted secret store under the tenant scope.
// ---------------------------------------------------------------------------

pub fn stremio_addons_list(
    conn: &Connection,
    scope: Scope,
) -> AppResult<Vec<crate::db::stremio::StremioAddonRecord>> {
    crate::db::stremio::list_addons_for_tenant(conn, scope.tenant_id)
}

pub fn stremio_addon_get(
    conn: &Connection,
    scope: Scope,
    addon_id: &str,
) -> AppResult<Option<crate::db::stremio::StremioAddonRecord>> {
    crate::db::stremio::get_addon_for_tenant(conn, scope.tenant_id, addon_id)
}

pub fn stremio_addon_upsert(
    conn: &Connection,
    scope: Scope,
    addon: &crate::db::stremio::StremioAddonRecord,
) -> AppResult<()> {
    crate::db::stremio::upsert_addon_for_tenant(conn, scope.tenant_id, addon)
}

pub fn stremio_addon_set_enabled(
    conn: &Connection,
    scope: Scope,
    addon_id: &str,
    enabled: bool,
) -> AppResult<()> {
    crate::db::stremio::set_enabled_for_tenant(conn, scope.tenant_id, addon_id, enabled)
}

pub fn stremio_addon_remove(conn: &Connection, scope: Scope, addon_id: &str) -> AppResult<()> {
    crate::db::stremio::remove_addon_for_tenant(conn, scope.tenant_id, addon_id)
}

pub fn stremio_addon_insert_log(
    conn: &Connection,
    scope: Scope,
    addon_id: &str,
    level: &str,
    message: &str,
) -> AppResult<()> {
    crate::db::stremio::insert_log_for_tenant(conn, scope.tenant_id, addon_id, level, message)
}

pub fn continue_list(
    conn: &Connection,
    scope: Scope,
    settings: &AppSettings,
    input: ContinueListInput,
) -> AppResult<Vec<ContinueEntryDto>> {
    let include_completed = input.include_completed.unwrap_or(false);
    let limit = input.limit.unwrap_or(20).clamp(1, 20) as usize;
    let labels = extension_source_labels(conn, scope)?;

    let mut statement = conn.prepare(
        "SELECT ps.title_id, t.kind, l.status, ps.episode_id, ps.position_sec, ps.duration_sec,
                ps.completed, ps.origin, ps.updated_at, e.season_number, e.episode_number,
                (SELECT h.source_id FROM history h
                  WHERE h.tenant_id = ?1
                    AND h.title_id = ps.title_id AND h.episode_id = ps.episode_id
                    AND h.deleted_at IS NULL
                  ORDER BY h.watched_at DESC LIMIT 1) AS source_id
         FROM (
           SELECT title_id, episode_id, position_sec, duration_sec, completed, origin, updated_at,
                  ROW_NUMBER() OVER (
                    PARTITION BY title_id ORDER BY updated_at DESC, episode_id DESC
                  ) AS rn
           FROM playback_state
           WHERE tenant_id = ?1
         ) ps
         LEFT JOIN library l ON l.tenant_id = ?1 AND l.title_id = ps.title_id
         JOIN titles t ON t.id = ps.title_id
         LEFT JOIN episodes e ON e.id = ps.episode_id
         WHERE ps.rn = 1
         ORDER BY ps.updated_at DESC, ps.title_id ASC",
    )?;

    let rows = statement
        .query_map([scope.tenant_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)? == 1,
                row.get::<_, String>(7)?,
                row.get::<_, i64>(8)?,
                row.get::<_, Option<i64>>(9)?,
                row.get::<_, Option<i64>>(10)?,
                row.get::<_, Option<String>>(11)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let title_ids = rows.iter().map(|row| row.0).collect::<Vec<_>>();
    let summaries = title_summaries(conn, scope, &title_ids, &settings.region)?;
    let summary_map: HashMap<i64, TitleSummary> =
        title_ids.iter().copied().zip(summaries).collect();

    let mut entries = Vec::new();
    for (
        title_id,
        kind,
        status,
        episode_id,
        position_sec,
        duration_sec,
        completed,
        origin,
        updated_at,
        season,
        number,
        source_id,
    ) in rows
    {
        if entries.len() >= limit {
            break;
        }
        if !include_completed && status.as_deref() == Some("completed") {
            continue;
        }
        let Some(title) = summary_map.get(&title_id).cloned() else {
            continue;
        };
        let is_series = kind == "series" || kind == "anime";
        let next_episode = if is_series {
            next_episode_for(conn, title_id, episode_id, completed)?
        } else {
            None
        };
        if !include_completed && completed && next_episode.is_none() {
            continue;
        }
        if position_sec <= 0 && next_episode.is_none() {
            continue;
        }

        let total_episodes = title
            .episode_count
            .unwrap_or(0)
            .max(count_episodes(conn, title_id)?);
        let source_label = extension_source_label(&labels, source_id.as_deref());
        entries.push(ContinueEntryDto {
            title,
            progress: Some(ProgressSummary {
                episode_id: (episode_id > 0).then(|| episode_boundary_id(episode_id)),
                season,
                episode: number,
                position_sec,
                duration_sec,
                percent: percent(position_sec, duration_sec),
                updated_at,
            }),
            next_episode,
            total_episodes,
            last_source: origin,
            source_label,
            updated_at,
        });
    }

    Ok(entries)
}

fn count_episodes(conn: &Connection, title_id: i64) -> AppResult<i64> {
    conn.query_row(
        "SELECT COUNT(*) FROM episodes WHERE title_id = ?1",
        [title_id],
        |row| row.get(0),
    )
    .map_err(Into::into)
}

fn next_episode_for(
    conn: &Connection,
    title_id: i64,
    episode_id: i64,
    completed: bool,
) -> AppResult<Option<NextUpDto>> {
    if episode_id <= 0 {
        return first_episode(conn, title_id);
    }
    if !completed {
        return episode_at(conn, title_id, episode_id);
    }

    let after: Option<(i64, i64)> = conn
        .query_row(
            "SELECT season_number, episode_number FROM episodes WHERE id = ?1",
            [episode_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((season, number)) = after else {
        return first_episode(conn, title_id);
    };

    conn.query_row(
        "SELECT id, season_number, episode_number, name, still_path, air_date
         FROM episodes
         WHERE title_id = ?1 AND special = 0
           AND (season_number > ?2 OR (season_number = ?2 AND episode_number > ?3))
         ORDER BY season_number ASC, episode_number ASC LIMIT 1",
        rusqlite::params![title_id, season, number],
        |row| Ok(next_up_from_row(row)),
    )
    .optional()
    .map_err(Into::into)
}

fn episode_at(conn: &Connection, title_id: i64, episode_id: i64) -> AppResult<Option<NextUpDto>> {
    conn.query_row(
        "SELECT id, season_number, episode_number, name, still_path, air_date
         FROM episodes WHERE title_id = ?1 AND id = ?2",
        rusqlite::params![title_id, episode_id],
        |row| Ok(next_up_from_row(row)),
    )
    .optional()
    .map_err(Into::into)
}

fn first_episode(conn: &Connection, title_id: i64) -> AppResult<Option<NextUpDto>> {
    conn.query_row(
        "SELECT id, season_number, episode_number, name, still_path, air_date
         FROM episodes WHERE title_id = ?1 AND special = 0
         ORDER BY season_number ASC, episode_number ASC LIMIT 1",
        [title_id],
        |row| Ok(next_up_from_row(row)),
    )
    .optional()
    .map_err(Into::into)
}

fn next_up_from_row(row: &rusqlite::Row<'_>) -> NextUpDto {
    let id: i64 = row.get(0).unwrap_or(0);
    NextUpDto {
        episode_id: episode_boundary_id(id),
        season: row.get(1).unwrap_or(0),
        episode: row.get(2).unwrap_or(0),
        name: row
            .get::<_, Option<String>>(3)
            .unwrap_or_default()
            .unwrap_or_default(),
        still_path: row.get(4).unwrap_or_default(),
        air_date: row.get(5).unwrap_or_default(),
    }
}

pub fn history_list(
    conn: &Connection,
    scope: Scope,
    settings: &AppSettings,
    input: HistoryListInput,
) -> AppResult<Vec<HistoryEntryDto>> {
    let limit = input.limit.unwrap_or(50).clamp(1, 200) as i64;
    let labels = extension_source_labels(conn, scope)?;
    let mut sql = String::from(
        "SELECT h.id, h.title_id, h.episode_id, h.watched_at, h.position_sec, h.duration_sec,
                h.completed, h.origin, e.season_number, e.episode_number, e.name, h.source_id
         FROM history h
         LEFT JOIN episodes e ON e.id = h.episode_id
         WHERE h.tenant_id = ?",
    );
    let mut values: Vec<Value> = vec![Value::Integer(scope.tenant_id)];
    sql.push_str(" AND h.deleted_at IS NULL");
    if let Some(before) = input.before {
        sql.push_str(" AND h.watched_at < ?");
        values.push(Value::Integer(before));
    }
    sql.push_str(" ORDER BY h.watched_at DESC LIMIT ?");
    values.push(Value::Integer(limit));

    let mut statement = conn.prepare(&sql)?;
    let rows = statement
        .query_map(params_from_iter(values.iter()), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)? == 1,
                row.get::<_, String>(7)?,
                row.get::<_, Option<i64>>(8)?,
                row.get::<_, Option<i64>>(9)?,
                row.get::<_, Option<String>>(10)?,
                row.get::<_, Option<String>>(11)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let title_ids = rows.iter().map(|row| row.1).collect::<HashSet<_>>();
    let title_ids = title_ids.into_iter().collect::<Vec<_>>();
    let summaries = title_summaries(conn, scope, &title_ids, &settings.region)?;
    let summary_map: HashMap<i64, TitleSummary> =
        title_ids.iter().copied().zip(summaries).collect();

    let entries = rows
        .into_iter()
        .filter_map(
            |(
                id,
                title_id,
                episode_id,
                watched_at,
                position_sec,
                duration_sec,
                completed,
                origin,
                season,
                number,
                name,
                source_id,
            )| {
                let title = summary_map.get(&title_id)?.clone();
                let episode = match (season, number) {
                    (Some(season), Some(number)) => Some(crate::domain::EpisodeRefDto {
                        id: episode_boundary_id(episode_id),
                        season,
                        number,
                        name: name.unwrap_or_default(),
                    }),
                    _ => None,
                };
                Some(HistoryEntryDto {
                    id: id.to_string(),
                    title_id: title.id.clone(),
                    episode_id: (episode_id > 0).then(|| episode_boundary_id(episode_id)),
                    title,
                    episode,
                    watched_at,
                    position_sec,
                    duration_sec,
                    completed,
                    origin,
                    source_label: extension_source_label(&labels, source_id.as_deref()),
                })
            },
        )
        .collect();

    Ok(entries)
}

pub fn history_clear(conn: &Connection, scope: Scope) -> AppResult<HistoryClearResult> {
    conn.execute(
        "UPDATE history SET deleted_at = ?2 WHERE tenant_id = ?1 AND deleted_at IS NULL",
        rusqlite::params![scope.tenant_id, now_secs()],
    )?;
    Ok(HistoryClearResult {
        cleared: conn.changes() as usize,
    })
}

pub fn library_upsert(
    conn: &Connection,
    scope: Scope,
    settings: &AppSettings,
    input: LibraryUpsertInput,
) -> AppResult<LibraryEntryDto> {
    if !valid_library_status(&input.status) {
        return Err(AppError::validation("Unknown library status."));
    }
    if let Some(rating) = input.rating {
        if !(0.0..=10.0).contains(&rating) {
            return Err(AppError::validation("A rating must be between 0 and 10."));
        }
    }
    if input
        .notes
        .as_ref()
        .is_some_and(|notes| notes.len() > 10_000)
    {
        return Err(AppError::validation(
            "Notes are limited to 10,000 characters.",
        ));
    }

    let title_id = resolve_title_id(conn, &input.title_id)?;
    let now = now_secs();
    conn.execute(
        "INSERT INTO library
           (tenant_id, title_id, status, rating, favorite, notes, added_at, updated_at,
            last_activity_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?7)
         ON CONFLICT(tenant_id, title_id) DO UPDATE SET
           status = excluded.status,
           rating = excluded.rating,
           favorite = excluded.favorite,
           notes = excluded.notes,
           updated_at = excluded.updated_at,
           last_activity_at = excluded.last_activity_at",
        rusqlite::params![
            scope.tenant_id,
            title_id,
            input.status,
            input.rating,
            i64::from(input.favorite.unwrap_or(false)),
            input.notes,
            now
        ],
    )?;

    let mut entry = load_library_entry(conn, scope, title_id)?
        .ok_or_else(|| AppError::not_found("The library entry was not found."))?;
    let summary = title_summaries(conn, scope, &[title_id], &settings.region)?
        .into_iter()
        .next()
        .ok_or_else(|| AppError::not_found("The title was not found."))?;
    entry.title_id = summary.id.clone();
    entry.title = Some(summary);
    entry.progress = load_progress_map(conn, scope, &[title_id])?.remove(&title_id);
    Ok(entry)
}

/// Cross-tenant targets answer as not found, never as forbidden.
pub fn library_remove(conn: &Connection, scope: Scope, boundary_id: &str) -> AppResult<()> {
    let title_id = resolve_title_id(conn, boundary_id)?;
    let removed = conn.execute(
        "DELETE FROM library WHERE tenant_id = ?1 AND title_id = ?2",
        rusqlite::params![scope.tenant_id, title_id],
    )?;
    if removed == 0 {
        return Err(AppError::not_found("The library entry was not found."));
    }
    Ok(())
}

pub fn progress_set(
    conn: &mut Connection,
    scope: Scope,
    input: ProgressSetInput,
) -> AppResult<ProgressSummary> {
    if input.position_sec < 0 || input.duration_sec < 0 {
        return Err(AppError::validation("Progress values cannot be negative."));
    }

    let title_id = resolve_title_id(conn, &input.title_id)?;
    let episode_id = match input.episode_id.as_deref() {
        None | Some("") | Some("0") => 0,
        Some(value) => parse_episode_boundary_id(value)
            .ok_or_else(|| AppError::validation("That episode id is invalid."))?,
    };

    let kind: String =
        conn.query_row("SELECT kind FROM titles WHERE id = ?1", [title_id], |row| {
            row.get(0)
        })?;

    if episode_id > 0 {
        let episode_title: Option<i64> = conn
            .query_row(
                "SELECT title_id FROM episodes WHERE id = ?1",
                [episode_id],
                |row| row.get(0),
            )
            .optional()?;
        if episode_title != Some(title_id) {
            return Err(AppError::validation(
                "That episode does not belong to this title.",
            ));
        }
    }

    let duration_sec = input.duration_sec;
    let position_sec = if duration_sec > 0 {
        input.position_sec.min(duration_sec)
    } else {
        input.position_sec
    };
    let threshold = completion_threshold(&kind, (episode_id > 0).then_some(episode_id));
    let completed = input
        .completed
        .unwrap_or_else(|| is_complete(position_sec, duration_sec, threshold));

    let previous_completed: Option<i64> = conn
        .query_row(
            "SELECT completed FROM playback_state
             WHERE tenant_id = ?1 AND title_id = ?2 AND episode_id = ?3",
            rusqlite::params![scope.tenant_id, title_id, episode_id],
            |row| row.get(0),
        )
        .optional()?;

    let now = now_secs();
    let transaction = conn.transaction()?;
    transaction.execute(
        "INSERT INTO playback_state
           (tenant_id, title_id, episode_id, position_sec, duration_sec, completed, origin,
            updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'manual', ?7)
         ON CONFLICT(tenant_id, title_id, episode_id) DO UPDATE SET
           position_sec = excluded.position_sec,
           duration_sec = excluded.duration_sec,
           completed = excluded.completed,
           origin = excluded.origin,
           updated_at = excluded.updated_at",
        rusqlite::params![
            scope.tenant_id,
            title_id,
            episode_id,
            position_sec,
            duration_sec,
            i64::from(completed),
            now
        ],
    )?;

    if completed && previous_completed != Some(1) {
        transaction.execute(
            "INSERT INTO history
               (tenant_id, title_id, episode_id, watched_at, position_sec, duration_sec,
                completed, origin, source_id, deleted_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, 'manual', NULL, NULL)",
            rusqlite::params![
                scope.tenant_id,
                title_id,
                episode_id,
                now,
                position_sec,
                duration_sec
            ],
        )?;
    } else if !completed && previous_completed == Some(1) {
        transaction.execute(
            "UPDATE history SET deleted_at = ?4
             WHERE tenant_id = ?1 AND id = (
               SELECT id FROM history
               WHERE tenant_id = ?1 AND title_id = ?2 AND episode_id = ?3
                 AND deleted_at IS NULL
               ORDER BY watched_at DESC LIMIT 1
             )",
            rusqlite::params![scope.tenant_id, title_id, episode_id, now],
        )?;
    }

    transaction.execute(
        "UPDATE library SET last_activity_at = ?3
         WHERE tenant_id = ?1 AND title_id = ?2",
        rusqlite::params![scope.tenant_id, title_id, now],
    )?;
    transaction.commit()?;

    load_progress_summary(conn, scope, title_id, episode_id)
}

fn load_progress_summary(
    conn: &Connection,
    scope: Scope,
    title_id: i64,
    episode_id: i64,
) -> AppResult<ProgressSummary> {
    conn.query_row(
        "SELECT ps.episode_id, e.season_number, e.episode_number, ps.position_sec,
                ps.duration_sec, ps.updated_at
         FROM playback_state ps LEFT JOIN episodes e ON e.id = ps.episode_id
         WHERE ps.tenant_id = ?1 AND ps.title_id = ?2 AND ps.episode_id = ?3",
        rusqlite::params![scope.tenant_id, title_id, episode_id],
        |row| {
            let stored_episode_id: i64 = row.get(0)?;
            let position_sec: i64 = row.get(3)?;
            let duration_sec: i64 = row.get(4)?;
            Ok(ProgressSummary {
                episode_id: (stored_episode_id > 0).then(|| episode_boundary_id(stored_episode_id)),
                season: row.get(1)?,
                episode: row.get(2)?,
                position_sec,
                duration_sec,
                percent: percent(position_sec, duration_sec),
                updated_at: row.get(5)?,
            })
        },
    )
    .map_err(Into::into)
}

// ---------------------------------------------------------------------------
// Catalogue reads. Shared metadata stays global; library, progress, next-up
// and episode state are read for the caller's tenant only.
// ---------------------------------------------------------------------------

fn library_flags(conn: &Connection, scope: Scope, ids: &[i64]) -> AppResult<HashSet<i64>> {
    if ids.is_empty() {
        return Ok(HashSet::new());
    }
    let placeholders = vec!["?"; ids.len()].join(", ");
    let sql = format!(
        "SELECT title_id FROM library WHERE tenant_id = ? AND title_id IN ({placeholders})"
    );
    let mut values: Vec<Value> = Vec::with_capacity(ids.len() + 1);
    values.push(Value::Integer(scope.tenant_id));
    values.extend(ids.iter().copied().map(Value::Integer));
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map(params_from_iter(values.iter()), |row| row.get(0))?;
    Ok(rows.collect::<Result<HashSet<_>, _>>()?)
}

/// Title summaries with the caller's own library and progress state.
pub fn title_summaries(
    conn: &Connection,
    scope: Scope,
    ids: &[i64],
    region: &str,
) -> AppResult<Vec<TitleSummary>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let library = library_flags(conn, scope, ids)?;
    let progress = load_progress_map(conn, scope, ids)?;
    load_summaries_with_user_state(conn, ids, region, &library, &progress)
}

/// The caller's library series that carry a TMDB tv id, newest activity first.
/// The tenant binds in the same statement, so another user's library rows are
/// never returned.
pub fn library_series_refs(
    conn: &Connection,
    scope: Scope,
    limit: usize,
) -> AppResult<Vec<(i64, i64)>> {
    crate::db::catalog::library_series_refs_for_tenant(conn, Some(scope.tenant_id), limit)
}

fn next_up(conn: &Connection, scope: Scope, title_id: i64) -> AppResult<Option<NextUpDto>> {
    let latest: Option<(i64, i64)> = conn
        .query_row(
            "SELECT e.season_number, e.episode_number
             FROM playback_state ps
             JOIN episodes e ON e.id = ps.episode_id
             WHERE ps.tenant_id = ?1 AND ps.title_id = ?2 AND ps.completed = 1
               AND ps.episode_id > 0
             ORDER BY e.season_number DESC, e.episode_number DESC LIMIT 1",
            rusqlite::params![scope.tenant_id, title_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    crate::db::catalog::next_episode_after(conn, title_id, latest)
}

/// Shared title metadata with the caller's library, progress and next-up state.
pub fn title_detail(
    conn: &Connection,
    scope: Scope,
    settings: &AppSettings,
    title_id: i64,
) -> AppResult<Option<TitleDetail>> {
    let Some(mut detail) = crate::db::catalog::load_detail_metadata(conn, title_id, settings)?
    else {
        return Ok(None);
    };
    let library = load_library_entry(conn, scope, title_id)?;
    detail.title.in_library = library.is_some();
    detail.title.progress = load_progress_map(conn, scope, &[title_id])?
        .get(&title_id)
        .cloned();
    detail.library = library.map(|mut entry| {
        entry.title_id = detail.title.id.clone();
        entry
    });
    detail.next_up = next_up(conn, scope, title_id)?;
    apply_recommendation_state(conn, scope, &mut detail.recommendations)?;
    Ok(Some(detail))
}

fn apply_recommendation_state(
    conn: &Connection,
    scope: Scope,
    recommendations: &mut [TitleSummary],
) -> AppResult<()> {
    let mut resolved: Vec<(usize, i64)> = Vec::new();
    for (position, item) in recommendations.iter().enumerate() {
        if let Some(id) = crate::db::catalog::find_title_id(conn, &item.id)? {
            resolved.push((position, id));
        }
    }
    let ids = resolved.iter().map(|(_, id)| *id).collect::<Vec<_>>();
    let library = library_flags(conn, scope, &ids)?;
    let progress = load_progress_map(conn, scope, &ids)?;
    for (position, id) in resolved {
        recommendations[position].in_library = library.contains(&id);
        recommendations[position].progress = progress.get(&id).cloned();
    }
    Ok(())
}

/// Shared season metadata with the caller's episode watched and progress state.
pub fn season_detail(
    conn: &Connection,
    scope: Scope,
    title_id: i64,
    season_number: i64,
) -> AppResult<Option<SeasonDetailDto>> {
    let Some(mut detail) =
        crate::db::catalog::season_detail_metadata(conn, title_id, season_number)?
    else {
        return Ok(None);
    };
    let state = season_playback_state(conn, scope, title_id, season_number)?;
    for episode in &mut detail.episodes {
        if let Some((watched, progress)) = state.get(&episode.id) {
            episode.watched = *watched;
            episode.progress = Some(progress.clone());
        }
    }
    Ok(Some(detail))
}

type SeasonEpisodeState = HashMap<String, (bool, ProgressSummary)>;

fn season_playback_state(
    conn: &Connection,
    scope: Scope,
    title_id: i64,
    season_number: i64,
) -> AppResult<SeasonEpisodeState> {
    let mut statement = conn.prepare(
        "SELECT ps.episode_id, e.season_number, e.episode_number, ps.completed,
                ps.position_sec, ps.duration_sec, ps.updated_at
         FROM playback_state ps
         JOIN episodes e ON e.id = ps.episode_id
         WHERE ps.tenant_id = ?1 AND ps.title_id = ?2 AND e.season_number = ?3",
    )?;
    let rows = statement.query_map(
        rusqlite::params![scope.tenant_id, title_id, season_number],
        |row| {
            let episode_id: i64 = row.get(0)?;
            let position: i64 = row.get(4)?;
            let duration: i64 = row.get(5)?;
            Ok((
                episode_boundary_id(episode_id),
                (
                    row.get::<_, i64>(3)? == 1,
                    ProgressSummary {
                        episode_id: Some(episode_boundary_id(episode_id)),
                        season: row.get(1)?,
                        episode: row.get(2)?,
                        position_sec: position,
                        duration_sec: duration,
                        percent: percent(position, duration),
                        updated_at: row.get(6)?,
                    },
                ),
            ))
        },
    )?;
    Ok(rows.collect::<Result<HashMap<_, _>, _>>()?)
}

/// One media server row for the caller's tenant, or none. The tenant id and
/// the server id bind in the same statement, so another tenant's server
/// answers as absent. The row carries no credential; the upstream token is
/// read from the secret store only after this lookup succeeds.
pub fn media_server(
    conn: &Connection,
    scope: Scope,
    server_id: &str,
) -> AppResult<Option<MediaServerRecord>> {
    conn.query_row(
        "SELECT id, kind, name, base_url, user_id, user_name, server_version,
                movie_libraries, show_libraries, created_at, last_seen_at
         FROM media_servers
         WHERE tenant_id = ?1 AND id = ?2",
        rusqlite::params![scope.tenant_id, server_id],
        |row| {
            Ok(MediaServerRecord {
                id: row.get(0)?,
                kind: row.get(1)?,
                name: row.get(2)?,
                base_url: row.get(3)?,
                user_id: row.get(4)?,
                user_name: row.get(5)?,
                server_version: row.get(6)?,
                movie_libraries: row.get(7)?,
                show_libraries: row.get(8)?,
                created_at: row.get(9)?,
                last_seen_at: row.get(10)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

pub fn list_media_servers(conn: &Connection, scope: Scope) -> AppResult<Vec<MediaServerRecord>> {
    let mut statement = conn.prepare(
        "SELECT id, kind, name, base_url, user_id, user_name, server_version,
                movie_libraries, show_libraries, created_at, last_seen_at
         FROM media_servers
         WHERE tenant_id = ?1
         ORDER BY created_at ASC, id ASC",
    )?;
    let rows = statement.query_map([scope.tenant_id], |row| {
        Ok(MediaServerRecord {
            id: row.get(0)?,
            kind: row.get(1)?,
            name: row.get(2)?,
            base_url: row.get(3)?,
            user_id: row.get(4)?,
            user_name: row.get(5)?,
            server_version: row.get(6)?,
            movie_libraries: row.get(7)?,
            show_libraries: row.get(8)?,
            created_at: row.get(9)?,
            last_seen_at: row.get(10)?,
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// Insert one media server row for the caller's tenant. The copied
/// `db::media::insert_server` writes the reserved maintenance tenant, so the
/// web surface never reaches it. The token is never part of this row.
pub fn insert_media_server(
    conn: &Connection,
    scope: Scope,
    server: &MediaServerRecord,
) -> AppResult<()> {
    conn.execute(
        "INSERT INTO media_servers
           (tenant_id, id, kind, name, base_url, user_id, user_name, server_version,
            movie_libraries, show_libraries, created_at, last_seen_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        rusqlite::params![
            scope.tenant_id,
            server.id,
            server.kind,
            server.name,
            server.base_url,
            server.user_id,
            server.user_name,
            server.server_version,
            server.movie_libraries,
            server.show_libraries,
            server.created_at,
            server.last_seen_at
        ],
    )?;
    Ok(())
}

/// Find a connected server id inside one tenant by its stored address and
/// account id. The duplicate rule is per tenant: the same Jellyfin account
/// may be connected by two tenants, each with its own row and credential.
pub fn find_media_server_id(
    conn: &Connection,
    scope: Scope,
    base_url: &str,
    user_id: &str,
) -> AppResult<Option<String>> {
    let id = conn
        .query_row(
            "SELECT id FROM media_servers
             WHERE tenant_id = ?1 AND base_url = ?2 AND user_id = ?3",
            rusqlite::params![scope.tenant_id, base_url, user_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    Ok(id)
}

/// Update health fields for one server row owned by the caller's tenant.
#[allow(clippy::too_many_arguments)]
pub fn update_media_server_health(
    conn: &Connection,
    scope: Scope,
    server_id: &str,
    name: Option<&str>,
    version: Option<&str>,
    movie_libraries: Option<i64>,
    show_libraries: Option<i64>,
    last_seen_at: i64,
) -> AppResult<()> {
    conn.execute(
        "UPDATE media_servers
         SET name = COALESCE(?3, name),
             server_version = COALESCE(?4, server_version),
             movie_libraries = COALESCE(?5, movie_libraries),
             show_libraries = COALESCE(?6, show_libraries),
             last_seen_at = ?7
         WHERE tenant_id = ?1 AND id = ?2",
        rusqlite::params![
            scope.tenant_id,
            server_id,
            name,
            version,
            movie_libraries,
            show_libraries,
            last_seen_at
        ],
    )?;
    Ok(())
}

/// Delete one server row owned by the caller's tenant. Cached items and
/// playback rows cascade through their foreign keys. Returns false when the
/// tenant owns no such row, which is also the cross-tenant answer.
pub fn delete_media_server(conn: &Connection, scope: Scope, server_id: &str) -> AppResult<bool> {
    let removed = conn.execute(
        "DELETE FROM media_servers WHERE tenant_id = ?1 AND id = ?2",
        rusqlite::params![scope.tenant_id, server_id],
    )?;
    Ok(removed > 0)
}

/// Read one saved playback position for a server owned by the caller's tenant.
pub fn media_playback(
    conn: &Connection,
    scope: Scope,
    server_id: &str,
    item_id: &str,
) -> AppResult<Option<MediaPlaybackRecord>> {
    let row = conn
        .query_row(
            "SELECT server_id, item_id, position_sec, duration_sec, played,
                    play_session_id, updated_at
             FROM media_playback
             WHERE tenant_id = ?1 AND server_id = ?2 AND item_id = ?3",
            rusqlite::params![scope.tenant_id, server_id, item_id],
            |row| {
                Ok(MediaPlaybackRecord {
                    server_id: row.get(0)?,
                    item_id: row.get(1)?,
                    position_sec: row.get(2)?,
                    duration_sec: row.get(3)?,
                    played: row.get::<_, i64>(4)? != 0,
                    play_session_id: row.get(5)?,
                    updated_at: row.get(6)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

/// Save one playback position under the caller's tenant. The caller checks
/// server ownership through [`media_server`] first; this write binds the
/// tenant explicitly so no row can land in the maintenance scope.
pub fn save_media_playback(
    conn: &Connection,
    scope: Scope,
    record: &MediaPlaybackRecord,
) -> AppResult<()> {
    conn.execute(
        "INSERT INTO media_playback
           (tenant_id, server_id, item_id, position_sec, duration_sec, played, play_session_id, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(tenant_id, server_id, item_id) DO UPDATE SET
           position_sec = excluded.position_sec,
           duration_sec = excluded.duration_sec,
           played = excluded.played,
           play_session_id = excluded.play_session_id,
           updated_at = excluded.updated_at",
        rusqlite::params![
            scope.tenant_id,
            record.server_id,
            record.item_id,
            record.position_sec,
            record.duration_sec,
            i64::from(record.played),
            record.play_session_id,
            record.updated_at
        ],
    )?;
    Ok(())
}

/// Saved media-server positions for the caller's Continue watching rail.
///
/// The playback row and the server row must both belong to the caller's
/// tenant, so a row that names another tenant's server cannot surface even if
/// its tenant column was forged. The item metadata cache is joined through the
/// owned server id. Played rows and rows without a position are left out.
pub fn media_continue_list(
    conn: &Connection,
    scope: Scope,
    limit: i64,
) -> AppResult<Vec<MediaContinueRecord>> {
    let limit = limit.clamp(1, 50);
    let mut statement = conn.prepare(
        "SELECT mp.server_id, ms.kind, ms.name, ms.base_url,
                mi.item_id, mi.kind, mi.title, mi.year, mi.overview,
                mi.poster_url, mi.backdrop_url, mi.runtime_sec, mi.parent_id,
                mi.series_id, mi.season_number, mi.episode_number,
                mi.played_percent, mi.library_type, mi.last_synced_at,
                mp.position_sec, mp.duration_sec, mp.updated_at
         FROM media_playback mp
         JOIN media_servers ms
           ON ms.id = mp.server_id AND ms.tenant_id = mp.tenant_id
         JOIN media_items mi
           ON mi.server_id = mp.server_id AND mi.item_id = mp.item_id
         WHERE mp.tenant_id = ?1
           AND ms.tenant_id = ?1
           AND mp.played = 0
           AND mp.position_sec > 0
         ORDER BY mp.updated_at DESC, mp.server_id ASC, mp.item_id ASC
         LIMIT ?2",
    )?;
    let rows = statement.query_map(rusqlite::params![scope.tenant_id, limit], |row| {
        let server_id: String = row.get(0)?;
        let server_kind: String = row.get(1)?;
        let item_id: String = row.get(4)?;
        Ok(MediaContinueRecord {
            item: MediaItemDto {
                id: media_item_boundary_id(&server_kind, &server_id, &item_id),
                server_id: server_id.clone(),
                item_id,
                kind: row.get(5)?,
                title: row.get(6)?,
                year: row.get(7)?,
                overview: row.get(8)?,
                poster_url: row.get(9)?,
                backdrop_url: row.get(10)?,
                runtime_sec: row.get(11)?,
                parent_id: row.get(12)?,
                series_id: row.get(13)?,
                season: row.get(14)?,
                episode: row.get(15)?,
                played_percent: row.get(16)?,
                library_type: row.get(17)?,
                last_synced_at: row.get(18)?,
            },
            server_id,
            server_kind,
            server_name: row.get(2)?,
            server_base_url: row.get(3)?,
            position_sec: row.get(19)?,
            duration_sec: row.get(20)?,
            updated_at: row.get(21)?,
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::catalog::upsert_detail;
    use crate::db::Db;
    use crate::ext::builtin;
    use crate::tmdb::models::MovieDetailRaw;
    use crate::tmdb::normalize::normalize_movie_detail;

    fn claim(db: &Db, subject: &str) -> Scope {
        db.with_conn(|conn| resolve_or_claim(conn, subject))
            .expect("claim")
    }

    fn seed_title(db: &Db) -> String {
        let raw: MovieDetailRaw =
            serde_json::from_str(include_str!("../../tests/fixtures/movie_detail.json"))
                .expect("fixture");
        let detail = normalize_movie_detail(&raw, "US", now_secs());
        db.with_conn(|conn| upsert_detail(conn, &detail))
            .expect("upsert");
        "tmdb:movie:550".to_string()
    }

    fn role_of(db: &Db, subject: &str) -> String {
        db.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT role FROM users WHERE subject = ?1",
                [subject],
                |row| row.get::<_, String>(0),
            )?)
        })
        .expect("role")
    }

    #[test]
    fn first_subject_claims_the_install_as_owner() {
        let db = Db::open_in_memory().expect("db");
        let scope = claim(&db, "alice");
        db.with_conn(|conn| {
            let memberships: i64 = conn.query_row(
                "SELECT COUNT(*) FROM tenant_members WHERE user_id = ?1 AND tenant_id = ?2",
                rusqlite::params![scope.user_id, scope.tenant_id],
                |row| row.get(0),
            )?;
            assert_eq!(memberships, 1);
            Ok(())
        })
        .expect("claim state");
        assert_eq!(role_of(&db, "alice"), "owner");
    }

    #[test]
    fn a_request_without_a_subject_never_claims() {
        let db = Db::open_in_memory().expect("db");
        db.with_conn(|conn| {
            let error = resolve_or_claim(conn, "   ").expect_err("blank subject");
            assert_eq!(error.code, crate::error::ErrorCode::Unauthorized);
            let owners: i64 = conn.query_row(
                "SELECT COUNT(*) FROM users WHERE role = 'owner'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(owners, 0);
            Ok(())
        })
        .expect("no claim");
    }

    #[test]
    fn second_subject_joins_as_a_member_with_its_own_tenant() {
        let db = Db::open_in_memory().expect("db");
        let alice = claim(&db, "alice");
        let bob = claim(&db, "bob");
        assert_ne!(alice.tenant_id, bob.tenant_id);
        assert_ne!(alice.user_id, bob.user_id);
        assert_eq!(role_of(&db, "alice"), "owner");
        assert_eq!(role_of(&db, "bob"), "member");
        // Claiming again is stable.
        assert_eq!(claim(&db, "bob"), bob);
    }

    #[test]
    fn one_tenant_per_user_is_not_assumed_by_the_schema() {
        let db = Db::open_in_memory().expect("db");
        let alice = claim(&db, "alice");
        let bob = claim(&db, "bob");
        db.with_conn(|conn| {
            // A household tenant can hold a second user with data only.
            conn.execute(
                "INSERT INTO tenant_members (tenant_id, user_id, created_at) VALUES (?1, ?2, 0)",
                rusqlite::params![alice.tenant_id, bob.user_id],
            )?;
            let members: i64 = conn.query_row(
                "SELECT COUNT(*) FROM tenant_members WHERE tenant_id = ?1",
                [alice.tenant_id],
                |row| row.get(0),
            )?;
            assert_eq!(members, 2);
            Ok(())
        })
        .expect("household shape");
    }

    #[test]
    fn settings_are_scoped_per_user() {
        let db = Db::open_in_memory().expect("db");
        let alice = claim(&db, "alice");
        let bob = claim(&db, "bob");
        db.with_conn(|conn| {
            let mut settings = settings_get(conn, alice)?;
            settings.region = "GB".to_string();
            settings_save(conn, alice, &settings)?;

            assert_eq!(settings_get(conn, alice)?.region, "GB");
            assert_eq!(settings_get(conn, bob)?.region, "US");
            let rows: i64 =
                conn.query_row("SELECT COUNT(*) FROM settings", [], |row| row.get(0))?;
            assert_eq!(rows, 1);
            Ok(())
        })
        .expect("settings scope");
    }

    #[test]
    fn library_rows_are_scoped_per_tenant() {
        let db = Db::open_in_memory().expect("db");
        let boundary = seed_title(&db);
        let alice = claim(&db, "alice");
        let bob = claim(&db, "bob");
        let settings = AppSettings::default();
        db.with_conn(|conn| {
            library_upsert(
                conn,
                alice,
                &settings,
                LibraryUpsertInput {
                    title_id: boundary.clone(),
                    status: "watching".to_string(),
                    rating: Some(9.0),
                    favorite: Some(true),
                    notes: Some("Alice note".to_string()),
                },
            )?;
            assert_eq!(
                library_list(conn, alice, &settings, LibraryListInput::default())?.len(),
                1
            );
            assert!(library_list(conn, bob, &settings, LibraryListInput::default())?.is_empty());
            Ok(())
        })
        .expect("library scope");
    }

    #[test]
    fn media_continue_list_is_scoped_to_the_tenant_that_owns_the_server() {
        let db = Db::open_in_memory().expect("db");
        let alice = claim(&db, "alice");
        let bob = claim(&db, "bob");
        db.with_conn(|conn| {
            insert_media_server(
                conn,
                alice,
                &MediaServerRecord {
                    id: "jf_shared".to_string(),
                    kind: "jellyfin".to_string(),
                    name: "Living Room".to_string(),
                    base_url: "http://127.0.0.1:8096".to_string(),
                    user_id: "user-1".to_string(),
                    user_name: Some("alex".to_string()),
                    server_version: None,
                    movie_libraries: None,
                    show_libraries: None,
                    created_at: 1,
                    last_seen_at: None,
                },
            )?;
            crate::db::media::upsert_items(
                conn,
                "jf_shared",
                &[MediaItemDto {
                    id: "jellyfin:jf_shared:movie-1".to_string(),
                    server_id: "jf_shared".to_string(),
                    item_id: "movie-1".to_string(),
                    kind: "movie".to_string(),
                    title: "A Film".to_string(),
                    year: Some(2024),
                    overview: None,
                    poster_url: None,
                    backdrop_url: None,
                    runtime_sec: Some(100),
                    parent_id: None,
                    series_id: None,
                    season: None,
                    episode: None,
                    played_percent: None,
                    library_type: None,
                    last_synced_at: 1,
                }],
                1,
            )?;
            save_media_playback(
                conn,
                alice,
                &MediaPlaybackRecord {
                    server_id: "jf_shared".to_string(),
                    item_id: "movie-1".to_string(),
                    position_sec: 30,
                    duration_sec: 100,
                    played: false,
                    play_session_id: None,
                    updated_at: 2,
                },
            )?;

            let entries = media_continue_list(conn, alice, 20)?;
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].item.title, "A Film");
            assert_eq!(entries[0].position_sec, 30);
            assert!(media_continue_list(conn, bob, 20)?.is_empty());

            // A row whose tenant column names bob but whose server belongs to
            // alice must not surface: the query joins the server on the same
            // tenant as the playback row.
            conn.execute(
                "INSERT INTO media_playback
                   (tenant_id, server_id, item_id, position_sec, duration_sec, played,
                    play_session_id, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 0, NULL, ?6)",
                rusqlite::params![bob.tenant_id, "jf_shared", "movie-1", 50, 100, 3],
            )?;
            assert!(
                media_continue_list(conn, bob, 20)?.is_empty(),
                "a forged tenant column must not surface another tenant's server"
            );
            Ok(())
        })
        .expect("media continue scope");
    }

    #[test]
    fn cross_tenant_targets_answer_as_not_found() {
        let db = Db::open_in_memory().expect("db");
        let boundary = seed_title(&db);
        let alice = claim(&db, "alice");
        let bob = claim(&db, "bob");
        let settings = AppSettings::default();
        db.with_conn(|conn| {
            library_upsert(
                conn,
                alice,
                &settings,
                LibraryUpsertInput {
                    title_id: boundary.clone(),
                    status: "watching".to_string(),
                    rating: None,
                    favorite: None,
                    notes: None,
                },
            )?;
            let error = library_remove(conn, bob, &boundary).expect_err("bob cannot remove");
            assert_eq!(error.code, crate::error::ErrorCode::NotFound);
            assert_eq!(
                library_list(conn, alice, &settings, LibraryListInput::default())?.len(),
                1,
                "alice keeps her row"
            );
            Ok(())
        })
        .expect("cross tenant");
    }

    #[test]
    fn progress_and_history_are_scoped() {
        let db = Db::open_in_memory().expect("db");
        let boundary = seed_title(&db);
        let alice = claim(&db, "alice");
        let bob = claim(&db, "bob");
        let settings = AppSettings::default();
        db.with_conn(|conn| {
            progress_set(
                conn,
                alice,
                ProgressSetInput {
                    title_id: boundary.clone(),
                    episode_id: None,
                    position_sec: 100,
                    duration_sec: 100,
                    completed: Some(true),
                },
            )?;
            assert_eq!(
                history_list(conn, alice, &settings, HistoryListInput::default())?.len(),
                1
            );
            assert!(history_list(conn, bob, &settings, HistoryListInput::default())?.is_empty());
            assert_eq!(history_clear(conn, bob)?.cleared, 0);
            assert_eq!(history_clear(conn, alice)?.cleared, 1);
            Ok(())
        })
        .expect("progress scope");
    }

    #[test]
    fn console_is_the_only_role_change_path() {
        let db = Db::open_in_memory().expect("db");
        let _alice = claim(&db, "alice");
        let _bob = claim(&db, "bob");
        db.with_conn(|conn| {
            // The owner cannot be demoted while no other owner exists.
            let error = console_set_role(conn, "alice", "member").expect_err("last owner");
            assert_eq!(error.code, crate::error::ErrorCode::Validation);
            // The console transfers ownership.
            console_set_role(conn, "bob", "owner")?;
            let owners: i64 = conn.query_row(
                "SELECT COUNT(*) FROM users WHERE role = 'owner'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(owners, 1);
            Ok(())
        })
        .expect("console role");
        assert_eq!(role_of(&db, "bob"), "owner");
        assert_eq!(role_of(&db, "alice"), "member");
    }

    #[test]
    fn console_rejects_unknown_subjects_and_roles() {
        let db = Db::open_in_memory().expect("db");
        db.with_conn(|conn| {
            let missing = console_set_role(conn, "nobody", "owner").expect_err("unknown");
            assert_eq!(missing.code, crate::error::ErrorCode::NotFound);
            let bad = console_set_role(conn, "nobody", "admin").expect_err("bad role");
            assert_eq!(bad.code, crate::error::ErrorCode::Validation);
            Ok(())
        })
        .expect("console validation");
    }

    #[test]
    fn maintenance_scope_is_never_resolved_from_a_subject() {
        let db = Db::open_in_memory().expect("db");
        db.with_conn(|conn| {
            let resolved = resolve(conn, MAINTENANCE_SUBJECT).expect_err("reserved");
            assert_eq!(resolved.code, crate::error::ErrorCode::Unauthorized);
            let error = resolve_or_claim(conn, MAINTENANCE_SUBJECT).expect_err("reserved");
            assert_eq!(error.code, crate::error::ErrorCode::Unauthorized);
            Ok(())
        })
        .expect("reserved subject");
    }

    fn seed_series(db: &Db) -> (i64, String, Vec<i64>) {
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO titles (kind, title, sort_title, fetched_at, updated_at)
                 VALUES ('series', 'Scoped Show', 'scoped show', 0, 0)",
                [],
            )?;
            let title_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO external_ids (title_id, source, external_id, kind, is_primary, updated_at)
                 VALUES (?1, 'tmdb', '900', 'tv', 1, 0)",
                [title_id],
            )?;
            conn.execute(
                "INSERT INTO seasons (title_id, season_number, name, overview, episode_count)
                 VALUES (?1, 1, 'Season 1', '', 2)",
                [title_id],
            )?;
            let mut episode_ids = Vec::new();
            for number in 1..=2 {
                conn.execute(
                    "INSERT INTO episodes (title_id, season_number, episode_number, name, updated_at)
                     VALUES (?1, 1, ?2, ?3, 0)",
                    rusqlite::params![title_id, number, format!("Episode {number}")],
                )?;
                episode_ids.push(conn.last_insert_rowid());
            }
            Ok((title_id, "tmdb:tv:900".to_string(), episode_ids))
        })
        .expect("series")
    }

    #[test]
    fn catalogue_summaries_show_only_the_callers_library_and_progress() {
        let db = Db::open_in_memory().expect("db");
        let (title_id, boundary, _) = seed_series(&db);
        let alice = claim(&db, "alice");
        let bob = claim(&db, "bob");
        let settings = AppSettings::default();
        db.with_conn(|conn| {
            library_upsert(
                conn,
                alice,
                &settings,
                LibraryUpsertInput {
                    title_id: boundary.clone(),
                    status: "watching".to_string(),
                    rating: None,
                    favorite: None,
                    notes: None,
                },
            )?;
            progress_set(
                conn,
                alice,
                ProgressSetInput {
                    title_id: boundary.clone(),
                    episode_id: None,
                    position_sec: 30,
                    duration_sec: 100,
                    completed: None,
                },
            )?;

            let alice_items = title_summaries(conn, alice, &[title_id], &settings.region)?;
            assert!(alice_items[0].in_library);
            assert_eq!(
                alice_items[0].progress.as_ref().map(|item| item.percent),
                Some(30)
            );

            let bob_items = title_summaries(conn, bob, &[title_id], &settings.region)?;
            assert!(!bob_items[0].in_library);
            assert!(bob_items[0].progress.is_none());
            Ok(())
        })
        .expect("summaries scope");
    }

    #[test]
    fn catalogue_detail_keeps_user_state_in_the_callers_tenant() {
        let db = Db::open_in_memory().expect("db");
        let (title_id, boundary, episode_ids) = seed_series(&db);
        let alice = claim(&db, "alice");
        let bob = claim(&db, "bob");
        let settings = AppSettings::default();
        db.with_conn(|conn| {
            library_upsert(
                conn,
                alice,
                &settings,
                LibraryUpsertInput {
                    title_id: boundary.clone(),
                    status: "watching".to_string(),
                    rating: None,
                    favorite: None,
                    notes: None,
                },
            )?;
            progress_set(
                conn,
                alice,
                ProgressSetInput {
                    title_id: boundary.clone(),
                    episode_id: Some(episode_boundary_id(episode_ids[0])),
                    position_sec: 100,
                    duration_sec: 100,
                    completed: Some(true),
                },
            )?;

            let alice_detail = title_detail(conn, alice, &settings, title_id)
                .expect("alice call")
                .expect("alice detail");
            assert!(alice_detail.title.in_library);
            assert!(alice_detail.library.is_some());
            assert!(alice_detail.title.progress.is_some());
            assert_eq!(
                alice_detail.next_up.as_ref().map(|item| item.episode),
                Some(2)
            );

            let bob_detail = title_detail(conn, bob, &settings, title_id)
                .expect("bob call")
                .expect("bob detail");
            assert!(!bob_detail.title.in_library);
            assert!(bob_detail.library.is_none());
            assert!(bob_detail.title.progress.is_none());
            assert_eq!(
                bob_detail.next_up.as_ref().map(|item| item.episode),
                Some(1)
            );

            let alice_season = season_detail(conn, alice, title_id, 1)
                .expect("alice season call")
                .expect("alice season");
            assert!(alice_season.episodes[0].watched);
            assert!(alice_season.episodes[0].progress.is_some());
            assert!(!alice_season.episodes[1].watched);

            let bob_season = season_detail(conn, bob, title_id, 1)
                .expect("bob season call")
                .expect("bob season");
            assert!(bob_season
                .episodes
                .iter()
                .all(|episode| !episode.watched && episode.progress.is_none()));
            Ok(())
        })
        .expect("detail scope");
    }

    #[test]
    fn calendar_series_refs_are_scoped_per_tenant() {
        let db = Db::open_in_memory().expect("db");
        let (title_id, boundary, _) = seed_series(&db);
        let alice = claim(&db, "alice");
        let bob = claim(&db, "bob");
        let settings = AppSettings::default();
        db.with_conn(|conn| {
            library_upsert(
                conn,
                alice,
                &settings,
                LibraryUpsertInput {
                    title_id: boundary.clone(),
                    status: "watching".to_string(),
                    rating: None,
                    favorite: None,
                    notes: None,
                },
            )?;
            assert_eq!(library_series_refs(conn, alice, 40)?, vec![(title_id, 900)]);
            assert!(library_series_refs(conn, bob, 40)?.is_empty());
            Ok(())
        })
        .expect("calendar scope");
    }

    fn seed_extension_row(
        db: &Db,
        tenant_id: i64,
        id: &str,
        name: &str,
        code: &str,
        manifest: &str,
    ) {
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO extensions
                   (tenant_id, id, name, version, api_version, manifest_json, code,
                    code_sha256, trust, enabled, storage_kb, installed_at, updated_at)
                 VALUES (?1, ?2, ?3, '1.0.0', '1.1', ?4, ?5, 'sha256-safe', 'community',
                         1, 128, 100, 200)",
                rusqlite::params![tenant_id, id, name, manifest, code.as_bytes()],
            )?;
            Ok(())
        })
        .expect("seed extension");
    }

    #[test]
    fn extension_rows_are_scoped_per_tenant() {
        let db = Db::open_in_memory().expect("db");
        let alice = claim(&db, "alice");
        let bob = claim(&db, "bob");
        seed_extension_row(
            &db,
            alice.tenant_id,
            "app.marquee.alice",
            "Alice Pack",
            "code",
            "{}",
        );
        db.with_conn(|conn| {
            let rows = extensions_list(conn, alice)?;
            assert_eq!(rows.len(), 2, "the seeded builtin plus alice's package");
            assert!(rows.iter().any(|row| row.id == "app.marquee.alice"));
            assert!(rows
                .iter()
                .any(|row| row.id == builtin::PUBLIC_DOMAIN_ID && row.trust == "builtin"));
            let rows = extensions_list(conn, bob)?;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].id, builtin::PUBLIC_DOMAIN_ID);
            Ok(())
        })
        .expect("extension scope");
    }

    #[test]
    fn builtin_rows_are_seeded_per_tenant_and_toggle_independently() {
        let db = Db::open_in_memory().expect("db");
        let alice = claim(&db, "alice");
        let bob = claim(&db, "bob");
        db.with_conn(|conn| {
            for scope in [alice, bob] {
                let row = extension_get(conn, scope, builtin::PUBLIC_DOMAIN_ID)?
                    .expect("every tenant has the builtin");
                assert!(row.enabled);
            }
            let toggled = extension_set_enabled(conn, alice, builtin::PUBLIC_DOMAIN_ID, false)?;
            assert!(!toggled.enabled);
            assert!(
                extension_get(conn, bob, builtin::PUBLIC_DOMAIN_ID)?
                    .expect("bob row")
                    .enabled,
                "alice disabling her copy must not disable bob's"
            );
            let rows: i64 = conn.query_row(
                "SELECT COUNT(*) FROM extensions WHERE id = ?1",
                [builtin::PUBLIC_DOMAIN_ID],
                |row| row.get(0),
            )?;
            assert_eq!(rows, 2, "the same package id is owned by two tenants");
            Ok(())
        })
        .expect("builtin tenancy");
    }

    #[test]
    fn extension_operations_never_cross_a_tenant() {
        let db = Db::open_in_memory().expect("db");
        let alice = claim(&db, "alice");
        let bob = claim(&db, "bob");
        let id = "app.marquee.alice";
        seed_extension_row(&db, alice.tenant_id, id, "Alice Pack", "code", "{}");
        db.with_conn(|conn| {
            extension_storage_set(conn, alice, id, "cursor", "abc", 128)?;
            extension_insert_log(conn, alice, id, "info", "alice log")?;

            assert!(extension_get(conn, bob, id)?.is_none());
            let error = extension_set_enabled(conn, bob, id, false).expect_err("no toggle");
            assert_eq!(error.code, crate::error::ErrorCode::NotFound);
            let error =
                extension_storage_set(conn, bob, id, "cursor", "x", 128).expect_err("no set");
            assert_eq!(error.code, crate::error::ErrorCode::NotFound);
            let error = extension_storage_get(conn, bob, id, "cursor").expect_err("no get");
            assert_eq!(error.code, crate::error::ErrorCode::NotFound);
            let error = extension_insert_log(conn, bob, id, "info", "x").expect_err("no log");
            assert_eq!(error.code, crate::error::ErrorCode::NotFound);
            let error = extension_list_logs(conn, bob, id, 10).expect_err("no logs");
            assert_eq!(error.code, crate::error::ErrorCode::NotFound);
            let error = extension_remove_community(conn, bob, id).expect_err("no remove");
            assert_eq!(error.code, crate::error::ErrorCode::NotFound);

            // The raw tenant-bound statements answer with no rows as well.
            assert!(crate::db::extensions::get(conn, bob.tenant_id, id)?.is_none());
            assert!(crate::db::extensions::list_logs(conn, bob.tenant_id, id, 10)?.is_empty());
            assert!(
                crate::db::extensions::storage_get(conn, bob.tenant_id, id, "cursor")?.is_none()
            );

            assert!(extension_get(conn, alice, id)?.is_some());
            assert_eq!(
                extension_storage_get(conn, alice, id, "cursor")?.as_deref(),
                Some("abc")
            );
            assert_eq!(extension_list_logs(conn, alice, id, 10)?.len(), 1);
            extension_remove_community(conn, alice, id)?;
            assert!(extension_get(conn, alice, id)?.is_none());
            let storage: i64 = conn.query_row(
                "SELECT COUNT(*) FROM extension_storage WHERE extension_id = ?1",
                [id],
                |row| row.get(0),
            )?;
            assert_eq!(storage, 0, "storage cascades with the removed extension");
            Ok(())
        })
        .expect("extension tenancy");
    }

    #[test]
    fn owner_packs_backfill_once_and_keep_member_flags() {
        let db = Db::open_in_memory().expect("db");
        let alice = claim(&db, "alice");
        let bob = claim(&db, "bob");
        let id = "app.marquee.owner-pack";
        // A row the owner installed before sharing existed.
        seed_extension_row(&db, alice.tenant_id, id, "Owner Pack", "code-v1", "{}");
        db.with_conn(|conn| {
            assert!(extension_get(conn, bob, id)?.is_none());
            assert_eq!(share_owner_packs(conn, None)?, 1);
            let copy = extension_get(conn, bob, id)?.expect("backfilled copy");
            assert!(!copy.enabled, "a backfilled copy starts disabled");
            assert_eq!(copy.code, b"code-v1".to_vec());
            assert!(owner_managed_ids(conn, bob)?.contains(id));
            assert!(owner_managed_ids(conn, alice)?.is_empty());

            // A second startup changes nothing and keeps the member's flag.
            extension_set_enabled(conn, bob, id, true)?;
            assert_eq!(share_owner_packs(conn, None)?, 0);
            assert!(extension_get(conn, bob, id)?.expect("copy").enabled);

            // The maintenance tenant is never a share target.
            assert!(crate::db::extensions::get(conn, MAINTENANCE_TENANT_ID, id)?.is_none());
            Ok(())
        })
        .expect("backfill");
    }

    #[test]
    fn a_member_scope_never_shares_or_unshares() {
        let db = Db::open_in_memory().expect("db");
        let alice = claim(&db, "alice");
        let bob = claim(&db, "bob");
        let owner_id = "app.marquee.owner-pack";
        let member_id = "app.marquee.member-pack";
        seed_extension_row(&db, alice.tenant_id, owner_id, "Owner Pack", "code", "{}");
        seed_extension_row(&db, bob.tenant_id, member_id, "Member Pack", "code", "{}");
        db.with_conn(|conn| {
            share_owner_packs(conn, None)?;
            // A member row is never copied to the owner or anyone else.
            assert_eq!(extension_share_from_owner(conn, bob, member_id)?, 0);
            assert!(extension_get(conn, alice, member_id)?.is_none());
            assert!(owner_managed_ids(conn, bob)?.contains(owner_id));
            assert!(!owner_managed_ids(conn, bob)?.contains(member_id));

            // A member scope that reached the remove path deletes only its own
            // copy; the owner's row stays.
            extension_remove_community(conn, bob, owner_id)?;
            assert!(extension_get(conn, bob, owner_id)?.is_none());
            assert!(extension_get(conn, alice, owner_id)?.is_some());
            Ok(())
        })
        .expect("member scope");
    }

    #[test]
    fn shared_packs_need_exactly_one_owner_tenant() {
        let db = Db::open_in_memory().expect("db");
        db.with_conn(|conn| {
            assert_eq!(owner_tenant_id(conn)?, None);
            assert_eq!(share_owner_packs(conn, None)?, 0);
            Ok(())
        })
        .expect("no owner");
        let alice = claim(&db, "alice");
        let bob = claim(&db, "bob");
        seed_extension_row(
            &db,
            alice.tenant_id,
            "app.marquee.pack",
            "Pack",
            "code",
            "{}",
        );
        db.with_conn(|conn| {
            assert_eq!(owner_tenant_id(conn)?, Some(alice.tenant_id));
            // A second membership makes the owner ambiguous, so nothing is shared.
            conn.execute(
                "INSERT INTO tenant_members (tenant_id, user_id, created_at) VALUES (?1, ?2, 0)",
                rusqlite::params![bob.tenant_id, alice.user_id],
            )?;
            assert_eq!(owner_tenant_id(conn)?, None);
            assert_eq!(share_owner_packs(conn, None)?, 0);
            assert!(extension_get(conn, bob, "app.marquee.pack")?.is_none());
            Ok(())
        })
        .expect("ambiguous owner");
    }

    #[test]
    fn extension_target_from_another_tenant_is_not_found() {
        let db = Db::open_in_memory().expect("db");
        let alice = claim(&db, "alice");
        let bob = claim(&db, "bob");
        seed_extension_row(
            &db,
            alice.tenant_id,
            "app.marquee.alice",
            "Alice Pack",
            "code",
            "{}",
        );
        db.with_conn(|conn| {
            assert!(extension_get(conn, alice, "app.marquee.alice")?.is_some());
            assert!(extension_get(conn, bob, "app.marquee.alice")?.is_none());
            Ok(())
        })
        .expect("cross tenant extension");
    }

    const EXTENSION_CODE_SENTINEL: &str = "CODE_LEAK_SENTINEL";
    const EXTENSION_MANIFEST_SENTINEL: &str = "MANIFEST_LEAK_SENTINEL";
    const EXTENSION_STORAGE_SENTINEL: &str = "STORAGE_LEAK_SENTINEL";

    /// A valid manifest whose homepage carries the manifest-only sentinel.
    fn extension_manifest(id: &str, name: &str) -> String {
        serde_json::json!({
            "id": id,
            "name": name,
            "version": "1.0.0",
            "apiVersion": "1.1",
            "kind": "provider",
            "entry": "index.js",
            "capabilities": ["catalog", "pstream"],
            "metadata": {
                "description": "A sentinel test provider.",
                "homepage": format!("https://example.com/{EXTENSION_MANIFEST_SENTINEL}")
            },
            "availability": { "regions": ["US"] },
            "stream": { "kinds": ["hls"] },
            "legal": { "kind": "third-party-explicit" },
            "permissions": {
                "network": true,
                "mediaOrigins": ["https://media.example.com"],
                "storageKb": 128
            }
        })
        .to_string()
    }

    /// Code that defines the optional embed stage and carries a body sentinel.
    fn extension_code() -> String {
        format!(
            "const marker = \"{EXTENSION_CODE_SENTINEL}\";\n\
             globalThis.marquee = {{ \"pstream.embed\": async () => null }};"
        )
    }

    #[test]
    fn extension_list_returns_derived_fields_without_code_manifest_or_secret() {
        let db = Db::open_in_memory().expect("db");
        let alice = claim(&db, "alice");
        let manifest = extension_manifest("app.marquee.leaky", "Leaky Pack");
        let code = extension_code();
        seed_extension_row(
            &db,
            alice.tenant_id,
            "app.marquee.leaky",
            "Leaky Pack",
            &code,
            &manifest,
        );
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO extension_storage
                   (tenant_id, extension_id, key, value, value_bytes, updated_at)
                 VALUES (?1, 'app.marquee.leaky', 'blob', ?2, ?3, 0)",
                rusqlite::params![
                    alice.tenant_id,
                    EXTENSION_STORAGE_SENTINEL.as_bytes(),
                    EXTENSION_STORAGE_SENTINEL.len() as i64
                ],
            )?;
            Ok(())
        })
        .expect("seed storage");

        db.with_conn(|conn| {
            let rows = extensions_list(conn, alice)?;
            assert_eq!(rows.len(), 2, "the seeded builtin plus the leaky package");
            let rows = rows
                .into_iter()
                .filter(|row| row.id == "app.marquee.leaky")
                .collect::<Vec<_>>();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].code_text()?, code, "the real code is read");
            assert_eq!(rows[0].manifest_json, manifest, "the real manifest is read");
            let items = rows
                .iter()
                .map(crate::ext::service::info_from_row)
                .collect::<Vec<_>>();
            assert_eq!(items.len(), 1);
            let item = &items[0];
            assert_eq!(item.id, "app.marquee.leaky");
            assert_eq!(item.name, "Leaky Pack");
            assert!(item.enabled);
            assert_eq!(item.trust, "community");
            assert_eq!(item.code_sha256, "sha256-safe");
            assert_eq!(
                item.capabilities,
                vec!["catalog".to_string(), "pstream".to_string()]
            );
            assert_eq!(item.legal_kind, "third-party-explicit");
            assert_eq!(item.description, "A sentinel test provider.");
            assert!(
                item.embed_resolver,
                "pstream.embed in code defines the embed resolver"
            );

            let json = serde_json::to_string(&items)?;
            for sentinel in [
                EXTENSION_CODE_SENTINEL,
                EXTENSION_MANIFEST_SENTINEL,
                EXTENSION_STORAGE_SENTINEL,
            ] {
                assert!(
                    !json.contains(sentinel),
                    "the extension list leaked {sentinel}: {json}"
                );
            }
            let parsed: serde_json::Value = serde_json::from_str(&json)?;
            let object = parsed[0].as_object().expect("extension object");
            assert!(!object.contains_key("code"), "no code key: {json}");
            assert!(
                !object.contains_key("manifestJson"),
                "no manifestJson key: {json}"
            );
            let lower = json.to_ascii_lowercase();
            for pattern in [
                "bearer ",
                "authorization",
                "token=",
                "api_key",
                "access_token",
                "refresh_token",
                "secret",
            ] {
                assert!(
                    !lower.contains(pattern),
                    "the extension list matched token pattern {pattern}: {json}"
                );
            }
            Ok(())
        })
        .expect("safe extension list");
    }
}
