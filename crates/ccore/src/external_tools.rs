//! Hardcoded external helper tools (clipboard and browser URL opener).
//!
//! What this module does:
//! - Writes clipboard text via OSC 52 and, when available, one of these hardcoded
//!   OS utilities: `pbcopy` (macOS), or `wl-copy`, `xclip`, `xsel` (Linux).
//! - Opens validated `http://` or `https://` URLs using `open` (macOS) or `xdg-open` (Linux)
//!   directly via argv (never via a shell).
//!
//! What this module refuses to do:
//! - Never executes caller-supplied binary names.
//! - Rejects URLs with non-HTTP(S) schemes (e.g. `file://`, `javascript:`), whitespace,
//!   control characters, or empty hosts.

use crate::policy;
use crate::terminal_io;
use std::io::{self, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Result of attempting to copy text via OSC 52 and native clipboard tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipboardWriteResult {
    pub osc52_ok: bool,
    pub osc52_truncated: bool,
    pub native_tool: Option<&'static str>,
}

/// Attempts to write `text` to the native OS clipboard utility.
/// Returns the tool name on success, or `None` if unavailable or disabled via
/// `TERMUL_NO_NATIVE_CLIPBOARD=1`.
pub fn write_native_clipboard(text: &str) -> Option<&'static str> {
    if std::env::var_os("TERMUL_NO_NATIVE_CLIPBOARD").is_some_and(|v| v == "1") {
        return None;
    }

    let mut candidates: Vec<(&'static str, &[&str])> = Vec::new();
    #[cfg(target_os = "macos")]
    {
        candidates.push(("pbcopy", &[]));
    }
    #[cfg(not(target_os = "macos"))]
    {
        if std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()) {
            candidates.push(("wl-copy", &[]));
        }
        if std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty()) {
            candidates.push(("xclip", &["-selection", "clipboard"]));
            candidates.push(("xsel", &["--clipboard", "--input"]));
        }
    }

    for (bin, args) in candidates {
        let mut child = match Command::new(bin)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            Err(_) => continue,
        };

        let wrote = match child.stdin.take() {
            Some(mut stdin) => stdin.write_all(text.as_bytes()).is_ok(),
            None => false,
        };
        if !wrote {
            let _ = child.kill();
            let _ = child.wait();
            continue;
        }

        let deadline = Instant::now() + Duration::from_millis(200);
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => return Some(bin),
                Ok(Some(_)) => break,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        // Tool is staying resident to serve X11/Wayland clipboard selections.
                        return Some(bin);
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    }
    None
}

/// Copies `text` using both OSC 52 and native clipboard tools where available.
pub fn write_clipboard(text: &str) -> io::Result<ClipboardWriteResult> {
    let osc_res = terminal_io::write_osc52_clipboard(text);
    let native_tool = write_native_clipboard(text);
    match osc_res {
        Ok(osc52_truncated) => Ok(ClipboardWriteResult {
            osc52_ok: true,
            osc52_truncated,
            native_tool,
        }),
        Err(err) => {
            if native_tool.is_some() {
                Ok(ClipboardWriteResult {
                    osc52_ok: false,
                    osc52_truncated: false,
                    native_tool,
                })
            } else {
                Err(err)
            }
        }
    }
}

fn validate_browser_url(url: &str) -> io::Result<&str> {
    let trimmed = url.trim();
    let mut matched_scheme: Option<&str> = None;
    for scheme in policy::ALLOWED_URL_SCHEMES {
        if trimmed.starts_with(scheme) {
            matched_scheme = Some(scheme);
            break;
        }
    }
    let scheme = match matched_scheme {
        Some(s) => s,
        None => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "only http:// and https:// URLs can be opened",
            ));
        }
    };

    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "URL must not contain whitespace or control characters",
        ));
    }

    let rest = &trimmed[scheme.len()..];
    let host_end = match rest.find('/') {
        Some(idx) => idx,
        None => rest.len(),
    };
    if rest[..host_end].is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "URL must contain a non-empty host",
        ));
    }

    Ok(trimmed)
}

/// Opens a validated `http://` or `https://` URL in the system browser
/// (`open` on macOS, `xdg-open` on Linux).
pub fn open_url_in_browser(url: &str) -> io::Result<()> {
    let trimmed = validate_browser_url(url)?;
    if std::env::var_os("TERMUL_NO_OPEN_URL").is_some_and(|v| v == "1") {
        return Ok(());
    }

    #[cfg(target_os = "macos")]
    let opener = "open";
    #[cfg(not(target_os = "macos"))]
    let opener = "xdg-open";

    Command::new(opener)
        .arg(trimmed)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_clipboard_respects_disable_env_and_url_validation() {
        std::env::set_var("TERMUL_NO_NATIVE_CLIPBOARD", "1");
        assert_eq!(write_native_clipboard("hello"), None);

        let err = open_url_in_browser("file:///etc/passwd").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        let err2 = open_url_in_browser("javascript:alert(1)").unwrap_err();
        assert_eq!(err2.kind(), io::ErrorKind::InvalidInput);
        let err3 = open_url_in_browser("https://").unwrap_err();
        assert_eq!(err3.kind(), io::ErrorKind::InvalidInput);
        let err4 = open_url_in_browser("https://example.com/a b").unwrap_err();
        assert_eq!(err4.kind(), io::ErrorKind::InvalidInput);

        std::env::set_var("TERMUL_NO_OPEN_URL", "1");
        assert!(open_url_in_browser("https://example.com").is_ok());
    }
}
