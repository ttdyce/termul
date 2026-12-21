pub mod scrollback;

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use termul_core::{
    now_unix_secs, Axis, BlueprintNode, FavoriteBlueprint, FavoriteId, SplitId, SplitLeaf,
    SplitNode, SshContext, Tab, TabId, TabLifecycle, Window, WindowId,
};
use tracing::warn;

pub use scrollback::{SavedCell, SavedLine, ScrollbackSnapshot, MAX_SCROLLBACK_RAW_BYTES};

/// Current SQLite schema version tracked in `PRAGMA user_version`.
pub const SCHEMA_VERSION: i32 = 1;

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

fn sanitize_ratio(ratio: f32) -> f32 {
    if ratio.is_finite() {
        ratio.clamp(0.1, 0.9)
    } else {
        0.5
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum LayoutTopology {
    Branch {
        axis: Axis,
        ratio: f32,
        first: Box<LayoutTopology>,
        second: Box<LayoutTopology>,
    },
    Leaf {
        id: SplitId,
    },
}

impl LayoutTopology {
    fn from_split_node(node: &SplitNode) -> Self {
        match node {
            SplitNode::Branch {
                axis,
                ratio,
                first,
                second,
            } => Self::Branch {
                axis: *axis,
                ratio: sanitize_ratio(*ratio),
                first: Box::new(Self::from_split_node(first)),
                second: Box::new(Self::from_split_node(second)),
            },
            SplitNode::Leaf(leaf) => Self::Leaf {
                id: leaf.id.clone(),
            },
        }
    }

    fn hydrate(&self, leaves: &HashMap<SplitId, SplitLeaf>) -> SplitNode {
        match self {
            LayoutTopology::Branch {
                axis,
                ratio,
                first,
                second,
            } => SplitNode::Branch {
                axis: *axis,
                ratio: sanitize_ratio(*ratio),
                first: Box::new(first.hydrate(leaves)),
                second: Box::new(second.hydrate(leaves)),
            },
            LayoutTopology::Leaf { id } => {
                let leaf = leaves
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| SplitLeaf::new(id.clone(), PathBuf::from("/")));
                SplitNode::Leaf(leaf)
            }
        }
    }
}

#[derive(Debug, Default)]
pub struct PersistedState {
    pub windows: Vec<Window>,
    pub tabs: Vec<(WindowId, Tab)>,
    pub favorites: Vec<FavoriteBlueprint>,
}

/// SQLite WAL persistence layer for windows, tabs, BSP splits, favorites, and zstd scrollback.
pub struct Store {
    conn: Connection,
}

impl Store {
    /// Opens (or creates) the SQLite database at `path`, configuring `busy_timeout`,
    /// restrictive permissions (`0700` dir / `0600` DB), WAL mode, and schema migrations.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            termul_core::paths::ensure_dir_mode(parent, 0o700)
                .with_context(|| format!("failed to create db dir {}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open sqlite db {}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Err(err) =
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            {
                warn!(
                    "failed to set 0600 permissions on {}: {err}",
                    path.display()
                );
            }
        }
        conn.busy_timeout(BUSY_TIMEOUT)
            .context("failed to configure sqlite busy_timeout")?;
        let mut store = Self { conn };
        store.init_schema()?;
        Ok(store)
    }

    /// Opens an in-memory SQLite database (for unit tests).
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        let mut store = Self { conn };
        store.init_schema()?;
        Ok(store)
    }

    fn init_schema(&mut self) -> Result<()> {
        self.conn.execute_batch(
            r#"
            PRAGMA journal_mode = WAL;
            PRAGMA foreign_keys = ON;
            PRAGMA synchronous = NORMAL;
            PRAGMA cache_size = -256;
            PRAGMA wal_autocheckpoint = 100;
            "#,
        )?;

        let current_version = self.schema_version()?;
        if current_version > SCHEMA_VERSION {
            anyhow::bail!(
                "database schema version {current_version} is newer than supported version {SCHEMA_VERSION}"
            );
        }

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS windows (
                id          TEXT PRIMARY KEY,
                name        TEXT NOT NULL UNIQUE,
                active_tab  TEXT,
                position    INTEGER NOT NULL,
                updated_at  INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS favorites (
                id              TEXT PRIMARY KEY,
                name            TEXT NOT NULL UNIQUE,
                layout_json     TEXT NOT NULL,
                created_at      INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS tabs (
                id              TEXT PRIMARY KEY,
                window_id       TEXT NOT NULL REFERENCES windows(id) ON DELETE CASCADE,
                title_override  TEXT,
                pinned          INTEGER NOT NULL DEFAULT 0,
                favorite_id     TEXT REFERENCES favorites(id) ON DELETE SET NULL,
                lifecycle       TEXT NOT NULL CHECK (lifecycle IN ('active', 'warm_archived', 'cold_archived')),
                layout_json     TEXT NOT NULL,
                focused_split   TEXT NOT NULL,
                position        INTEGER NOT NULL,
                last_focused_at INTEGER NOT NULL,
                last_output_at  INTEGER NOT NULL,
                archived_at     INTEGER
            );

            CREATE TABLE IF NOT EXISTS splits (
                id                    TEXT PRIMARY KEY,
                tab_id                TEXT NOT NULL REFERENCES tabs(id) ON DELETE CASCADE,
                cwd                   TEXT NOT NULL,
                process_name          TEXT NOT NULL DEFAULT '',
                ssh_context_json      TEXT,
                scrollback_zstd       BLOB,
                scrollback_lines      INTEGER NOT NULL DEFAULT 0,
                updated_at            INTEGER NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_tabs_archive_ttl ON tabs(lifecycle, archived_at)
                WHERE lifecycle = 'cold_archived';
            "#,
        )?;
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        tx.commit()?;
        Ok(())
    }

    pub fn journal_mode(&self) -> Result<String> {
        let mode: String = self
            .conn
            .query_row("PRAGMA journal_mode;", [], |r| r.get(0))?;
        Ok(mode)
    }

    pub fn schema_version(&self) -> Result<i32> {
        let ver: i32 = self
            .conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))?;
        Ok(ver)
    }

    fn with_savepoint<T>(
        &self,
        name: &str,
        f: impl FnOnce(&Connection) -> Result<T>,
    ) -> Result<T> {
        self.conn.execute_batch(&format!("SAVEPOINT {name};"))?;
        match f(&self.conn) {
            Ok(val) => {
                self.conn
                    .execute_batch(&format!("RELEASE SAVEPOINT {name};"))?;
                Ok(val)
            }
            Err(err) => {
                let _ = self.conn.execute_batch(&format!(
                    "ROLLBACK TO SAVEPOINT {name}; RELEASE SAVEPOINT {name};"
                ));
                Err(err)
            }
        }
    }

    /// Upserts a window row, reconciling any `UNIQUE(name)` conflict from a stale window ID.
    pub fn upsert_window(&self, window: &Window, position: usize) -> Result<()> {
        let now = now_unix_secs();
        self.with_savepoint("sp_upsert_window", |conn| {
            conn.execute(
                "DELETE FROM windows WHERE name = ?1 AND id != ?2",
                params![window.name, window.id.as_str()],
            )?;
            conn.execute(
                r#"
                INSERT INTO windows (id, name, active_tab, position, updated_at)
                VALUES (?1, ?2, ?3, ?4, ?5)
                ON CONFLICT(id) DO UPDATE SET
                    name = excluded.name,
                    active_tab = excluded.active_tab,
                    position = excluded.position,
                    updated_at = excluded.updated_at
                "#,
                params![
                    window.id.as_str(),
                    window.name,
                    window.active_tab.as_str(),
                    position as i64,
                    now
                ],
            )?;
            Ok(())
        })
    }

    pub fn delete_window(&self, window_id: &WindowId) -> Result<()> {
        self.conn
            .execute("DELETE FROM windows WHERE id = ?1", params![window_id.as_str()])?;
        Ok(())
    }

    /// Clears all persisted windows, tabs, and splits (while preserving saved favorites).
    /// Useful when starting cleanly with `restore_on_reboot = false`.
    pub fn clear_windows_and_tabs(&mut self) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM windows", [])?;
        tx.commit()?;
        Ok(())
    }

    pub fn upsert_tab_and_splits(
        &mut self,
        window_id: &WindowId,
        tab: &Tab,
        position: usize,
    ) -> Result<()> {
        let now = now_unix_secs();
        let topology = LayoutTopology::from_split_node(&tab.root);
        let layout_json = serde_json::to_string(&topology)?;
        let (lifecycle_str, archived_at) = match tab.lifecycle {
            TabLifecycle::Active => ("active", None),
            TabLifecycle::WarmArchived { archived_at } => ("warm_archived", Some(archived_at)),
            TabLifecycle::ColdArchived { archived_at } => ("cold_archived", Some(archived_at)),
        };
        let leaves = tab.root.leaves();

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            r#"
            INSERT INTO tabs (
                id, window_id, title_override, pinned, favorite_id,
                lifecycle, layout_json, focused_split, position,
                last_focused_at, last_output_at, archived_at
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
            ON CONFLICT(id) DO UPDATE SET
                window_id = excluded.window_id,
                title_override = excluded.title_override,
                pinned = excluded.pinned,
                favorite_id = excluded.favorite_id,
                lifecycle = excluded.lifecycle,
                layout_json = excluded.layout_json,
                focused_split = excluded.focused_split,
                position = excluded.position,
                last_focused_at = excluded.last_focused_at,
                last_output_at = excluded.last_output_at,
                archived_at = excluded.archived_at
            "#,
            params![
                tab.id.as_str(),
                window_id.as_str(),
                tab.title_override,
                if tab.pinned { 1i64 } else { 0i64 },
                tab.favorite_id.as_ref().map(|f| f.as_str()),
                lifecycle_str,
                layout_json,
                tab.focused_split.as_str(),
                position as i64,
                tab.last_focused_at,
                tab.last_output_at,
                archived_at
            ],
        )?;

        let mut active_ids = Vec::with_capacity(leaves.len());
        for leaf in leaves {
            active_ids.push(leaf.id.as_str().to_string());
            let ssh_json = leaf
                .ssh
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?;
            tx.execute(
                r#"
                INSERT INTO splits (id, tab_id, cwd, process_name, ssh_context_json, updated_at)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                ON CONFLICT(id) DO UPDATE SET
                    tab_id = excluded.tab_id,
                    cwd = excluded.cwd,
                    process_name = excluded.process_name,
                    ssh_context_json = excluded.ssh_context_json,
                    updated_at = excluded.updated_at
                "#,
                params![
                    leaf.id.as_str(),
                    tab.id.as_str(),
                    leaf.cwd.to_string_lossy().as_ref(),
                    leaf.process_name,
                    ssh_json,
                    now
                ],
            )?;
        }

        // Remove splits that were closed from this tab.
        let mut stmt = tx.prepare("SELECT id FROM splits WHERE tab_id = ?1")?;
        let existing_ids: Vec<String> = stmt
            .query_map(params![tab.id.as_str()], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);

        for existing in existing_ids {
            if !active_ids.iter().any(|id| id == &existing) {
                tx.execute("DELETE FROM splits WHERE id = ?1", params![existing])?;
            }
        }

        tx.commit()?;
        Ok(())
    }

    pub fn update_tab_positions(&mut self, tab_ids: &[TabId]) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (pos, id) in tab_ids.iter().enumerate() {
            tx.execute(
                "UPDATE tabs SET position = ?1 WHERE id = ?2",
                params![pos as i64, id.as_str()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn delete_tab(&self, tab_id: &TabId) -> Result<()> {
        self.conn
            .execute("DELETE FROM tabs WHERE id = ?1", params![tab_id.as_str()])?;
        Ok(())
    }

    /// Upserts a favorite blueprint, reconciling any `UNIQUE(name)` conflict from a stale ID.
    pub fn upsert_favorite(&self, fav: &FavoriteBlueprint) -> Result<()> {
        let layout_json = serde_json::to_string(&fav.layout)?;
        self.with_savepoint("sp_upsert_favorite", |conn| {
            conn.execute(
                "DELETE FROM favorites WHERE name = ?1 AND id != ?2",
                params![fav.name, fav.id.as_str()],
            )?;
            conn.execute(
                r#"
                INSERT INTO favorites (id, name, layout_json, created_at)
                VALUES (?1, ?2, ?3, ?4)
                ON CONFLICT(id) DO UPDATE SET
                    name = excluded.name,
                    layout_json = excluded.layout_json
                "#,
                params![fav.id.as_str(), fav.name, layout_json, fav.created_at],
            )?;
            Ok(())
        })
    }

    pub fn delete_favorite(&self, fav_id: &FavoriteId) -> Result<()> {
        self.conn
            .execute("DELETE FROM favorites WHERE id = ?1", params![fav_id.as_str()])?;
        Ok(())
    }

    /// Persists compressed scrollback for `split_id`. Returns `Ok(true)` if the split row
    /// existed and was updated, or `Ok(false)` (with a warning) if no matching split row exists.
    pub fn save_split_scrollback(
        &self,
        split_id: &SplitId,
        snapshot: &ScrollbackSnapshot,
    ) -> Result<bool> {
        let compressed = snapshot.compress()?;
        let lines = snapshot.line_count() as i64;
        let now = now_unix_secs();
        let updated = self.conn.execute(
            r#"
            UPDATE splits
            SET scrollback_zstd = ?1,
                scrollback_lines = ?2,
                updated_at = ?3
            WHERE id = ?4
            "#,
            params![compressed, lines, now, split_id.as_str()],
        )?;
        if updated == 0 {
            warn!(
                "save_split_scrollback: split {} not found in database; scrollback dropped",
                split_id
            );
            return Ok(false);
        }
        Ok(true)
    }

    /// Loads and decompresses scrollback for `split_id`. Corrupted blobs are logged and
    /// recovered as `Ok(None)` so hydration never gets permanently wedged.
    pub fn load_split_scrollback(&self, split_id: &SplitId) -> Result<Option<ScrollbackSnapshot>> {
        let blob: Option<Option<Vec<u8>>> = self
            .conn
            .query_row(
                "SELECT scrollback_zstd FROM splits WHERE id = ?1",
                params![split_id.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        match blob.flatten() {
            Some(bytes) if !bytes.is_empty() => match ScrollbackSnapshot::decompress(&bytes) {
                Ok(snap) => Ok(Some(snap)),
                Err(err) => {
                    warn!(
                        "corrupted scrollback blob for split {}: {err}; ignoring",
                        split_id
                    );
                    Ok(None)
                }
            },
            _ => Ok(None),
        }
    }

    /// Loads all persisted favorites, windows, tabs, and split metadata inside a consistent
    /// read transaction, recovering gracefully from individual corrupted JSON rows.
    pub fn load_all(&self) -> Result<PersistedState> {
        let tx = self.conn.unchecked_transaction()?;
        let mut state = PersistedState::default();

        // 1. Favorites
        {
            let mut stmt = tx.prepare(
                "SELECT id, name, layout_json, created_at FROM favorites ORDER BY created_at ASC",
            )?;
            let rows = stmt.query_map([], |row| {
                let id: String = row.get(0)?;
                let name: String = row.get(1)?;
                let layout_json: String = row.get(2)?;
                let created_at: i64 = row.get(3)?;
                Ok((id, name, layout_json, created_at))
            })?;
            for row in rows {
                let (id, name, layout_json, created_at) = row?;
                let layout: BlueprintNode = match serde_json::from_str(&layout_json) {
                    Ok(bp) => bp,
                    Err(err) => {
                        warn!(
                            "skipping corrupted favorite {id} ({name}): invalid layout_json: {err}"
                        );
                        continue;
                    }
                };
                state.favorites.push(FavoriteBlueprint {
                    id: FavoriteId::from(id),
                    name,
                    layout,
                    created_at,
                });
            }
        }

        // 2. Splits indexed by tab_id
        let mut splits_by_tab: HashMap<String, HashMap<SplitId, SplitLeaf>> = HashMap::new();
        {
            let mut stmt = tx.prepare(
                "SELECT id, tab_id, cwd, process_name, ssh_context_json FROM splits",
            )?;
            let rows = stmt.query_map([], |row| {
                let id: String = row.get(0)?;
                let tab_id: String = row.get(1)?;
                let cwd: String = row.get(2)?;
                let process_name: String = row.get(3)?;
                let ssh_json: Option<String> = row.get(4)?;
                Ok((id, tab_id, cwd, process_name, ssh_json))
            })?;
            for row in rows {
                let (id, tab_id, cwd, process_name, ssh_json) = row?;
                let ssh: Option<SshContext> = match ssh_json.as_deref() {
                    Some(raw) => match serde_json::from_str(raw) {
                        Ok(ctx) => Some(ctx),
                        Err(err) => {
                            warn!(
                                "clearing corrupted ssh_context_json for split {id}: {err}"
                            );
                            None
                        }
                    },
                    None => None,
                };
                let split_id = SplitId::from(id);
                let leaf = SplitLeaf {
                    id: split_id.clone(),
                    cwd: PathBuf::from(cwd),
                    process_name,
                    ssh,
                    pty_id: None,
                    pending_reconnect_cmd: None,
                    pane_title: None,
                };
                splits_by_tab
                    .entry(tab_id)
                    .or_default()
                    .insert(split_id, leaf);
            }
        }

        // 3. Tabs
        let mut active_tabs_by_window: HashMap<String, Vec<TabId>> = HashMap::new();
        {
            let mut stmt = tx.prepare(
                r#"
                SELECT id, window_id, title_override, pinned, favorite_id,
                       lifecycle, layout_json, focused_split, last_focused_at,
                       last_output_at, archived_at
                FROM tabs
                ORDER BY position ASC
                "#,
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, i64>(8)?,
                    row.get::<_, i64>(9)?,
                    row.get::<_, Option<i64>>(10)?,
                ))
            })?;

            for row in rows {
                let (
                    id,
                    window_id,
                    title_override,
                    pinned_int,
                    favorite_id,
                    lifecycle_str,
                    layout_json,
                    focused_split_raw,
                    last_focused_at,
                    last_output_at,
                    archived_at,
                ) = row?;

                let topology: LayoutTopology = match serde_json::from_str(&layout_json) {
                    Ok(t) => t,
                    Err(err) => {
                        warn!("skipping corrupted tab {id}: invalid layout_json: {err}");
                        continue;
                    }
                };
                let leaf_map = splits_by_tab.remove(&id).unwrap_or_default();
                let root = topology.hydrate(&leaf_map);

                let candidate_focus = SplitId::from(focused_split_raw);
                let focused_split = if root.contains_leaf(&candidate_focus) {
                    candidate_focus
                } else {
                    warn!(
                        "tab {id} had invalid focused_split {candidate_focus}; falling back to first leaf"
                    );
                    root.first_leaf_id()
                };

                let lifecycle = match lifecycle_str.as_str() {
                    "warm_archived" => TabLifecycle::WarmArchived {
                        archived_at: archived_at.unwrap_or(last_focused_at),
                    },
                    "cold_archived" => TabLifecycle::ColdArchived {
                        archived_at: archived_at.unwrap_or(last_focused_at),
                    },
                    _ => TabLifecycle::Active,
                };

                let tab_id = TabId::from(id);
                if lifecycle == TabLifecycle::Active {
                    active_tabs_by_window
                        .entry(window_id.clone())
                        .or_default()
                        .push(tab_id.clone());
                }

                let tab = Tab {
                    id: tab_id,
                    title_override,
                    pinned: pinned_int != 0,
                    favorite_id: favorite_id.map(FavoriteId::from),
                    lifecycle,
                    root,
                    focused_split,
                    zoomed_split: None,
                    last_focused_at,
                    last_output_at,
                };
                state.tabs.push((WindowId::from(window_id), tab));
            }
        }

        // 4. Windows
        {
            let mut stmt =
                tx.prepare("SELECT id, name, active_tab FROM windows ORDER BY position ASC")?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })?;
            for row in rows {
                let (id, name, active_tab_opt) = row?;
                let tabs = active_tabs_by_window.remove(&id).unwrap_or_default();
                let active_tab = active_tab_opt
                    .map(TabId::from)
                    .filter(|t| tabs.contains(t))
                    .or_else(|| tabs.first().cloned())
                    .unwrap_or_default();
                state.windows.push(Window {
                    id: WindowId::from(id),
                    name,
                    active_tab,
                    tabs,
                });
            }
        }

        // Read-only transaction rolls back cleanly on drop (or commit).
        tx.commit()?;
        Ok(state)
    }

    /// Runs the retention sweeper against the current Unix timestamp.
    pub fn sweep_expired_cold_archives(&self, retention_secs: i64) -> Result<usize> {
        self.sweep_expired_cold_archives_at(now_unix_secs(), retention_secs)
    }

    /// Deletes ColdArchived non-favorite unpinned tabs whose `archived_at` is older than
    /// `now_ts - retention_secs`. Rejects negative `retention_secs` to prevent wiping archives.
    pub fn sweep_expired_cold_archives_at(
        &self,
        now_ts: i64,
        retention_secs: i64,
    ) -> Result<usize> {
        if retention_secs < 0 {
            warn!(
                "sweep_expired_cold_archives_at called with negative retention_secs ({retention_secs}); skipping sweep"
            );
            return Ok(0);
        }
        let cutoff = now_ts.saturating_sub(retention_secs);
        let deleted = self.conn.execute(
            r#"
            DELETE FROM tabs
            WHERE lifecycle = 'cold_archived'
              AND pinned = 0
              AND favorite_id IS NULL
              AND archived_at < ?1
            "#,
            params![cutoff],
        )?;
        Ok(deleted)
    }

    pub fn split_row_count(&self) -> Result<usize> {
        let cnt: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM splits", [], |r| r.get(0))?;
        Ok(cnt as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use termul_proto::{CellColor, FLAG_BOLD};

    fn make_tab(
        id: &str,
        split_id: &str,
        pinned: bool,
        fav_id: Option<FavoriteId>,
        lifecycle: TabLifecycle,
    ) -> Tab {
        Tab {
            id: TabId::from(id),
            title_override: None,
            pinned,
            favorite_id: fav_id,
            lifecycle,
            root: SplitNode::Leaf(SplitLeaf::new(
                SplitId::from(split_id),
                PathBuf::from("/tmp"),
            )),
            focused_split: SplitId::from(split_id),
            zoomed_split: None,
            last_focused_at: 1000,
            last_output_at: 1000,
        }
    }

    #[test]
    fn persistence_roundtrip_and_scrollback() {
        let dir = std::env::temp_dir().join(format!("termul-store-test-{}", WindowId::new()));
        let _ = std::fs::remove_dir_all(&dir);
        let db_file = dir.join("state.db");
        let mut store = Store::open(&db_file).unwrap();
        assert_eq!(store.journal_mode().unwrap().to_lowercase(), "wal");
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        let busy_ms: i64 = store
            .conn
            .query_row("PRAGMA busy_timeout;", [], |r| r.get(0))
            .unwrap();
        assert_eq!(busy_ms, 5000);

        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let dir_mode = std::fs::symlink_metadata(&dir).unwrap().mode() & 0o777;
            let db_mode = std::fs::symlink_metadata(&db_file).unwrap().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(db_mode, 0o600);
        }

        let fav = FavoriteBlueprint {
            id: FavoriteId::from("fav1"),
            name: "dev".to_string(),
            layout: BlueprintNode::Leaf {
                cwd: PathBuf::from("/tmp"),
                startup_cmd: Some(vec!["ssh".into(), "prod-db".into()]),
            },
            created_at: 500,
        };
        store.upsert_favorite(&fav).unwrap();

        let win = Window {
            id: WindowId::from("w1"),
            name: "main".to_string(),
            active_tab: TabId::from("t1"),
            tabs: vec![TabId::from("t1")],
        };
        store.upsert_window(&win, 0).unwrap();

        let mut tab = make_tab("t1", "s1", true, Some(fav.id.clone()), TabLifecycle::Active);
        if let SplitNode::Leaf(ref mut leaf) = tab.root {
            leaf.ssh = Some(SshContext {
                alias: "prod-db".into(),
                user: None,
                jump_host: None,
                raw_command: vec!["ssh".into(), "prod-db".into()],
            });
        }
        store.upsert_tab_and_splits(&win.id, &tab, 0).unwrap();

        let snap = ScrollbackSnapshot {
            cols: 80,
            lines: vec![SavedLine {
                cells: vec![SavedCell {
                    ch: 'Z',
                    fg: CellColor::Rgb(1, 2, 3),
                    bg: CellColor::Default,
                    flags: FLAG_BOLD,
                }],
            }],
        };
        assert!(store
            .save_split_scrollback(&SplitId::from("s1"), &snap)
            .unwrap());
        assert!(!store
            .save_split_scrollback(&SplitId::from("nonexistent"), &snap)
            .unwrap());

        let loaded = store.load_all().unwrap();
        assert_eq!(loaded.windows.len(), 1);
        assert_eq!(loaded.tabs.len(), 1);
        assert_eq!(loaded.favorites.len(), 1);
        assert_eq!(
            loaded.tabs[0].1.root.leaves()[0]
                .ssh
                .as_ref()
                .map(|s| s.alias.as_str()),
            Some("prod-db")
        );
        let loaded_snap = store
            .load_split_scrollback(&SplitId::from("s1"))
            .unwrap()
            .unwrap();
        assert_eq!(loaded_snap, snap);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn retention_sweeper_respects_pin_warm_and_favorite_guards() {
        let mut store = Store::open_in_memory().unwrap();
        let fav = FavoriteBlueprint {
            id: FavoriteId::from("fav1"),
            name: "fav".to_string(),
            layout: BlueprintNode::Leaf {
                cwd: PathBuf::from("/tmp"),
                startup_cmd: None,
            },
            created_at: 100,
        };
        store.upsert_favorite(&fav).unwrap();

        let win = Window {
            id: WindowId::from("w1"),
            name: "main".to_string(),
            active_tab: TabId::from("t_active"),
            tabs: vec![TabId::from("t_active")],
        };
        store.upsert_window(&win, 0).unwrap();

        let now = 2_000_000i64;
        let old_ts = now - 20 * 86400; // 20 days ago
        let fresh_ts = now - 2 * 86400; // 2 days ago

        // 1. Expired cold, unpinned, non-favorite -> MUST BE DELETED
        store
            .upsert_tab_and_splits(
                &win.id,
                &make_tab(
                    "t_expired_cold",
                    "s_expired_cold",
                    false,
                    None,
                    TabLifecycle::ColdArchived {
                        archived_at: old_ts,
                    },
                ),
                0,
            )
            .unwrap();

        // 2. Fresh cold -> MUST STAY
        store
            .upsert_tab_and_splits(
                &win.id,
                &make_tab(
                    "t_fresh_cold",
                    "s_fresh_cold",
                    false,
                    None,
                    TabLifecycle::ColdArchived {
                        archived_at: fresh_ts,
                    },
                ),
                1,
            )
            .unwrap();

        // 3. Old cold BUT pinned -> MUST STAY
        store
            .upsert_tab_and_splits(
                &win.id,
                &make_tab(
                    "t_pinned_cold",
                    "s_pinned_cold",
                    true,
                    None,
                    TabLifecycle::ColdArchived {
                        archived_at: old_ts,
                    },
                ),
                2,
            )
            .unwrap();

        // 4. Old cold BUT favorite -> MUST STAY
        store
            .upsert_tab_and_splits(
                &win.id,
                &make_tab(
                    "t_fav_cold",
                    "s_fav_cold",
                    false,
                    Some(fav.id.clone()),
                    TabLifecycle::ColdArchived {
                        archived_at: old_ts,
                    },
                ),
                3,
            )
            .unwrap();

        // 5. Old warm -> MUST STAY
        store
            .upsert_tab_and_splits(
                &win.id,
                &make_tab(
                    "t_old_warm",
                    "s_old_warm",
                    false,
                    None,
                    TabLifecycle::WarmArchived {
                        archived_at: old_ts,
                    },
                ),
                4,
            )
            .unwrap();

        // 6. Active tab -> MUST STAY
        store
            .upsert_tab_and_splits(
                &win.id,
                &make_tab("t_active", "s_active", false, None, TabLifecycle::Active),
                5,
            )
            .unwrap();

        assert_eq!(store.split_row_count().unwrap(), 6);

        // Negative retention_secs must be rejected without deleting anything.
        assert_eq!(store.sweep_expired_cold_archives_at(now, -1).unwrap(), 0);
        assert_eq!(store.split_row_count().unwrap(), 6);

        let deleted = store
            .sweep_expired_cold_archives_at(now, 14 * 86400)
            .unwrap();
        assert_eq!(deleted, 1);
        // Cascade deletes orphaned split row too
        assert_eq!(store.split_row_count().unwrap(), 5);

        let loaded = store.load_all().unwrap();
        let ids: Vec<_> = loaded.tabs.iter().map(|(_, t)| t.id.as_str()).collect();
        assert!(!ids.contains(&"t_expired_cold"));
        assert!(ids.contains(&"t_fresh_cold"));
        assert!(ids.contains(&"t_pinned_cold"));
        assert!(ids.contains(&"t_fav_cold"));
        assert!(ids.contains(&"t_old_warm"));
        assert!(ids.contains(&"t_active"));
    }

    #[test]
    fn recovers_corrupted_rows_scrollback_and_unique_name_conflicts() {
        let mut store = Store::open_in_memory().unwrap();

        let win1 = Window {
            id: WindowId::from("w1"),
            name: "main".into(),
            active_tab: TabId::from("t_good"),
            tabs: vec![TabId::from("t_good")],
        };
        store.upsert_window(&win1, 0).unwrap();

        // New window ID reusing existing UNIQUE name `"main"` succeeds without constraint failure.
        let win2 = Window {
            id: WindowId::from("w2"),
            name: "main".into(),
            active_tab: TabId::from("t_good"),
            tabs: vec![TabId::from("t_good")],
        };
        store.upsert_window(&win2, 0).unwrap();

        // Duplicate favorite name with new ID reconciles cleanly.
        let fav1 = FavoriteBlueprint {
            id: FavoriteId::from("f1"),
            name: "ops".into(),
            layout: BlueprintNode::Leaf {
                cwd: PathBuf::from("/tmp"),
                startup_cmd: None,
            },
            created_at: 10,
        };
        store.upsert_favorite(&fav1).unwrap();
        let fav2 = FavoriteBlueprint {
            id: FavoriteId::from("f2"),
            name: "ops".into(),
            layout: BlueprintNode::Leaf {
                cwd: PathBuf::from("/var"),
                startup_cmd: None,
            },
            created_at: 20,
        };
        store.upsert_favorite(&fav2).unwrap();

        // Insert a healthy tab and split.
        let mut good_tab = make_tab("t_good", "s_good", false, None, TabLifecycle::Active);
        good_tab.focused_split = SplitId::from("stale_nonexistent_split");
        store.upsert_tab_and_splits(&win2.id, &good_tab, 0).unwrap();

        // Corrupt ssh_context_json, scrollback_zstd, and insert a corrupted favorite & tab.
        store
            .conn
            .execute(
                "UPDATE splits SET ssh_context_json = '{bad json', scrollback_zstd = X'DEADBEEF' WHERE id = 's_good'",
                [],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO favorites (id, name, layout_json, created_at) VALUES ('f_bad', 'badfav', '{broken', 30)",
                [],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO tabs (id, window_id, title_override, pinned, favorite_id, lifecycle, layout_json, focused_split, position, last_focused_at, last_output_at, archived_at) VALUES ('t_bad', 'w2', NULL, 0, NULL, 'active', '{\"Branch\":{\"axis\":\"Horizontal\",\"ratio\":null}}', 'x', 1, 0, 0, NULL)",
                [],
            )
            .unwrap();

        // Corrupted scrollback recovers as Ok(None).
        assert_eq!(
            store
                .load_split_scrollback(&SplitId::from("s_good"))
                .unwrap(),
            None
        );

        // load_all skips bad rows, clears bad ssh JSON, and repairs invalid focused_split.
        let loaded = store.load_all().unwrap();
        assert_eq!(loaded.windows.len(), 1);
        assert_eq!(loaded.windows[0].id, WindowId::from("w2"));
        assert_eq!(loaded.favorites.len(), 1);
        assert_eq!(loaded.favorites[0].id, FavoriteId::from("f2"));
        assert_eq!(loaded.tabs.len(), 1);
        assert_eq!(loaded.tabs[0].1.id, TabId::from("t_good"));
        assert_eq!(loaded.tabs[0].1.focused_split, SplitId::from("s_good"));
        assert_eq!(loaded.tabs[0].1.root.leaves()[0].ssh, None);

        // clear_windows_and_tabs removes windows/tabs but keeps favorites.
        store.clear_windows_and_tabs().unwrap();
        let after_clear = store.load_all().unwrap();
        assert!(after_clear.windows.is_empty());
        assert!(after_clear.tabs.is_empty());
        assert_eq!(after_clear.favorites.len(), 1);
    }

    #[test]
    fn rejects_newer_schema_version_and_handles_relative_filename() {
        let dir =
            std::env::temp_dir().join(format!("termul-store-ver-test-{}", WindowId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("future.db");

        {
            let store = Store::open(&db_path).unwrap();
            store
                .conn
                .pragma_update(None, "user_version", SCHEMA_VERSION + 5)
                .unwrap();
        }
        let err = Store::open(&db_path).err().expect("newer schema must fail");
        assert!(err.to_string().contains("newer than supported"));

        // Verify relative filename without directory component (`Path::new("file.db")`) succeeds
        // when opened inside a temp directory (test the parent filter directly via relative path).
        let rel_dir = dir.join("rel");
        std::fs::create_dir_all(&rel_dir).unwrap();
        let rel_file = rel_dir.join("state.db");
        let _s = Store::open(&rel_file).unwrap();
        // Verify empty parent check doesn't fail on bare filename:
        assert!(Path::new("state.db")
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
