//! Config file storage and hot-reload watcher.
//!
//! What this module does:
//! - Reads, writes (atomically with `0o600` permissions), and checks existence of ONLY:
//!   1. `paths::config_path()` (`~/.config/termul/config.toml` or `TERMUL_CONFIG`)
//!   2. `paths::setup_keys_state_path()` (sibling `setup-keys-state.toml`)
//! - Watches `paths::config_path()`'s directory (and symlink target dir if applicable)
//!   with a 150ms debounce and notifies the daemon when the file changes.
//!
//! What this module refuses to do:
//! - Does not accept arbitrary file paths from callers.
//! - Rejects files larger than `policy::MAX_CONFIG_BYTES`.

use crate::paths;
use crate::policy;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, Notify};
use tracing::warn;

/// Holds the active filesystem watcher for `config.toml`.
/// Dropping this value stops watching.
pub struct ConfigWatcher {
    _watcher: RecommendedWatcher,
}

fn read_bounded_utf8(path: &Path, max_bytes: usize) -> io::Result<Option<String>> {
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if meta.len() > max_bytes as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "file {} exceeds maximum allowed size of {} bytes",
                path.display(),
                max_bytes
            ),
        ));
    }
    let content = std::fs::read_to_string(path)?;
    if content.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "file {} exceeds maximum allowed size of {} bytes",
                path.display(),
                max_bytes
            ),
        ));
    }
    Ok(Some(content))
}

fn write_atomic_private(path: &Path, prefix: &str, body: &str, max_bytes: usize) -> io::Result<()> {
    if body.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "content for {} exceeds maximum allowed size of {} bytes",
                path.display(),
                max_bytes
            ),
        ));
    }

    let parent = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    paths::ensure_dir_mode(parent, policy::PRIVATE_DIR_MODE)?;

    let nanos = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos(),
        Err(_) => 0,
    };
    let tmp_name = format!(".{prefix}.tmp.{}-{nanos}", std::process::id());
    let tmp_path = parent.join(tmp_name);

    std::fs::write(&tmp_path, body)?;
    let _ = std::fs::set_permissions(
        &tmp_path,
        std::fs::Permissions::from_mode(policy::PRIVATE_FILE_MODE),
    );
    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

/// Reads `config.toml`. Returns `Ok(None)` if the file does not exist.
pub fn read_config() -> io::Result<Option<String>> {
    read_bounded_utf8(&paths::config_path(), policy::MAX_CONFIG_BYTES)
}

/// Writes `config.toml` atomically with `0o600` permissions.
pub fn write_config(body: &str) -> io::Result<()> {
    write_atomic_private(
        &paths::config_path(),
        "config.toml",
        body,
        policy::MAX_CONFIG_BYTES,
    )
}

/// Returns `true` if `config.toml` currently exists.
pub fn config_exists() -> bool {
    paths::config_path().exists()
}

/// Reads `setup-keys-state.toml`. Returns `Ok(None)` if the file does not exist.
pub fn read_setup_keys_state() -> io::Result<Option<String>> {
    read_bounded_utf8(&paths::setup_keys_state_path(), policy::MAX_CONFIG_BYTES)
}

/// Writes `setup-keys-state.toml` atomically with `0o600` permissions.
pub fn write_setup_keys_state(body: &str) -> io::Result<()> {
    write_atomic_private(
        &paths::setup_keys_state_path(),
        "setup-keys-state.toml",
        body,
        policy::MAX_CONFIG_BYTES,
    )
}

/// Starts a debounced (150ms) watcher for `paths::config_path()`.
/// Also watches the symlink target directory if `config.toml` is a symlink (e.g. dotfiles).
pub fn watch_config(on_change: mpsc::Sender<()>) -> Option<ConfigWatcher> {
    let cfg_path = paths::config_path();
    let watch_dir = cfg_path.parent()?.to_path_buf();
    if !watch_dir.as_os_str().is_empty() {
        let _ = std::fs::create_dir_all(&watch_dir);
    }
    let target_name = cfg_path.file_name()?.to_os_string();

    let mut watched_names = vec![target_name];
    let mut extra_watch_dir: Option<PathBuf> = None;

    if let Ok(meta) = std::fs::symlink_metadata(&cfg_path) {
        if meta.file_type().is_symlink() {
            if let Ok(canon) = std::fs::canonicalize(&cfg_path) {
                if let (Some(cdir), Some(cname)) = (canon.parent(), canon.file_name()) {
                    if cdir != watch_dir {
                        extra_watch_dir = Some(cdir.to_path_buf());
                    }
                    let already_listed = watched_names.iter().any(|n| n.as_os_str() == cname);
                    if !already_listed {
                        watched_names.push(cname.to_os_string());
                    }
                }
            }
        }
    }

    let notify_signal = Arc::new(Notify::new());
    let debouncer_signal = Arc::clone(&notify_signal);
    tokio::spawn(async move {
        loop {
            debouncer_signal.notified().await;
            loop {
                tokio::select! {
                    _ = debouncer_signal.notified() => {
                        // Wait for bursts of editor write/rename events to settle.
                    }
                    _ = tokio::time::sleep(Duration::from_millis(150)) => {
                        break;
                    }
                }
            }
            if on_change.send(()).await.is_err() {
                break;
            }
        }
    });

    let watcher_res = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        let event = match res {
            Ok(ev) => ev,
            Err(_) => return,
        };
        let relevant_kind = matches!(
            event.kind,
            EventKind::Create(_)
                | EventKind::Modify(_)
                | EventKind::Remove(_)
                | EventKind::Any
        );
        if !relevant_kind {
            return;
        }
        let mut touches_config = false;
        for path in &event.paths {
            if let Some(name) = path.file_name() {
                if watched_names.iter().any(|w| w.as_os_str() == name) {
                    touches_config = true;
                    break;
                }
            }
        }
        if touches_config {
            notify_signal.notify_one();
        }
    });

    let mut watcher = match watcher_res {
        Ok(w) => w,
        Err(err) => {
            warn!("failed to create config watcher: {err}");
            return None;
        }
    };

    if let Err(err) = watcher.watch(&watch_dir, RecursiveMode::NonRecursive) {
        warn!(
            "failed to watch config directory {}: {err}",
            watch_dir.display()
        );
        return None;
    }

    if let Some(extra_dir) = extra_watch_dir {
        if let Err(err) = watcher.watch(&extra_dir, RecursiveMode::NonRecursive) {
            warn!(
                "failed to watch symlink target config directory {}: {err}",
                extra_dir.display()
            );
        }
    }

    Some(ConfigWatcher { _watcher: watcher })
}
