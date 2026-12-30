//! Host environment queries with explicit allowlists.
//!
//! What this module does:
//! - Queries local hostname (`gethostname`), `$HOME`, current working directory,
//!   preferred editor (`$VISUAL` / `$EDITOR`), and nested-session guards (`$TERMUL`).
//! - Queries non-secret terminal/locale environment variables listed in
//!   `policy::ALLOWED_TERMINAL_ENV_VARS`.
//! - Performs a metadata-only `stat()` check (`path_exists_metadata_only`) for PathPicker.
//! - Calls `malloc_trim(0)` on glibc Linux to return freed heap pages to the OS.
//!
//! What this module refuses to do:
//! - Does not read arbitrary environment variables (like API keys or tokens).
//! - Does not read or write file contents.

use crate::policy;
use anyhow::bail;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Returns the local machine hostname, cached after the first lookup.
pub fn local_hostname() -> &'static str {
    static HOSTNAME: OnceLock<String> = OnceLock::new();
    HOSTNAME.get_or_init(|| {
        let mut buf = [0u8; 256];
        // OS CALL: POSIX `gethostname(2)` writes the NUL-terminated host name into `buf`.
        // SAFETY: `buf` is valid writable memory of length 256, and we pass `buf.len() - 1`
        // so at least one trailing NUL byte is preserved.
        let rc = unsafe {
            libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len() - 1)
        };
        if rc != 0 {
            return String::new();
        }
        let mut end = buf.len();
        for (idx, byte) in buf.iter().enumerate() {
            if *byte == 0 {
                end = idx;
                break;
            }
        }
        String::from_utf8_lossy(&buf[..end]).trim().to_string()
    })
}

/// Hints glibc on Linux to release unused heap pages back to the kernel.
/// On macOS and musl this is a safe no-op.
pub fn release_unused_heap_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // OS CALL: glibc `malloc_trim(0)` releases free memory at the top of the heap.
        // SAFETY: Takes a single integer argument (0) and has no memory-safety preconditions.
        unsafe {
            libc::malloc_trim(0);
        }
    }
}

/// Returns the user's `$HOME` directory if set and non-empty.
pub fn home_dir() -> Option<PathBuf> {
    let raw = std::env::var_os("HOME")?;
    if raw.is_empty() {
        return None;
    }
    Some(PathBuf::from(raw))
}

/// Returns the process working directory if it exists as a directory,
/// otherwise falls back to `$HOME`, or `/` as a last resort.
pub fn current_working_dir_or_home() -> PathBuf {
    if let Ok(cwd) = std::env::current_dir() {
        if cwd.is_dir() {
            return cwd;
        }
    }
    if let Some(home) = home_dir() {
        if home.is_dir() {
            return home;
        }
    }
    PathBuf::from("/")
}

/// Returns the user's preferred editor from `$VISUAL`, then `$EDITOR`, defaulting to `"vi"`.
pub fn preferred_editor() -> String {
    if let Ok(visual) = std::env::var("VISUAL") {
        let trimmed = visual.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Ok(editor) = std::env::var("EDITOR") {
        let trimmed = editor.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    "vi".to_string()
}

/// Returns the value of an environment variable ONLY if its name appears in
/// `policy::ALLOWED_TERMINAL_ENV_VARS`. All other names return `None`.
pub fn terminal_env_var(name: &str) -> Option<String> {
    if !policy::ALLOWED_TERMINAL_ENV_VARS.contains(&name) {
        return None;
    }
    std::env::var(name).ok()
}

/// Checks whether a filesystem path exists using metadata only (`stat()`).
/// Never opens or reads the file's contents.
pub fn path_exists_metadata_only(path: &Path) -> bool {
    path.exists()
}

fn is_truthy_env(val: Option<&OsStr>) -> bool {
    let raw = match val {
        Some(v) => v,
        None => return false,
    };
    let text = raw.to_string_lossy();
    let trimmed = text.trim();
    !trimmed.is_empty()
        && trimmed != "0"
        && !trimmed.eq_ignore_ascii_case("false")
        && !trimmed.eq_ignore_ascii_case("no")
}

/// Pure helper that decides whether launching an interactive `termul` client is allowed
/// given the `TERMUL` and `TERMUL_ALLOW_NESTED` environment values and the `--allow-nested` flag.
pub fn check_nested_from_env(
    termul_env: Option<&OsStr>,
    allow_env: Option<&OsStr>,
    allow_flag: bool,
) -> anyhow::Result<()> {
    let in_termul = match termul_env {
        Some(val) => {
            let text = val.to_string_lossy();
            let trimmed = text.trim();
            !trimmed.is_empty() && trimmed != "0"
        }
        None => false,
    };
    if in_termul && !allow_flag && !is_truthy_env(allow_env) {
        bail!(
            "Refusing to start a nested termul session inside termul (TERMUL is set). Pass --allow-nested (or set TERMUL_ALLOW_NESTED=1) to override, or use subcommands like 'termul tab new' / 'termul window new'."
        );
    }
    Ok(())
}

/// Reads `$TERMUL` and `$TERMUL_ALLOW_NESTED` and refuses nested interactive sessions
/// unless overridden by `allow_flag` or `TERMUL_ALLOW_NESTED=1`.
pub fn check_nested_session_allowed(allow_flag: bool) -> anyhow::Result<()> {
    let termul_val = std::env::var_os("TERMUL");
    let allow_val = std::env::var_os("TERMUL_ALLOW_NESTED");
    check_nested_from_env(termul_val.as_deref(), allow_val.as_deref(), allow_flag)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_env_allowlist_rejects_unlisted_secret_names() {
        assert_eq!(terminal_env_var("AWS_SECRET_ACCESS_KEY"), None);
        assert_eq!(terminal_env_var("GITHUB_TOKEN"), None);
        assert_eq!(terminal_env_var("PATH"), None);
        assert_eq!(terminal_env_var("HOME"), None);
        assert_eq!(terminal_env_var("SSH_AUTH_SOCK"), None);
    }

    #[test]
    fn nested_termul_blocked_unless_explicitly_allowed() {
        assert!(check_nested_from_env(None, None, false).is_ok());
        assert!(check_nested_from_env(Some(OsStr::new("")), None, false).is_ok());
        assert!(check_nested_from_env(Some(OsStr::new("0")), None, false).is_ok());

        let err = check_nested_from_env(Some(OsStr::new("1")), None, false)
            .expect_err("TERMUL=1 without override should fail");
        assert!(err.to_string().contains("--allow-nested"));
        assert!(err.to_string().contains("TERMUL_ALLOW_NESTED=1"));

        assert!(check_nested_from_env(Some(OsStr::new("1")), None, true).is_ok());
        assert!(
            check_nested_from_env(Some(OsStr::new("1")), Some(OsStr::new("1")), false).is_ok()
        );
        assert!(
            check_nested_from_env(Some(OsStr::new("1")), Some(OsStr::new("0")), false).is_err()
        );
    }
}
