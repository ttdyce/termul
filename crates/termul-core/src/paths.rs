use std::ffi::{OsStr, OsString};
use std::fs::DirBuilder;
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Maximum usable Unix socket path length excluding trailing NUL (`sun_path` is 104 on macOS, 108 on Linux).
pub const MAX_SOCKET_PATH_BYTES: usize = if cfg!(target_os = "macos") { 103 } else { 107 };

fn current_uid() -> u32 {
    unsafe { libc::geteuid() }
}

fn abs_env_path(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// True when `path` is short enough to be bound as a Unix domain socket on this
/// platform. Exposed so callers that choose a socket path (notably tests and
/// anyone honoring a `TERMUL_SOCKET` override) can validate before `bind` fails
/// with an opaque OS error.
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

/// Resolves the daemon Unix socket path following XDG conventions with `TERMUL_SOCKET` override.
/// Does not create directories as a side effect; callers binding the socket should call
/// `ensure_dir_mode(parent, 0o700)`.
pub fn socket_path() -> PathBuf {
    if let Some(over) = std::env::var_os("TERMUL_SOCKET").filter(|v| !v.is_empty()) {
        return PathBuf::from(over);
    }

    if let Some(runtime) = abs_env_path("XDG_RUNTIME_DIR") {
        let candidate = runtime.join("termul.sock");
        if socket_path_within_limit(&candidate) {
            return candidate;
        }
    }

    let uid = current_uid();
    let tmp = abs_env_path("TMPDIR").unwrap_or_else(std::env::temp_dir);
    let candidate = tmp.join(format!("termul-{uid}")).join("termul.sock");
    if socket_path_within_limit(&candidate) {
        return candidate;
    }

    // Fallback to short `/tmp/termul-{uid}/termul.sock` so macOS 104-byte `SUN_LEN` is respected.
    PathBuf::from("/tmp")
        .join(format!("termul-{uid}"))
        .join("termul.sock")
}

/// Computes the daemon PID file path corresponding to `sock` without clobbering `sock`.
pub fn pid_path_for_socket(sock: &Path) -> PathBuf {
    if sock.extension() == Some(OsStr::new("sock")) {
        sock.with_extension("pid")
    } else {
        let mut os = OsString::from(sock.as_os_str());
        os.push(".pid");
        PathBuf::from(os)
    }
}

/// Resolves the daemon PID file path next to `socket_path()`.
pub fn pid_path() -> PathBuf {
    pid_path_for_socket(&socket_path())
}

/// Resolves the SQLite database path (`~/.local/share/termul/state.db` or `TERMUL_DB`).
pub fn db_path() -> PathBuf {
    if let Some(over) = std::env::var_os("TERMUL_DB").filter(|v| !v.is_empty()) {
        return PathBuf::from(over);
    }

    let uid = current_uid();
    let data_home = abs_env_path("XDG_DATA_HOME")
        .or_else(|| dirs::home_dir().map(|h| h.join(".local").join("share")))
        .unwrap_or_else(|| std::env::temp_dir().join(format!("termul-data-{uid}")));

    data_home.join("termul").join("state.db")
}

/// Resolves the TOML config path (`~/.config/termul/config.toml` or `TERMUL_CONFIG`).
pub fn config_path() -> PathBuf {
    if let Some(over) = std::env::var_os("TERMUL_CONFIG").filter(|v| !v.is_empty()) {
        return PathBuf::from(over);
    }

    let uid = current_uid();
    let config_home = abs_env_path("XDG_CONFIG_HOME")
        .or_else(|| dirs::home_dir().map(|h| h.join(".config")))
        .unwrap_or_else(|| std::env::temp_dir().join(format!("termul-config-{uid}")));

    config_home.join("termul").join("config.toml")
}

/// Ensures `dir` exists, verifies it is not a symlink and is owned by the current user,
/// and applies `mode`. Shared sticky temp roots (e.g. `/tmp`) are verified as directories
/// without modifying their permissions.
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
            if (meta.mode() & 0o1000) != 0 {
                // Sticky shared directory; do not chmod it.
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
        // `/tmp` must succeed without chmodding `/tmp`.
        ensure_dir_mode(Path::new("/tmp"), 0o700).unwrap();
        ensure_dir_mode(Path::new(""), 0o700).unwrap();

        let base = std::env::temp_dir().join(format!("termul-paths-test-{}", uuid::Uuid::new_v4()));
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
