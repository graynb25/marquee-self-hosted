use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rusqlite::Connection;

use crate::error::{AppError, AppResult};
use crate::profiling;

pub mod anime_map;
pub mod cache;
pub mod catalog;
pub mod extensions;
pub mod library;
pub mod media;
pub mod migrations;
pub mod scoped;
pub mod settings;
pub mod stremio;

/// A single connection serialized by a mutex.
///
/// The v1 workload is small, local and short-lived. A writer actor plus a read
/// pool buys little before images, jobs and sync exist, and two connections can
/// surprise us with SQLITE_BUSY. Every public command still runs this work on
/// `spawn_blocking`, so the UI thread never touches SQLite. The mutex is never
/// held across an await. Swap in a pool behind the same methods when reads grow.
#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
    schema_version: i64,
}

impl Db {
    pub fn open(path: &Path) -> AppResult<Self> {
        let conn = Connection::open(path)?;
        Self::from_connection(conn)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> AppResult<Self> {
        let conn = Connection::open_in_memory()?;
        Self::from_connection(conn)
    }

    fn from_connection(mut conn: Connection) -> AppResult<Self> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = NORMAL;
             PRAGMA temp_store = MEMORY;",
        )?;
        let schema_version = migrations::migrate(&mut conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            schema_version,
        })
    }

    pub fn schema_version(&self) -> i64 {
        self.schema_version
    }

    /// Run a blocking database closure off the async command thread.
    pub async fn run<T, F>(&self, operation: F) -> AppResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> AppResult<T> + Send + 'static,
    {
        let db = self.clone();
        let Some(queued) = profiling::timer() else {
            return tokio::task::spawn_blocking(move || db.with_conn(operation))
                .await
                .map_err(|_| {
                    AppError::internal("The local database worker stopped unexpectedly.")
                })?;
        };
        let result = tokio::task::spawn_blocking(move || {
            db.with_conn(|conn| {
                let wait = queued.elapsed();
                let started = Instant::now();
                let result = operation(conn);
                profiling::observe(&profiling::registry::DB_WAIT, &[], wait.as_secs_f64());
                profiling::observe(
                    &profiling::registry::DB_EXEC,
                    &[],
                    started.elapsed().as_secs_f64(),
                );
                result
            })
        })
        .await;
        profiling::note(profiling::Phase::Db, queued.elapsed());
        result.map_err(|_| AppError::internal("The local database worker stopped unexpectedly."))?
    }

    /// Synchronous access for setup and tests. Never call this from a command.
    pub fn with_conn<T, F>(&self, operation: F) -> AppResult<T>
    where
        F: FnOnce(&mut Connection) -> AppResult<T>,
    {
        let mut guard = self
            .conn
            .lock()
            .map_err(|_| AppError::internal("The local database lock is unavailable."))?;
        operation(&mut guard)
    }
}

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs() as i64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_in_memory_with_foreign_keys_and_version() {
        let db = Db::open_in_memory().expect("db opens");
        assert_eq!(db.schema_version(), migrations::latest_version());
        db.with_conn(|conn| {
            let foreign_keys: i64 = conn.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
            assert_eq!(foreign_keys, 1);
            let busy_timeout: i64 = conn.query_row("PRAGMA busy_timeout", [], |row| row.get(0))?;
            assert_eq!(busy_timeout, 5000);
            Ok(())
        })
        .expect("pragmas are set");
    }
}
