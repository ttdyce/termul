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
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Once;
use std::time::{Duration, Instant};

/// Maximum raw UTF-8 bytes encoded into an OSC 52 clipboard sequence (~133 KiB base64).
pub const MAX_OSC52_RAW_BYTES: usize = 100 * 1024;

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

/// Returns true if the outer terminal environment may support the Kitty keyboard protocol,
/// avoiding a 2-second query timeout on dumb/test PTYs or unsupported terminals.
fn should_probe_kitty_keyboard() -> bool {
    if std::env::var_os("KITTY_WINDOW_ID").is_some()
        || std::env::var_os("GHOSTTY_RESOURCES_DIR").is_some()
        || std::env::var_os("WEZTERM_EXECUTABLE").is_some()
        || std::env::var_os("ITERM_SESSION_ID").is_some()
        || std::env::var_os("ZED_TERM").is_some()
        || std::env::var_os("VSCODE_INJECTION").is_some()
        || std::env::var_os("WT_SESSION").is_some()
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

        // Push progressive enhancement flags once on startup so modifier releases (Cmd+P cycling),
        // Shift+Enter, and Opt/Cmd + Arrow/Backspace are reported reliably without dynamic push races.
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipboardWriteResult {
    pub osc52_ok: bool,
    pub osc52_truncated: bool,
    pub native_tool: Option<&'static str>,
}

/// Sanitizes an outer terminal title string for safe OSC 0 emission.
pub fn sanitize_osc_title(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .map(|c| if matches!(c, '\r' | '\n' | '\t') { ' ' } else { c })
        .filter(|c| !c.is_control())
        .collect();
    clean.trim().chars().take(120).collect()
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

/// Clears any outer terminal title previously set by termul.
pub fn clear_outer_terminal_title() -> std::io::Result<()> {
    if TITLE_SET.swap(false, Ordering::SeqCst) {
        let mut out = stdout();
        write!(out, "\x1b]0;\x07")?;
        out.flush()?;
    }
    Ok(())
}

/// Attempts to write `text` to the native OS clipboard (`pbcopy`, `wl-copy`, `xclip`, `xsel`).
/// Returns the tool name on success, or `None` if unavailable or disabled via `TERMUL_NO_NATIVE_CLIPBOARD=1`.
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
        let wrote = if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(text.as_bytes()).is_ok()
        } else {
            false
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
pub fn write_clipboard(text: &str) -> std::io::Result<ClipboardWriteResult> {
    let osc_res = write_osc52_clipboard(text);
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

/// Opens an `http://` or `https://` URL in the system browser (`open` / `xdg-open`).
pub fn open_url_in_browser(url: &str) -> std::io::Result<()> {
    let trimmed = url.trim();
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "only http:// and https:// URLs can be opened",
        ));
    }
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

/// Polls physical OS modifier key state on macOS (`CGEventSourceFlagsState`) when running locally
/// so `Cmd+P` hold-cycling can detect modifier release even when the outer terminal intercepts
/// `Cmd+P` via custom CSI u bindings and does not emit modifier release events.
pub fn query_os_modifier_state() -> Option<crossterm::event::KeyModifiers> {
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
        // kCGEventSourceStateCombinedSessionState = 0
        let raw = unsafe { CGEventSourceFlagsState(0) };
        let mut mods = crossterm::event::KeyModifiers::empty();
        if raw & (1u64 << 17) != 0 {
            mods |= crossterm::event::KeyModifiers::SHIFT;
        }
        if raw & (1u64 << 18) != 0 {
            mods |= crossterm::event::KeyModifiers::CONTROL;
        }
        if raw & (1u64 << 19) != 0 {
            mods |= crossterm::event::KeyModifiers::ALT;
        }
        if raw & (1u64 << 20) != 0 {
            mods |= crossterm::event::KeyModifiers::SUPER;
        }
        Some(mods)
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
        let s = "a€😀b"; // 1 + 3 + 4 + 1 = 9 bytes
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
    fn native_clipboard_respects_disable_env_and_url_validation() {
        std::env::set_var("TERMUL_NO_NATIVE_CLIPBOARD", "1");
        assert_eq!(write_native_clipboard("hello"), None);

        let err = open_url_in_browser("file:///etc/passwd").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        let err2 = open_url_in_browser("javascript:alert(1)").unwrap_err();
        assert_eq!(err2.kind(), std::io::ErrorKind::InvalidInput);

        std::env::set_var("TERMUL_NO_OPEN_URL", "1");
        assert!(open_url_in_browser("https://example.com").is_ok());
    }
}
