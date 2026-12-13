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

/// Maximum raw UTF-8 bytes encoded into an OSC 52 clipboard sequence (~133 KiB base64).
pub const MAX_OSC52_RAW_BYTES: usize = 100 * 1024;

static TERMINAL_ACTIVE: AtomicBool = AtomicBool::new(false);
static KITTY_ACTIVE: AtomicBool = AtomicBool::new(false);
static KITTY_CYCLING_PUSHED: AtomicBool = AtomicBool::new(false);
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

/// Idempotently restores the outer terminal from raw mode, alternate screen,
/// mouse capture, bracketed paste, Kitty keyboard protocol, and custom cursor styles.
pub fn restore_terminal() {
    if !TERMINAL_ACTIVE.swap(false, Ordering::SeqCst) {
        return;
    }
    let mut out = stdout();
    if KITTY_CYCLING_PUSHED.swap(false, Ordering::SeqCst) {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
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

/// Returns true if the outer terminal environment may support the Kitty keyboard protocol,
/// avoiding a 2-second query timeout on dumb/test PTYs or unsupported terminals.
fn should_probe_kitty_keyboard() -> bool {
    if std::env::var_os("KITTY_WINDOW_ID").is_some()
        || std::env::var_os("GHOSTTY_RESOURCES_DIR").is_some()
        || std::env::var_os("WEZTERM_EXECUTABLE").is_some()
    {
        return true;
    }
    if let Ok(tp) = std::env::var("TERM_PROGRAM") {
        let lp = tp.to_ascii_lowercase();
        if lp.contains("ghostty")
            || lp.contains("kitty")
            || lp.contains("wezterm")
            || lp.contains("iterm")
            || lp.contains("alacritty")
            || lp.contains("rio")
        {
            return true;
        }
    }
    if let Ok(term) = std::env::var("TERM") {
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

/// RAII terminal guard enabling raw mode, alternate screen, mouse capture,
/// bracketed paste, and Kitty keyboard protocol (`DISAMBIGUATE_ESCAPE_CODES`) where supported.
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

        // Only push DISAMBIGUATE_ESCAPE_CODES (never REPORT_ALL_KEYS_AS_ESCAPE_CODES without
        // REPORT_ALTERNATE_KEYS, which breaks shifted ASCII typing and emits bare modifier keys),
        // and only when the terminal advertises Kitty keyboard protocol support.
        let supports_kitty =
            should_probe_kitty_keyboard() && supports_keyboard_enhancement().unwrap_or(false);
        if supports_kitty
            && execute!(
                out,
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )
            .is_ok()
        {
            KITTY_ACTIVE.store(true, Ordering::SeqCst);
        }

        Ok(Self)
    }
}

/// Temporarily enables Kitty modifier-release tracking while cycling inside Quick Switcher
/// so releasing `Cmd` commits the highlighted item cleanly without affecting normal typing.
pub fn set_kitty_modifier_release_tracking(enabled: bool) {
    if !KITTY_ACTIVE.load(Ordering::SeqCst) {
        return;
    }
    let mut out = stdout();
    if enabled {
        if !KITTY_CYCLING_PUSHED.swap(true, Ordering::SeqCst) {
            let _ = execute!(
                out,
                PushKeyboardEnhancementFlags(
                    KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                        | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
                        | KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
                        | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
                )
            );
            let _ = out.flush();
        }
    } else if KITTY_CYCLING_PUSHED.swap(false, Ordering::SeqCst) {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
        let _ = out.flush();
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

/// Writes `text` to the outer terminal's system clipboard using OSC 52, capping payload size.
/// Returns `Ok(true)` if the payload was truncated to `MAX_OSC52_RAW_BYTES`.
pub fn write_osc52_clipboard(text: &str) -> std::io::Result<bool> {
    let (capped, truncated) = truncate_utf8_bytes(text, MAX_OSC52_RAW_BYTES);
    let encoded = base64::engine::general_purpose::STANDARD.encode(capped.as_bytes());
    let mut out = stdout();
    write!(out, "\x1b]52;c;{encoded}\x07")?;
    out.flush()?;
    Ok(truncated)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc52_truncation_respects_utf8_char_boundaries() {
        let s = "a€😀b"; // 1 + 3 + 4 + 1 = 9 bytes
        assert_eq!(truncate_utf8_bytes(s, 10), (s, false));
        assert_eq!(truncate_utf8_bytes(s, 9), (s, false));
        assert_eq!(truncate_utf8_bytes(s, 8), ("a€😀", true));
        assert_eq!(truncate_utf8_bytes(s, 7), ("a€", true));
        assert_eq!(truncate_utf8_bytes(s, 4), ("a€", true));
        assert_eq!(truncate_utf8_bytes(s, 3), ("a", true));
        assert_eq!(truncate_utf8_bytes(s, 0), ("", true));
    }
}
