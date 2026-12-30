//! Local filesystem path resolution and private directory checks.
//!
//! What this module does:
//! - Computes default XDG/temp paths for `termul`'s Unix socket, PID file, lock file,
//!   SQLite database, `config.toml`, and `setup-keys-state.toml`.
//! - Verifies that private directories are real directories (not symlinks), owned by
//!   the current user, and locked to `0o700` (without modifying shared `/tmp`).
//!
//! What this module refuses to do:
//! - Does not read or write user file contents.
//! - Does not follow symlinks or accept directories owned by another user.

use std::ffi::{OsStr, OsString};
use std::fs::DirBuilder;
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Maximum usable Unix domain socket path length excluding the trailing NUL byte
/// (`sun_path` is 104 bytes on macOS and 108 bytes on Linux).
pub const MAX_SOCKET_PATH_BYTES: usize = if cfg!(target_os = "macos") { 103 } else { 107 };

fn current_uid() -> u32 {
    // OS CALL: POSIX `geteuid(2)` returns the effective numeric user ID of this process.
    // SAFETY: `geteuid` takes no pointers and cannot fail.
    unsafe { libc::geteuid() }
}

fn read_absolute_env_path(var_name: &str) -> Option<PathBuf> {
    let raw = std::env::var_os(var_name)?;
    if raw.is_empty() {
        return None;
    }
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        Some(path)
    } else {
        None
    }
}

/// Returns `true` when `path` fits inside the platform's Unix socket `sun_path` limit.
pub fn socket_path_within_limit(path: &Path) -> bool {
    path.as_os_str().as_encoded_bytes().len() <= MAX_SOCKET_PATH_BYTES
}

fn is_known_shared_temp_dir(dir: &Path) -> bool {
    let cleaned = if dir.as_os_str().len() > 1 {
        dir.components().collect::<PathBuf>()
    } else {
        dir.to_path_buf()
    };
    let sys_tmp = std::env::temp_dir().components().collect::<PathBuf>();
    cleaned == Path::new("/tmp")
        || cleaned == Path::new("/private/tmp")
        || cleaned == Path::new("/var/tmp")
        || cleaned == sys_tmp
}

/// Resolves the daemon Unix socket path (`TERMUL_SOCKET` override, `XDG_RUNTIME_DIR`,
/// `$TMPDIR/termul-<uid>/termul.sock`, or `/tmp/termul-<uid>/termul.sock`).
/// Does not create directories.
pub fn socket_path() -> PathBuf {
    if let Some(override_path) = std::env::var_os("TERMUL_SOCKET") {
        if !override_path.is_empty() {
            return PathBuf::from(override_path);
        }
    }

    if let Some(runtime_dir) = read_absolute_env_path("XDG_RUNTIME_DIR") {
        let candidate = runtime_dir.join("termul.sock");
        if socket_path_within_limit(&candidate) {
            return candidate;
        }
    }

    let uid = current_uid();
    let tmp_dir = match read_absolute_env_path("TMPDIR") {
        Some(dir) => dir,
        None => std::env::temp_dir(),
    };
    let candidate = tmp_dir.join(format!("termul-{uid}")).join("termul.sock");
    if socket_path_within_limit(&candidate) {
        return candidate;
    }

    PathBuf::from("/tmp")
        .join(format!("termul-{uid}"))
        .join("termul.sock")
}

/// Computes the daemon PID file path corresponding to `sock` without overwriting `sock`.
pub fn pid_path_for_socket(sock: &Path) -> PathBuf {
    if sock.extension() == Some(OsStr::new("sock")) {
        sock.with_extension("pid")
    } else {
        let mut os = OsString::from(sock.as_os_str());
        os.push(".pid");
        PathBuf::from(os)
    }
}

/// Computes the daemon advisory lock file path corresponding to `sock`.
pub fn lock_path_for_socket(sock: &Path) -> PathBuf {
    if sock.extension() == Some(OsStr::new("sock")) {
        sock.with_extension("lock")
    } else {
        let mut os = OsString::from(sock.as_os_str());
        os.push(".lock");
        PathBuf::from(os)
    }
}

/// Resolves the daemon PID file path next to `socket_path()`.
pub fn pid_path() -> PathBuf {
    pid_path_for_socket(&socket_path())
}

