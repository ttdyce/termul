//! Outer terminal raw mode, alternate screen, OSC escapes, and macOS modifier bit polling.
//!
//! What this module does:
//! - Enters/exits raw mode, alternate screen, mouse capture, bracketed paste, and
//!   the Kitty keyboard protocol on the user's outer terminal (`TerminalGuard`).
//! - Installs a panic hook so the outer terminal is restored cleanly if `termul` panics.
//! - Writes OSC 52 clipboard sequences (capped at `policy::MAX_OSC52_RAW_BYTES`).
//! - Writes OSC 0 window/tab titles (control chars stripped, capped at `policy::MAX_OSC_TITLE_CHARS`).
//! - On local macOS sessions only, calls `CGEventSourceFlagsState(0)` to read the 4 physical
//!   modifier key flags (Shift/Control/Option/Command) for `Cmd+P` hold-cycling.
//!
//! What this module refuses to do:
//! - Never reads which character keys are pressed (NOT a keylogger — only modifier bitflags).
//! - Disabled automatically over SSH (`SSH_CONNECTION` / `SSH_TTY`) or when
//!   `TERMUL_NO_OS_MODIFIER_POLL=1` is set.

use crate::policy;
use anyhow::Result;
use base64::Engine as _;
use crossterm::cursor::{SetCursorStyle, Show};
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, supports_keyboard_enhancement, EnterAlternateScreen,
    LeaveAlternateScreen,
};
use std::io::{stdout, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Once;

/// Current physical state of the 4 OS modifier keys (no character keys are ever read).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OsModifiers {
    pub shift: bool,
    pub control: bool,
    pub alt: bool,
    pub super_key: bool,
}

static TERMINAL_ACTIVE: AtomicBool = AtomicBool::new(false);
static KITTY_ACTIVE: AtomicBool = AtomicBool::new(false);
static TITLE_SET: AtomicBool = AtomicBool::new(false);
static PANIC_HOOK_ONCE: Once = Once::new();

fn install_panic_hook() {
    PANIC_HOOK_ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal();
            prev(info);
        }));
    });
}

/// Returns the outer terminal size in `(cols, rows)`, defaulting to `(80, 24)`.
pub fn read_terminal_size() -> (u16, u16) {
    crossterm::terminal::size().unwrap_or((80, 24))
}

