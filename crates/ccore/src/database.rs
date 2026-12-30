//! SQLite database opener.
//!
//! What this module does:
//! - Opens ONLY `paths::db_path()` (`~/.local/share/termul/state.db` or `TERMUL_DB`)
//!   with a `0o700` parent directory and `0o600` file permissions.
//! - Configures `busy_timeout = 5s`, WAL mode, and foreign key enforcement.
//! - Provides an in-memory SQLite opener for unit tests.
//!
//! What this module refuses to do:
//! - In production builds, does not accept arbitrary database paths from callers.
//!   (`open_database_for_test` is compiled only under `cfg(test)` or feature `testing`.)

use crate::paths;
use crate::policy;
use anyhow::{Context, Result};
use rusqlite::Connection;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;
use tracing::warn;

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

fn configure_connection(conn: &Connection) -> Result<()> {
    conn.busy_timeout(BUSY_TIMEOUT)
        .context("failed to configure sqlite busy_timeout")?;
    conn.execute_batch(
        r#"
        PRAGMA journal_mode = WAL;
        PRAGMA foreign_keys = ON;
        PRAGMA synchronous = NORMAL;
        PRAGMA cache_size = -256;
        PRAGMA wal_autocheckpoint = 100;
        "#,
    )?;
    Ok(())
}

fn open_file_private(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            paths::ensure_dir_mode(parent, policy::PRIVATE_DIR_MODE)
                .with_context(|| format!("failed to create db dir {}", parent.display()))?;
        }
    }

    let conn = Connection::open(path)
        .with_context(|| format!("failed to open sqlite db {}", path.display()))?;

    let perm = std::fs::Permissions::from_mode(policy::PRIVATE_FILE_MODE);
    if let Err(err) = std::fs::set_permissions(path, perm) {
        warn!(
            "failed to set 0600 permissions on {}: {err}",
            path.display()
        );
    }

    configure_connection(&conn)?;
    Ok(conn)
}

/// Opens (or creates) `termul`'s state database at `paths::db_path()`.
pub fn open_state_database() -> Result<Connection> {
    open_file_private(&paths::db_path())
}

/// Opens a fresh in-memory SQLite database (no filesystem access).
pub fn open_in_memory_database() -> Result<Connection> {
    let conn = Connection::open_in_memory()?;
    configure_connection(&conn)?;
    Ok(conn)
}

/// Opens a SQLite database at an arbitrary path.
/// Compiled ONLY for tests (`cfg(test)` or `--features testing`).
#[cfg(any(test, feature = "testing"))]
pub fn open_database_for_test(path: &Path) -> Result<Connection> {
    open_file_private(path)
}