/// Resolves the SQLite database path (`TERMUL_DB` override, `XDG_DATA_HOME`,
/// or `~/.local/share/termul/state.db`).
pub fn db_path() -> PathBuf {
    if let Some(override_path) = std::env::var_os("TERMUL_DB") {
        if !override_path.is_empty() {
            return PathBuf::from(override_path);
        }
    }

    let uid = current_uid();
    let data_home = match read_absolute_env_path("XDG_DATA_HOME") {
        Some(dir) => dir,
        None => match dirs::home_dir() {
            Some(home) => home.join(".local").join("share"),
            None => std::env::temp_dir().join(format!("termul-data-{uid}")),
        },
    };
    data_home.join("termul").join("state.db")
}

/// Resolves the TOML config path (`TERMUL_CONFIG` override, `XDG_CONFIG_HOME`,
/// or `~/.config/termul/config.toml`).
pub fn config_path() -> PathBuf {
    if let Some(override_path) = std::env::var_os("TERMUL_CONFIG") {
        if !override_path.is_empty() {
            return PathBuf::from(override_path);
        }
    }

    let uid = current_uid();
    let config_home = match read_absolute_env_path("XDG_CONFIG_HOME") {
        Some(dir) => dir,
        None => match dirs::home_dir() {
            Some(home) => home.join(".config"),
            None => std::env::temp_dir().join(format!("termul-config-{uid}")),
        },
    };
    config_home.join("termul").join("config.toml")
}

/// Resolves the `setup-keys-state.toml` path next to `config_path()`.
pub fn setup_keys_state_path() -> PathBuf {
    let cfg = config_path();
    let parent = match cfg.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    parent.join("setup-keys-state.toml")
}

/// Ensures `dir` exists, is not a symlink, is owned by the current user, and has `mode`.
/// Shared sticky temp roots (such as `/tmp`) are checked without changing their permissions.
pub fn ensure_dir_mode(dir: &Path, mode: u32) -> io::Result<()> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }

    if is_known_shared_temp_dir(dir) {
        let meta = std::fs::metadata(dir)?;
        if !meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("temp path {} is not a directory", dir.display()),
            ));
        }
        return Ok(());
    }

    let uid = current_uid();
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "refusing to use symlink or non-directory path {}",
                        dir.display()
                    ),
                ));
            }
            // Sticky bit (0o1000) indicates a shared directory; leave permissions untouched.
            if (meta.mode() & 0o1000) != 0 {
                return Ok(());
            }
            if meta.uid() != uid {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "directory {} is owned by uid {}, expected {}",
                        dir.display(),
                        meta.uid(),
                        uid
                    ),
                ));
            }
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode))?;
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            DirBuilder::new().recursive(true).mode(mode).create(dir)?;
            let meta = std::fs::symlink_metadata(dir)?;
            if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != uid {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "created directory {} failed ownership/type check",
                        dir.display()
                    ),
                ));
            }
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode))?;
            Ok(())
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pid_path_avoids_clobbering_pid_socket() {
        assert_eq!(
            pid_path_for_socket(Path::new("/tmp/termul.sock")),
            PathBuf::from("/tmp/termul.pid")
        );
        assert_eq!(
            pid_path_for_socket(Path::new("/tmp/termul.pid")),
            PathBuf::from("/tmp/termul.pid.pid")
        );
        assert_eq!(
            pid_path_for_socket(Path::new("/tmp/termul")),
            PathBuf::from("/tmp/termul.pid")
        );
        assert_eq!(
            pid_path_for_socket(Path::new("/tmp/my.sock.1")),
            PathBuf::from("/tmp/my.sock.1.pid")
        );
    }

    #[test]
    fn ensure_dir_mode_rejects_symlinks_and_preserves_tmp() {
        ensure_dir_mode(Path::new("/tmp"), 0o700).unwrap();
        ensure_dir_mode(Path::new(""), 0o700).unwrap();

        let base = std::env::temp_dir().join(format!("ccore-paths-test-{}", uuid::Uuid::new_v4()));
        let priv_dir = base.join("priv");
        ensure_dir_mode(&priv_dir, 0o700).unwrap();
        let meta = std::fs::symlink_metadata(&priv_dir).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o700);

        let link = base.join("link");
        std::os::unix::fs::symlink(&priv_dir, &link).unwrap();
        let err = ensure_dir_mode(&link, 0o700).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn socket_path_within_limit_checks_limit() {
        let short = PathBuf::from("/tmp/termul-501/termul.sock");
        assert!(socket_path_within_limit(&short));
        let long = PathBuf::from(format!("/{}/termul.sock", "a".repeat(120)));
        assert!(!socket_path_within_limit(&long));
    }
}