/// Idempotently restores the outer terminal from raw mode, alternate screen,
/// mouse capture, bracketed paste, Kitty keyboard protocol, and custom cursor styles.
pub fn restore_terminal() {
    if !TERMINAL_ACTIVE.swap(false, Ordering::SeqCst) {
        return;
    }
    let mut out = stdout();
    if TITLE_SET.swap(false, Ordering::SeqCst) {
        let _ = write!(out, "\x1b]0;\x07");
    }
    if KITTY_ACTIVE.swap(false, Ordering::SeqCst) {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
    let _ = execute!(
        out,
        DisableBracketedPaste,
        DisableMouseCapture,
        SetCursorStyle::DefaultUserShape,
        LeaveAlternateScreen,
        Show
    );
    let _ = disable_raw_mode();
    let _ = out.flush();
}

fn should_probe_kitty_keyboard_with(mut get_var: impl FnMut(&str) -> Option<String>) -> bool {
    const DIRECT_ENV_VARS: &[&str] = &[
        "KITTY_WINDOW_ID",
        "GHOSTTY_RESOURCES_DIR",
        "WEZTERM_EXECUTABLE",
        "ITERM_SESSION_ID",
        "ZED_TERM",
        "VSCODE_INJECTION",
        "WT_SESSION",
        "ALACRITTY_WINDOW_ID",
        "ALACRITTY_SOCKET",
        "ALACRITTY_LOG",
    ];
    for key in DIRECT_ENV_VARS {
        if let Some(val) = get_var(key) {
            if !val.is_empty() {
                return true;
            }
        }
    }
    if let Some(tp) = get_var("TERM_PROGRAM") {
        let lp = tp.to_ascii_lowercase();
        if lp.contains("ghostty")
            || lp.contains("kitty")
            || lp.contains("wezterm")
            || lp.contains("iterm")
            || lp.contains("alacritty")
            || lp.contains("rio")
            || lp.contains("warp")
            || lp.contains("zed")
            || lp.contains("vscode")
            || lp.contains("contour")
            || lp.contains("tabby")
            || lp.contains("foot")
        {
            return true;
        }
    }
    if let Some(term) = get_var("TERM") {
        let lt = term.to_ascii_lowercase();
        if lt.contains("kitty")
            || lt.contains("ghostty")
            || lt.contains("wezterm")
            || lt.contains("foot")
            || lt.contains("alacritty")
            || lt.contains("rio")
        {
            return true;
        }
    }
    false
}

fn should_probe_kitty_keyboard() -> bool {
    should_probe_kitty_keyboard_with(|key| std::env::var(key).ok())
}

/// RAII guard that enables raw mode, alternate screen, mouse capture, bracketed paste,
/// and Kitty keyboard flags where supported, restoring everything on drop.
pub struct TerminalGuard;

impl TerminalGuard {
    pub fn enter() -> Result<Self> {
        install_panic_hook();
        enable_raw_mode()?;
        TERMINAL_ACTIVE.store(true, Ordering::SeqCst);

        let mut out = stdout();
        if let Err(err) = execute!(
            out,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste
        ) {
            restore_terminal();
            return Err(err.into());
        }

        let supports_kitty =
            should_probe_kitty_keyboard() && supports_keyboard_enhancement().unwrap_or(false);
        if supports_kitty
            && execute!(
                out,
                PushKeyboardEnhancementFlags(
                    KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                        | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
                        | KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
                        | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
                )
            )
            .is_ok()
        {
            KITTY_ACTIVE.store(true, Ordering::SeqCst);
        }

        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

/// Truncates `text` on a valid UTF-8 character boundary to at most `max_bytes`.
/// Returns `(slice, was_truncated)`.
pub fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> (&str, bool) {
    if text.len() <= max_bytes {
        return (text, false);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], true)
}

/// Writes `text` to the outer terminal clipboard via OSC 52, capped at
/// `policy::MAX_OSC52_RAW_BYTES`. Returns `Ok(true)` if truncated.
pub fn write_osc52_clipboard(text: &str) -> std::io::Result<bool> {
    let (capped, truncated) = truncate_utf8_bytes(text, policy::MAX_OSC52_RAW_BYTES);
    let encoded = base64::engine::general_purpose::STANDARD.encode(capped.as_bytes());
    let mut out = stdout();
    write!(out, "\x1b]52;c;{encoded}\x07")?;
    out.flush()?;
    Ok(truncated)
}

/// Sanitizes an outer terminal title string for safe OSC 0 emission.
pub fn sanitize_osc_title(raw: &str) -> String {
    let mut clean = String::new();
    for ch in raw.chars() {
        if matches!(ch, '\r' | '\n' | '\t') {
            clean.push(' ');
        } else if !ch.is_control() {
            clean.push(ch);
        }
    }
    let trimmed = clean.trim();
    let mut out = String::new();
    for ch in trimmed.chars().take(policy::MAX_OSC_TITLE_CHARS) {
        out.push(ch);
    }
    out
}

/// Sets the outer terminal window/tab title via OSC 0.
pub fn write_outer_terminal_title(title: &str) -> std::io::Result<()> {
    let clean = sanitize_osc_title(title);
    let mut out = stdout();
    write!(out, "\x1b]0;{clean}\x07")?;
    out.flush()?;
    TITLE_SET.store(true, Ordering::SeqCst);
    Ok(())
}

/// Clears any outer terminal title previously set by `termul`.
pub fn clear_outer_terminal_title() -> std::io::Result<()> {
    if TITLE_SET.swap(false, Ordering::SeqCst) {
        let mut out = stdout();
        write!(out, "\x1b]0;\x07")?;
        out.flush()?;
    }
    Ok(())
}

/// Polls physical modifier flags on local macOS sessions ONLY so `Cmd+P` hold-cycling
/// can detect modifier release when an outer terminal swallows key-release events.
/// Never reads non-modifier keys. Returns `None` over SSH, on Linux, or when disabled.
pub fn query_os_modifier_state() -> Option<OsModifiers> {
    #[cfg(target_os = "macos")]
    {
        if std::env::var_os("TERMUL_NO_OS_MODIFIER_POLL").is_some_and(|v| v == "1") {
            return None;
        }
        if std::env::var_os("SSH_CONNECTION").is_some_and(|v| !v.is_empty())
            || std::env::var_os("SSH_TTY").is_some_and(|v| !v.is_empty())
        {
            return None;
        }
        #[link(name = "CoreGraphics", kind = "framework")]
        extern "C" {
            fn CGEventSourceFlagsState(state_id: i32) -> u64;
        }
        // OS CALL: macOS CoreGraphics `CGEventSourceFlagsState(kCGEventSourceStateCombinedSessionState)`
        // returns a bitmask of currently held modifier keys (Shift, Control, Option, Command).
        // SAFETY: Takes a single integer constant (0) and returns a 64-bit bitmask.
        let raw = unsafe { CGEventSourceFlagsState(0) };
        Some(OsModifiers {
            shift: (raw & (1u64 << 17)) != 0,
            control: (raw & (1u64 << 18)) != 0,
            alt: (raw & (1u64 << 19)) != 0,
            super_key: (raw & (1u64 << 20)) != 0,
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc52_truncation_respects_utf8_char_boundaries() {
        let s = "a€😀b";
        assert_eq!(truncate_utf8_bytes(s, 10), (s, false));
        assert_eq!(truncate_utf8_bytes(s, 9), (s, false));
        assert_eq!(truncate_utf8_bytes(s, 8), ("a€😀", true));
        assert_eq!(truncate_utf8_bytes(s, 7), ("a€", true));
        assert_eq!(truncate_utf8_bytes(s, 4), ("a€", true));
        assert_eq!(truncate_utf8_bytes(s, 3), ("a", true));
        assert_eq!(truncate_utf8_bytes(s, 0), ("", true));
    }

    #[test]
    fn sanitize_osc_title_strips_controls_and_caps_length() {
        let dirty = " \x1b]0;evil\x07\tmy\r\ntitle  ";
        assert_eq!(sanitize_osc_title(dirty), "]0;evil my  title");
        let long = "a".repeat(200);
        assert_eq!(sanitize_osc_title(&long).chars().count(), 120);
    }

    #[test]
    fn kitty_keyboard_probe_detects_alacritty_env_vars_even_with_xterm_term() {
        for var in ["ALACRITTY_WINDOW_ID", "ALACRITTY_SOCKET", "ALACRITTY_LOG"] {
            let detected = should_probe_kitty_keyboard_with(|key| match key {
                "TERM" => Some("xterm-256color".to_string()),
                k if k == var => Some("1".to_string()),
                _ => None,
            });
            assert!(detected, "expected {var} to trigger kitty keyboard probe");
        }

        let plain_xterm = should_probe_kitty_keyboard_with(|key| match key {
            "TERM" => Some("xterm-256color".to_string()),
            _ => None,
        });
        assert!(!plain_xterm);

        let empty_alacritty_var = should_probe_kitty_keyboard_with(|key| match key {
            "TERM" => Some("xterm-256color".to_string()),
            "ALACRITTY_WINDOW_ID" => Some(String::new()),
            _ => None,
        });
        assert!(!empty_alacritty_var);

        let term_alacritty = should_probe_kitty_keyboard_with(|key| match key {
            "TERM" => Some("alacritty".to_string()),
            _ => None,
        });
        assert!(term_alacritty);
    }
}
