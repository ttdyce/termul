use anyhow::{anyhow, Result};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalKind {
    Ghostty,
    Wezterm,
    Kitty,
    Alacritty,
    Iterm2,
}

impl TerminalKind {
    pub fn supports_auto_apply(self) -> bool {
        matches!(self, Self::Ghostty | Self::Kitty | Self::Alacritty)
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Ghostty => "Ghostty",
            Self::Wezterm => "WezTerm",
            Self::Kitty => "Kitty",
            Self::Alacritty => "Alacritty",
            Self::Iterm2 => "iTerm2",
        }
    }

    pub fn cli_name(self) -> &'static str {
        match self {
            Self::Ghostty => "ghostty",
            Self::Wezterm => "wezterm",
            Self::Kitty => "kitty",
            Self::Alacritty => "alacritty",
            Self::Iterm2 => "iterm2",
        }
    }

    pub fn as_managed(self) -> Option<ccore::terminal_config::ManagedTerminal> {
        match self {
            Self::Ghostty => Some(ccore::terminal_config::ManagedTerminal::Ghostty),
            Self::Kitty => Some(ccore::terminal_config::ManagedTerminal::Kitty),
            Self::Alacritty => Some(ccore::terminal_config::ManagedTerminal::Alacritty),
            Self::Wezterm | Self::Iterm2 => None,
        }
    }
}

pub const SETUP_KEYS_VERSION: u32 = 2;

const MARKER: &str = "termul Cmd shortcut passthrough";

fn fnv1a_update(hash: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *hash ^= u64::from(b);
        *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
}

/// Returns a deterministic version identifier covering `SETUP_KEYS_VERSION` and
/// every binding definition in `BINDINGS`.
pub fn setup_keys_version_id() -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for spec in &BINDINGS {
        for field in [
            spec.label,
            spec.csi_suffix,
            spec.alacritty_key,
            spec.alacritty_mods,
            spec.ghostty_line,
            spec.kitty_line,
        ] {
            fnv1a_update(&mut hash, field.as_bytes());
            fnv1a_update(&mut hash, &[0xff]);
        }
    }
    format!("v{SETUP_KEYS_VERSION}-{hash:016x}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupKeysCheck {
    pub terminal: TerminalKind,
    pub config_path: PathBuf,
    pub file_exists: bool,
    pub missing: Vec<&'static str>,
    pub already_present: Vec<&'static str>,
    pub conflicts: Vec<String>,
}

struct KeyBindingSpec {
    label: &'static str,
    csi_suffix: &'static str,
    alacritty_key: &'static str,
    alacritty_mods: &'static str,
    ghostty_line: &'static str,
    kitty_line: &'static str,
}

const BINDINGS: [KeyBindingSpec; 10] = [
    KeyBindingSpec {
        label: "Cmd+P",
        csi_suffix: "[112;9u",
        alacritty_key: "P",
        alacritty_mods: "Command",
        ghostty_line: r"keybind = super+p=text:\x1b[112;9u",
        kitty_line: r"map cmd+p send_text all \x1b[112;9u",
    },
    KeyBindingSpec {
        label: "Shift+Cmd+P",
        csi_suffix: "[112;10u",
        alacritty_key: "P",
        alacritty_mods: "Command|Shift",
        ghostty_line: r"keybind = super+shift+p=text:\x1b[112;10u",
        kitty_line: r"map cmd+shift+p send_text all \x1b[112;10u",
    },
    KeyBindingSpec {
        label: "Cmd+F",
        csi_suffix: "[102;9u",
        alacritty_key: "F",
        alacritty_mods: "Command",
        ghostty_line: r"keybind = super+f=text:\x1b[102;9u",
        kitty_line: r"map cmd+f send_text all \x1b[102;9u",
    },
    KeyBindingSpec {
        label: "Shift+Cmd+F",
        csi_suffix: "[102;10u",
        alacritty_key: "F",
        alacritty_mods: "Command|Shift",
        ghostty_line: r"keybind = super+shift+f=text:\x1b[102;10u",
        kitty_line: r"map cmd+shift+f send_text all \x1b[102;10u",
    },
    KeyBindingSpec {
        label: "Cmd+T",
        csi_suffix: "[116;9u",
        alacritty_key: "T",
        alacritty_mods: "Command",
        ghostty_line: r"keybind = super+t=text:\x1b[116;9u",
        kitty_line: r"map cmd+t send_text all \x1b[116;9u",
    },
    KeyBindingSpec {
        label: "Cmd+,",
        csi_suffix: "[44;9u",
        alacritty_key: ",",
        alacritty_mods: "Command",
        ghostty_line: r"keybind = super+comma=text:\x1b[44;9u",
        kitty_line: r"map cmd+comma send_text all \x1b[44;9u",
    },
    KeyBindingSpec {
        label: "Opt+Tab",
        csi_suffix: "[9;3u",
        alacritty_key: "Tab",
        alacritty_mods: "Option",
        ghostty_line: r"keybind = alt+tab=text:\x1b[9;3u",
        kitty_line: r"map opt+tab send_text all \x1b[9;3u",
    },
    KeyBindingSpec {
        label: "Ctrl+Tab",
        csi_suffix: "[9;5u",
        alacritty_key: "Tab",
        alacritty_mods: "Control",
        ghostty_line: r"keybind = ctrl+tab=text:\x1b[9;5u",
        kitty_line: r"map ctrl+tab send_text all \x1b[9;5u",
    },
    KeyBindingSpec {
        label: "Ctrl+Shift+Tab",
        csi_suffix: "[9;6u",
        alacritty_key: "Tab",
        alacritty_mods: "Control|Shift",
        ghostty_line: r"keybind = ctrl+shift+tab=text:\x1b[9;6u",
        kitty_line: r"map ctrl+shift+tab send_text all \x1b[9;6u",
    },
    KeyBindingSpec {
        label: "Shift+Enter",
        csi_suffix: "[13;2u",
        alacritty_key: "Return",
        alacritty_mods: "Shift",
        ghostty_line: r"keybind = shift+enter=text:\x1b[13;2u",
        kitty_line: r"map shift+enter send_text all \x1b[13;2u",
    },
];

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ApplyOutcome {
    pub created: bool,
    pub added: Vec<&'static str>,
    pub already_present: Vec<&'static str>,
    pub conflicts: Vec<String>,
}

pub fn snippet_for(terminal: TerminalKind) -> &'static str {
    match terminal {
        TerminalKind::Ghostty => {
            r#"# termul Cmd shortcut passthrough (CSI u)
keybind = super+p=text:\x1b[112;9u
keybind = super+shift+p=text:\x1b[112;10u
keybind = super+f=text:\x1b[102;9u
keybind = super+shift+f=text:\x1b[102;10u
keybind = super+t=text:\x1b[116;9u
keybind = super+comma=text:\x1b[44;9u
keybind = alt+tab=text:\x1b[9;3u
keybind = ctrl+tab=text:\x1b[9;5u
keybind = ctrl+shift+tab=text:\x1b[9;6u
keybind = shift+enter=text:\x1b[13;2u
"#
        }
        TerminalKind::Kitty => {
            r#"# termul Cmd shortcut passthrough (CSI u)
map cmd+p send_text all \x1b[112;9u
map cmd+shift+p send_text all \x1b[112;10u
map cmd+f send_text all \x1b[102;9u
map cmd+shift+f send_text all \x1b[102;10u
map cmd+t send_text all \x1b[116;9u
map cmd+comma send_text all \x1b[44;9u
map opt+tab send_text all \x1b[9;3u
map ctrl+tab send_text all \x1b[9;5u
map ctrl+shift+tab send_text all \x1b[9;6u
map shift+enter send_text all \x1b[13;2u
"#
        }
        TerminalKind::Wezterm => {
            r#"-- termul Cmd shortcut passthrough (CSI u) — add inside config.keys = { ... }
{ key = "p", mods = "SUPER", action = wezterm.action.SendString("\x1b[112;9u") },
{ key = "P", mods = "SUPER|SHIFT", action = wezterm.action.SendString("\x1b[112;10u") },
{ key = "f", mods = "SUPER", action = wezterm.action.SendString("\x1b[102;9u") },
{ key = "F", mods = "SUPER|SHIFT", action = wezterm.action.SendString("\x1b[102;10u") },
{ key = "t", mods = "SUPER", action = wezterm.action.SendString("\x1b[116;9u") },
{ key = ",", mods = "SUPER", action = wezterm.action.SendString("\x1b[44;9u") },
{ key = "Tab", mods = "ALT", action = wezterm.action.SendString("\x1b[9;3u") },
{ key = "Tab", mods = "CTRL", action = wezterm.action.SendString("\x1b[9;5u") },
{ key = "Tab", mods = "CTRL|SHIFT", action = wezterm.action.SendString("\x1b[9;6u") },
{ key = "Enter", mods = "SHIFT", action = wezterm.action.SendString("\x1b[13;2u") },
"#
        }
        TerminalKind::Alacritty => {
            r#"# termul Cmd shortcut passthrough (CSI u)
[[keyboard.bindings]]
key = "P"
mods = "Command"
chars = "\u001b[112;9u"

[[keyboard.bindings]]
key = "P"
mods = "Command|Shift"
chars = "\u001b[112;10u"

[[keyboard.bindings]]
key = "F"
mods = "Command"
chars = "\u001b[102;9u"

[[keyboard.bindings]]
key = "F"
mods = "Command|Shift"
chars = "\u001b[102;10u"

[[keyboard.bindings]]
key = "T"
mods = "Command"
chars = "\u001b[116;9u"

[[keyboard.bindings]]
key = ","
mods = "Command"
chars = "\u001b[44;9u"

[[keyboard.bindings]]
key = "Tab"
mods = "Option"
chars = "\u001b[9;3u"

[[keyboard.bindings]]
key = "Tab"
mods = "Control"
chars = "\u001b[9;5u"

[[keyboard.bindings]]
key = "Tab"
mods = "Control|Shift"
chars = "\u001b[9;6u"

[[keyboard.bindings]]
key = "Return"
mods = "Shift"
chars = "\u001b[13;2u"
"#
        }
        TerminalKind::Iterm2 => {
            r#"# termul Cmd shortcut passthrough (iTerm2)
# In iTerm2: Settings -> Profiles -> Keys -> Key Bindings -> '+' -> Action: Send Escape Sequence:
#   Cmd+P          -> [112;9u
#   Shift+Cmd+P    -> [112;10u
#   Cmd+F          -> [102;9u
#   Shift+Cmd+F    -> [102;10u
#   Cmd+T          -> [116;9u
#   Cmd+,          -> [44;9u
#   Opt+Tab        -> [9;3u
#   Ctrl+Tab       -> [9;5u
#   Ctrl+Shift+Tab -> [9;6u
#   Shift+Enter    -> [13;2u
"#
        }
    }
}

pub fn default_config_path(terminal: TerminalKind) -> Option<PathBuf> {
    match terminal {
        TerminalKind::Ghostty => ccore::terminal_config::resolve_managed_config_path(
            ccore::terminal_config::ManagedTerminal::Ghostty,
        ),
        TerminalKind::Kitty => ccore::terminal_config::resolve_managed_config_path(
            ccore::terminal_config::ManagedTerminal::Kitty,
        ),
        TerminalKind::Alacritty => ccore::terminal_config::resolve_managed_config_path(
            ccore::terminal_config::ManagedTerminal::Alacritty,
        ),
        TerminalKind::Wezterm => ccore::terminal_config::resolve_wezterm_config_path(),
        TerminalKind::Iterm2 => None,
    }
}

fn normalize_alacritty_key(key: &str) -> String {
    let lower = key.trim().to_ascii_lowercase();
    match lower.as_str() {
        "comma" => ",".to_string(),
        "enter" => "return".to_string(),
        _ => lower,
    }
}

fn normalize_alacritty_mods(mods: &str) -> Vec<String> {
    let mut parts: Vec<String> = mods
        .split('|')
        .map(|part| match part.trim().to_ascii_lowercase().as_str() {
            "super" => "command".to_string(),
            "alt" => "option".to_string(),
            "ctrl" => "control".to_string(),
            other => other.to_string(),
        })
        .filter(|s| !s.is_empty())
        .collect();
    parts.sort();
    parts.dedup();
    parts
}

fn format_alacritty_table_entries(missing: &[&KeyBindingSpec], include_marker: bool) -> String {
    let mut out = String::new();
    if include_marker {
        out.push_str("# termul Cmd shortcut passthrough (CSI u)\n");
    }
    for (idx, spec) in missing.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(&format!(
            "[[keyboard.bindings]]\nkey = \"{}\"\nmods = \"{}\"\nchars = \"\\u001b{}\"\n",
            spec.alacritty_key, spec.alacritty_mods, spec.csi_suffix
        ));
    }
    out
}

fn format_alacritty_inline_entries(
    missing: &[&KeyBindingSpec],
    include_marker: bool,
    indent: &str,
) -> String {
    let mut out = String::new();
    if include_marker {
        out.push_str(&format!("{indent}# termul Cmd shortcut passthrough (CSI u)\n"));
    }
    for spec in missing {
        out.push_str(&format!(
            "{indent}{{ key = \"{}\", mods = \"{}\", chars = \"\\u001b{}\" }},\n",
            spec.alacritty_key, spec.alacritty_mods, spec.csi_suffix
        ));
    }
    out
}

fn append_with_separator(existing: &str, block: &str) -> String {
    let mut updated = existing.to_string();
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    if !updated.is_empty() && !updated.ends_with("\n\n") {
        updated.push('\n');
    }
    updated.push_str(block);
    updated
}

struct InlineBindingsArraySpan {
    last_code_byte: Option<usize>,
    close_bracket_idx: usize,
}

fn advance_toml_string(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start..start + 3) == Some(b"\"\"\"") {
        let mut i = start + 3;
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes.get(i..i + 3) == Some(b"\"\"\"") {
                return Some(i + 3);
            }
            i += 1;
        }
        return None;
    }
    if bytes.get(start..start + 3) == Some(b"'''") {
        let mut i = start + 3;
        while i < bytes.len() {
            if bytes.get(i..i + 3) == Some(b"'''") {
                return Some(i + 3);
            }
            i += 1;
        }
        return None;
    }
    if bytes[start] == b'"' {
        let mut i = start + 1;
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == b'"' {
                return Some(i + 1);
            }
            i += 1;
        }
        return None;
    }
    if bytes[start] == b'\'' {
        let mut i = start + 1;
        while i < bytes.len() {
            if bytes[i] == b'\'' {
                return Some(i + 1);
            }
            i += 1;
        }
        return None;
    }
    None
}

fn skip_ws_and_comments(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            b'#' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            _ => break,
        }
    }
    i
}

/// Finds `bindings = [...]` inside `[keyboard]` or `keyboard.bindings = [...]` at top level.
fn find_inline_keyboard_bindings_span(src: &str) -> Option<InlineBindingsArraySpan> {
    let bytes = src.as_bytes();
    let mut i = 0usize;
    let mut in_keyboard_section = false;
    let mut brace_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut at_line_start = true;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'"' || b == b'\'' {
            i = advance_toml_string(bytes, i)?;
            at_line_start = false;
            continue;
        }
        if b == b'\n' {
            at_line_start = true;
            i += 1;
            continue;
        }
        if b == b' ' || b == b'\t' || b == b'\r' {
            i += 1;
            continue;
        }

        if at_line_start && brace_depth == 0 && bracket_depth == 0 && b == b'[' {
            let is_array_table = bytes.get(i + 1) == Some(&b'[');
            let header_start = if is_array_table { i + 2 } else { i + 1 };
            let mut j = header_start;
            while j < bytes.len() && bytes[j] != b'\n' && bytes[j] != b']' {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b']' {
                let header = src[header_start..j].trim();
                in_keyboard_section = !is_array_table && header == "keyboard";
                i = if is_array_table && bytes.get(j + 1) == Some(&b']') {
                    j + 2
                } else {
                    j + 1
                };
                at_line_start = false;
                continue;
            }
        }

        if at_line_start && brace_depth == 0 && bracket_depth == 0 {
            let matched_key_end = if in_keyboard_section && src[i..].starts_with("bindings") {
                Some(i + "bindings".len())
            } else if src[i..].starts_with("keyboard.bindings") {
                Some(i + "keyboard.bindings".len())
            } else {
                None
            };
            if let Some(mut j) = matched_key_end {
                while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
                    j += 1;
                }
                if bytes.get(j) == Some(&b'=') {
                    let open_idx = skip_ws_and_comments(bytes, j + 1);
                    if bytes.get(open_idx) == Some(&b'[') {
                        return scan_array_span(bytes, open_idx);
                    }
                }
            }
        }

        match b {
            b'{' => brace_depth += 1,
            b'}' => brace_depth = brace_depth.saturating_sub(1),
            b'[' => bracket_depth += 1,
            b']' => bracket_depth = bracket_depth.saturating_sub(1),
            _ => {}
        }
        at_line_start = false;
        i += 1;
    }
    None
}

fn scan_array_span(bytes: &[u8], open_bracket_idx: usize) -> Option<InlineBindingsArraySpan> {
    let mut i = open_bracket_idx + 1;
    let mut depth = 1usize;
    let mut last_code_byte = None;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'"' || b == b'\'' {
            let end = advance_toml_string(bytes, i)?;
            last_code_byte = Some(end - 1);
            i = end;
            continue;
        }
        match b {
            b'[' => {
                depth += 1;
                last_code_byte = Some(i);
            }
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(InlineBindingsArraySpan {
                        last_code_byte,
                        close_bracket_idx: i,
                    });
                }
                last_code_byte = Some(i);
            }
            b' ' | b'\t' | b'\r' | b'\n' => {}
            _ => {
                last_code_byte = Some(i);
            }
        }
        i += 1;
    }
    None
}

fn insert_into_inline_alacritty_bindings(
    existing: &str,
    missing: &[&KeyBindingSpec],
) -> Option<String> {
    let span = find_inline_keyboard_bindings_span(existing)?;
    let include_marker = !existing.contains(MARKER);
    let mut updated = existing.to_string();
    let mut close_idx = span.close_bracket_idx;

    if let Some(last_idx) = span.last_code_byte {
        if updated.as_bytes()[last_idx] != b',' {
            updated.insert(last_idx + 1, ',');
            close_idx += 1;
        }
    }

    let bytes = updated.as_bytes();
    let mut line_start = close_idx;
    while line_start > 0 && (bytes[line_start - 1] == b' ' || bytes[line_start - 1] == b'\t') {
        line_start -= 1;
    }
    let close_on_own_line = line_start == 0 || bytes[line_start - 1] == b'\n';
    let close_indent = &updated[line_start..close_idx];
    let entry_indent = format!("{close_indent}  ");

    if close_on_own_line {
        let insertion = format_alacritty_inline_entries(missing, include_marker, &entry_indent);
        updated.insert_str(line_start, &insertion);
    } else {
        let entries = format_alacritty_inline_entries(missing, include_marker, "  ");
        let insertion = format!("\n{entries}");
        updated.insert_str(close_idx, &insertion);
    }

    toml::from_str::<toml::Value>(&updated).ok()?;
    Some(updated)
}

fn inspect_alacritty_existing(
    existing: &str,
    path: &Path,
) -> Result<(Vec<&'static KeyBindingSpec>, Vec<&'static str>, Vec<String>)> {
    let parsed = toml::from_str::<toml::Value>(existing).map_err(|err| {
        anyhow!(
            "refusing to modify {}: existing file is not valid TOML ({err})",
            path.display()
        )
    })?;

    let existing_bindings = parsed
        .get("keyboard")
        .and_then(|k| k.get("bindings"))
        .and_then(|b| b.as_array())
        .map(|v| v.as_slice())
        .unwrap_or(&[]);

    let mut missing = Vec::new();
    let mut already_present = Vec::new();
    let mut conflicts = Vec::new();

    for spec in &BINDINGS {
        let expected_chars = format!("\u{001b}{}", spec.csi_suffix);
        let has_exact_chars = existing_bindings.iter().any(|entry| {
            entry
                .get("chars")
                .and_then(|c| c.as_str())
                .is_some_and(|c| c == expected_chars)
        });
        if has_exact_chars {
            already_present.push(spec.label);
            continue;
        }

        let target_key = normalize_alacritty_key(spec.alacritty_key);
        let target_mods = normalize_alacritty_mods(spec.alacritty_mods);
        let has_conflict = existing_bindings.iter().any(|entry| {
            let is_global = entry
                .get("mode")
                .and_then(|m| m.as_str())
                .is_none_or(|m| m.trim().is_empty());
            if !is_global {
                return false;
            }
            let key_matches = entry
                .get("key")
                .and_then(|k| k.as_str())
                .is_some_and(|k| normalize_alacritty_key(k) == target_key);
            let mods_matches = entry
                .get("mods")
                .and_then(|m| m.as_str())
                .is_some_and(|m| normalize_alacritty_mods(m) == target_mods);
            key_matches && mods_matches
        });

        if has_conflict {
            conflicts.push(format!(
                "{} ({} + {}) is already bound in {}; skipped",
                spec.label,
                spec.alacritty_key,
                spec.alacritty_mods,
                path.display()
            ));
            continue;
        }

        missing.push(spec);
    }

    Ok((missing, already_present, conflicts))
}

fn inspect_line_based_existing(
    existing: &str,
) -> (Vec<&'static KeyBindingSpec>, Vec<&'static str>) {
    let active_lines: Vec<&str> = existing
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();

    let mut missing = Vec::new();
    let mut already_present = Vec::new();
    for spec in &BINDINGS {
        if active_lines.iter().any(|l| l.contains(spec.csi_suffix)) {
            already_present.push(spec.label);
        } else {
            missing.push(spec);
        }
    }
    (missing, already_present)
}

fn plan_inspect_terminal_config(
    terminal: TerminalKind,
    path: &Path,
    existing: Option<&str>,
) -> Result<SetupKeysCheck> {
    if !terminal.supports_auto_apply() {
        return Err(anyhow!(
            "automatic apply is not supported for {:?}",
            terminal
        ));
    }

    match (terminal, existing) {
        (_, None) => Ok(SetupKeysCheck {
            terminal,
            config_path: path.to_path_buf(),
            file_exists: false,
            missing: BINDINGS.iter().map(|b| b.label).collect(),
            already_present: Vec::new(),
            conflicts: Vec::new(),
        }),
        (TerminalKind::Alacritty, Some(s)) if s.trim().is_empty() => Ok(SetupKeysCheck {
            terminal,
            config_path: path.to_path_buf(),
            file_exists: true,
            missing: BINDINGS.iter().map(|b| b.label).collect(),
            already_present: Vec::new(),
            conflicts: Vec::new(),
        }),
        (TerminalKind::Alacritty, Some(s)) => {
            let (missing, already_present, conflicts) = inspect_alacritty_existing(s, path)?;
            Ok(SetupKeysCheck {
                terminal,
                config_path: path.to_path_buf(),
                file_exists: true,
                missing: missing.into_iter().map(|b| b.label).collect(),
                already_present,
                conflicts,
            })
        }
        (TerminalKind::Ghostty | TerminalKind::Kitty, Some(s)) => {
            let (missing, already_present) = inspect_line_based_existing(s);
            Ok(SetupKeysCheck {
                terminal,
                config_path: path.to_path_buf(),
                file_exists: true,
                missing: missing.into_iter().map(|b| b.label).collect(),
                already_present,
                conflicts: Vec::new(),
            })
        }
        (TerminalKind::Wezterm | TerminalKind::Iterm2, _) => unreachable!(),
    }
}

pub fn inspect_managed_terminal_config(terminal: TerminalKind) -> Result<SetupKeysCheck> {
    let managed = terminal
        .as_managed()
        .ok_or_else(|| anyhow!("automatic apply is not supported for {:?}", terminal))?;
    let (path, existing) = ccore::terminal_config::read_managed_terminal_config(managed)?;
    plan_inspect_terminal_config(terminal, &path, existing.as_deref())
}

fn plan_apply_alacritty_config(
    existing: Option<&str>,
    path: &Path,
) -> Result<(ApplyOutcome, Option<String>)> {
    let existing = match existing {
        None => {
            return Ok((
                ApplyOutcome {
                    created: true,
                    added: BINDINGS.iter().map(|b| b.label).collect(),
                    already_present: Vec::new(),
                    conflicts: Vec::new(),
                },
                Some(snippet_for(TerminalKind::Alacritty).to_string()),
            ));
        }
        Some(s) => s,
    };

    if existing.trim().is_empty() {
        return Ok((
            ApplyOutcome {
                created: false,
                added: BINDINGS.iter().map(|b| b.label).collect(),
                already_present: Vec::new(),
                conflicts: Vec::new(),
            },
            Some(snippet_for(TerminalKind::Alacritty).to_string()),
        ));
    }

    let (missing, already_present, conflicts) = inspect_alacritty_existing(existing, path)?;
    let mut outcome = ApplyOutcome {
        created: false,
        added: Vec::new(),
        already_present,
        conflicts,
    };

    if missing.is_empty() {
        return Ok((outcome, None));
    }

    let table_block = format_alacritty_table_entries(&missing, !existing.contains(MARKER));
    let append_candidate = append_with_separator(existing, &table_block);
    let updated = if toml::from_str::<toml::Value>(&append_candidate).is_ok() {
        append_candidate
    } else if let Some(inline_candidate) = insert_into_inline_alacritty_bindings(existing, &missing)
    {
        inline_candidate
    } else {
        return Err(anyhow!(
            "could not automatically merge missing keybindings into {}; add manually:\n\n{}",
            path.display(),
            table_block
        ));
    };

    outcome.added = missing.iter().map(|b| b.label).collect();
    Ok((outcome, Some(updated)))
}

fn plan_apply_line_based_config(
    terminal: TerminalKind,
    existing: Option<&str>,
) -> Result<(ApplyOutcome, Option<String>)> {
    let existing = match existing {
        None => {
            return Ok((
                ApplyOutcome {
                    created: true,
                    added: BINDINGS.iter().map(|b| b.label).collect(),
                    already_present: Vec::new(),
                    conflicts: Vec::new(),
                },
                Some(snippet_for(terminal).to_string()),
            ));
        }
        Some(s) => s,
    };

    let (missing, already_present) = inspect_line_based_existing(existing);
    let mut outcome = ApplyOutcome {
        created: false,
        added: Vec::new(),
        already_present,
        conflicts: Vec::new(),
    };

    if missing.is_empty() {
        return Ok((outcome, None));
    }

    let mut block = String::new();
    if !existing.contains(MARKER) {
        block.push_str("# termul Cmd shortcut passthrough (CSI u)\n");
    }
    for spec in &missing {
        let line = match terminal {
            TerminalKind::Ghostty => spec.ghostty_line,
            TerminalKind::Kitty => spec.kitty_line,
            _ => unreachable!("plan_apply_line_based_config only handles Ghostty and Kitty"),
        };
        block.push_str(line);
        block.push('\n');
    }

    let updated = append_with_separator(existing, &block);
    outcome.added = missing.iter().map(|b| b.label).collect();
    Ok((outcome, Some(updated)))
}

fn plan_apply_terminal_config(
    terminal: TerminalKind,
    existing: Option<&str>,
    path: &Path,
) -> Result<(ApplyOutcome, Option<String>)> {
    match terminal {
        TerminalKind::Alacritty => plan_apply_alacritty_config(existing, path),
        TerminalKind::Ghostty | TerminalKind::Kitty => {
            plan_apply_line_based_config(terminal, existing)
        }
        TerminalKind::Wezterm | TerminalKind::Iterm2 => Err(anyhow!(
            "automatic apply is not supported for {:?}",
            terminal
        )),
    }
}

pub fn apply_managed_terminal_config(terminal: TerminalKind) -> Result<ApplyOutcome> {
    let managed = terminal
        .as_managed()
        .ok_or_else(|| anyhow!("automatic apply is not supported for {:?}", terminal))?;
    let (path, existing) = ccore::terminal_config::read_managed_terminal_config(managed)?;
    let (outcome, updated) = plan_apply_terminal_config(terminal, existing.as_deref(), &path)?;
    if let Some(body) = updated {
        ccore::terminal_config::write_managed_terminal_config(managed, &body)?;
    }
    Ok(outcome)
}

fn is_truthy_env(val: Option<&str>) -> bool {
    let Some(v) = val else {
        return false;
    };
    let trimmed = v.trim();
    !trimmed.is_empty()
        && trimmed != "0"
        && !trimmed.eq_ignore_ascii_case("false")
        && !trimmed.eq_ignore_ascii_case("no")
}

/// Detects the current outer terminal from environment variables.
/// Returns `None` over SSH so we never prompt to edit local terminal config on a remote host.
pub fn detect_current_terminal_with(mut get_var: impl FnMut(&str) -> Option<String>) -> Option<TerminalKind> {
    if get_var("SSH_CONNECTION").is_some_and(|v| !v.is_empty())
        || get_var("SSH_TTY").is_some_and(|v| !v.is_empty())
    {
        return None;
    }

    let has = |get_var: &mut dyn FnMut(&str) -> Option<String>, name: &str| {
        get_var(name).is_some_and(|v| !v.is_empty())
    };
    if has(&mut get_var, "GHOSTTY_RESOURCES_DIR") {
        return Some(TerminalKind::Ghostty);
    }
    if has(&mut get_var, "KITTY_WINDOW_ID") {
        return Some(TerminalKind::Kitty);
    }
    if has(&mut get_var, "ALACRITTY_WINDOW_ID")
        || has(&mut get_var, "ALACRITTY_SOCKET")
        || has(&mut get_var, "ALACRITTY_LOG")
    {
        return Some(TerminalKind::Alacritty);
    }
    if has(&mut get_var, "WEZTERM_EXECUTABLE") {
        return Some(TerminalKind::Wezterm);
    }
    if has(&mut get_var, "ITERM_SESSION_ID") {
        return Some(TerminalKind::Iterm2);
    }

    if let Some(tp) = get_var("TERM_PROGRAM") {
        let lp = tp.to_ascii_lowercase();
        if lp.contains("ghostty") {
            return Some(TerminalKind::Ghostty);
        }
        if lp.contains("kitty") {
            return Some(TerminalKind::Kitty);
        }
        if lp.contains("alacritty") {
            return Some(TerminalKind::Alacritty);
        }
        if lp.contains("wezterm") {
            return Some(TerminalKind::Wezterm);
        }
        if lp.contains("iterm") {
            return Some(TerminalKind::Iterm2);
        }
    }

    if let Some(term) = get_var("TERM") {
        let lt = term.to_ascii_lowercase();
        if lt.contains("ghostty") {
            return Some(TerminalKind::Ghostty);
        }
        if lt.contains("kitty") {
            return Some(TerminalKind::Kitty);
        }
        if lt.contains("alacritty") {
            return Some(TerminalKind::Alacritty);
        }
    }

    None
}

pub fn detect_current_terminal() -> Option<TerminalKind> {
    detect_current_terminal_with(ccore::host_info::terminal_env_var)
}

pub fn setup_keys_state_path() -> PathBuf {
    ccore::paths::setup_keys_state_path()
}

fn is_version_dismissed_in_toml(raw: &str, terminal: TerminalKind, version_id: &str) -> bool {
    let Ok(val) = toml::from_str::<toml::Value>(raw) else {
        return false;
    };
    val.get("dismissed")
        .and_then(|d| d.get(terminal.cli_name()))
        .and_then(|v| v.as_str())
        .is_some_and(|saved| saved == version_id)
}

fn update_dismissed_toml(
    existing_raw: Option<&str>,
    terminal: TerminalKind,
    version_id: &str,
) -> Result<String> {
    let mut root = match existing_raw {
        Some(raw) => {
            toml::from_str::<toml::map::Map<String, toml::Value>>(raw).unwrap_or_default()
        }
        None => toml::map::Map::new(),
    };
    let entry = root
        .entry("dismissed")
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
    if !entry.is_table() {
        *entry = toml::Value::Table(toml::map::Map::new());
    }
    if let Some(table) = entry.as_table_mut() {
        table.insert(
            terminal.cli_name().to_string(),
            toml::Value::String(version_id.to_string()),
        );
    }
    Ok(toml::to_string_pretty(&toml::Value::Table(root))?)
}

pub fn dismiss_current_version(terminal: TerminalKind) -> Result<()> {
    let existing = ccore::config_store::read_setup_keys_state().ok().flatten();
    let body = update_dismissed_toml(existing.as_deref(), terminal, &setup_keys_version_id())?;
    ccore::config_store::write_setup_keys_state(&body)?;
    Ok(())
}

pub fn check_startup_setup_keys_prompt() -> Option<SetupKeysCheck> {
    let no_prompt = ccore::host_info::terminal_env_var("TERMUL_NO_SETUP_KEYS_PROMPT");
    if is_truthy_env(no_prompt.as_deref()) {
        return None;
    }
    let terminal = detect_current_terminal()?;
    if !terminal.supports_auto_apply() {
        return None;
    }
    let check = inspect_managed_terminal_config(terminal).ok()?;
    if check.missing.is_empty() {
        return None;
    }
    let version_id = setup_keys_version_id();
    if let Ok(Some(state_raw)) = ccore::config_store::read_setup_keys_state() {
        if is_version_dismissed_in_toml(&state_raw, terminal, &version_id) {
            return None;
        }
    }
    Some(check)
}

pub fn format_apply_summary(terminal: TerminalKind, outcome: &ApplyOutcome) -> String {
    let mut msg = if outcome.added.is_empty() {
        format!("No new {} keybindings added", terminal.display_name())
    } else {
        let added_desc = if outcome.added.len() <= 3 {
            outcome.added.join(", ")
        } else {
            format!("{} bindings", outcome.added.len())
        };
        let verb = if outcome.created {
            "Created config with"
        } else {
            "Applied"
        };
        format!(
            "{verb} {} {} keybindings ({added_desc})",
            terminal.display_name(),
            if outcome.created { "setup-keys" } else { "missing" }
        )
    };
    if !outcome.conflicts.is_empty() {
        msg.push_str(&format!(
            "; {} conflict(s) skipped",
            outcome.conflicts.len()
        ));
    }
    if !outcome.added.is_empty() && matches!(terminal, TerminalKind::Ghostty | TerminalKind::Kitty) {
        msg.push_str(" (reload terminal to take effect)");
    }
    msg
}

pub fn run_setup_keys(terminal: TerminalKind, apply: bool) -> Result<()> {
    let snippet = snippet_for(terminal);
    if !apply {
        print!("{snippet}");
        return Ok(());
    }

    match terminal {
        TerminalKind::Ghostty | TerminalKind::Kitty | TerminalKind::Alacritty => {
            let Some(path) = default_config_path(terminal) else {
                print!("{snippet}");
                return Ok(());
            };
            let outcome = apply_managed_terminal_config(terminal)?;
            if outcome.created {
                println!(
                    "Created {} with {} termul keybindings",
                    path.display(),
                    outcome.added.len()
                );
            } else if !outcome.added.is_empty() {
                println!(
                    "Added {} missing termul keybinding(s) to {} ({})",
                    outcome.added.len(),
                    path.display(),
                    outcome.added.join(", ")
                );
            } else if outcome.conflicts.is_empty() {
                println!("All termul keybindings are already present in {}", path.display());
            } else {
                println!("No new termul keybindings added to {}", path.display());
            }
            for warning in &outcome.conflicts {
                eprintln!("Warning: {warning}");
            }
        }
        TerminalKind::Wezterm | TerminalKind::Iterm2 => {
            println!("Automatic --apply is not supported for this terminal format; add manually:\n");
            print!("{snippet}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_test_file(path: &Path) -> Result<Option<String>> {
        match std::fs::read_to_string(path) {
            Ok(s) => Ok(Some(s)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(anyhow!(
                "refusing to overwrite {}: failed to read existing config ({e})",
                path.display()
            )),
        }
    }

    fn inspect_terminal_config(terminal: TerminalKind, path: &Path) -> Result<SetupKeysCheck> {
        let existing = read_test_file(path)?;
        plan_inspect_terminal_config(terminal, path, existing.as_deref())
    }

    fn apply_terminal_config(terminal: TerminalKind, path: &Path) -> Result<ApplyOutcome> {
        let existing = read_test_file(path)?;
        let (outcome, updated) =
            plan_apply_terminal_config(terminal, existing.as_deref(), path)?;
        if let Some(body) = updated {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(path, body)?;
        }
        Ok(outcome)
    }

    fn is_version_dismissed_at(state_path: &Path, terminal: TerminalKind, version_id: &str) -> bool {
        let Ok(raw) = std::fs::read_to_string(state_path) else {
            return false;
        };
        is_version_dismissed_in_toml(&raw, terminal, version_id)
    }

    fn dismiss_version_at(state_path: &Path, terminal: TerminalKind, version_id: &str) -> Result<()> {
        let existing = std::fs::read_to_string(state_path).ok();
        let body = update_dismissed_toml(existing.as_deref(), terminal, version_id)?;
        if let Some(parent) = state_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(state_path, body)?;
        Ok(())
    }

    fn check_startup_setup_keys_prompt_with(
        no_prompt_env: Option<&str>,
        terminal: Option<TerminalKind>,
        config_path: Option<PathBuf>,
        state_path: &Path,
        version_id: &str,
    ) -> Option<SetupKeysCheck> {
        if is_truthy_env(no_prompt_env) {
            return None;
        }
        let terminal = terminal?;
        if !terminal.supports_auto_apply() {
            return None;
        }
        let config_path = config_path?;
        let check = inspect_terminal_config(terminal, &config_path).ok()?;
        if check.missing.is_empty() {
            return None;
        }
        if is_version_dismissed_at(state_path, terminal, version_id) {
            return None;
        }
        Some(check)
    }

    #[test]
    fn generates_snippets_for_all_supported_terminals() {
        for kind in [
            TerminalKind::Ghostty,
            TerminalKind::Kitty,
            TerminalKind::Wezterm,
            TerminalKind::Alacritty,
            TerminalKind::Iterm2,
        ] {
            let s = snippet_for(kind);
            assert!(s.contains("[112;9u"));
            assert!(s.contains("[112;10u"));
            assert!(s.contains("[102;9u"));
            assert!(s.contains("[102;10u"));
            assert!(s.contains("[116;9u"));
            assert!(s.contains("[44;9u"));
            assert!(s.contains("[9;3u"));
            assert!(s.contains("[9;5u"));
            assert!(s.contains("[9;6u"));
            assert!(s.contains("[13;2u"));
        }
        assert!(snippet_for(TerminalKind::Wezterm).contains(r#"key = "P", mods = "SUPER|SHIFT""#));

        let alacritty = snippet_for(TerminalKind::Alacritty);
        assert!(alacritty.contains("[[keyboard.bindings]]"));
        assert!(alacritty.contains(r#"chars = "\u001b[112;9u""#));
        assert!(!alacritty.contains(r"\x1b"));
        let parsed: toml::Value = toml::from_str(alacritty).expect("alacritty snippet must be valid TOML");
        assert_eq!(
            parsed["keyboard"]["bindings"].as_array().unwrap().len(),
            BINDINGS.len()
        );
    }

    #[test]
    fn apply_creates_missing_configs_and_is_idempotent() {
        let dir = std::env::temp_dir().join(format!("termul-setup-create-{}", uuid::Uuid::new_v4()));

        let alacritty_path = dir.join("nested").join("alacritty").join("alacritty.toml");
        let out = apply_terminal_config(TerminalKind::Alacritty, &alacritty_path).unwrap();
        assert!(out.created);
        assert_eq!(out.added.len(), BINDINGS.len());
        assert!(out.already_present.is_empty());
        assert!(out.conflicts.is_empty());
        let first = std::fs::read_to_string(&alacritty_path).unwrap();
        assert!(toml::from_str::<toml::Value>(&first).is_ok());

        let second = apply_terminal_config(TerminalKind::Alacritty, &alacritty_path).unwrap();
        assert!(!second.created);
        assert!(second.added.is_empty());
        assert_eq!(second.already_present.len(), BINDINGS.len());
        assert_eq!(std::fs::read_to_string(&alacritty_path).unwrap(), first);

        let kitty_path = dir.join("kitty").join("kitty.conf");
        let kitty_out = apply_terminal_config(TerminalKind::Kitty, &kitty_path).unwrap();
        assert!(kitty_out.created);
        assert_eq!(kitty_out.added.len(), BINDINGS.len());

        let ghostty_path = dir.join("ghostty").join("config");
        let ghostty_out = apply_terminal_config(TerminalKind::Ghostty, &ghostty_path).unwrap();
        assert!(ghostty_out.created);
        assert_eq!(ghostty_out.added.len(), BINDINGS.len());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_refuses_non_utf8_and_invalid_toml_without_touching_files() {
        let dir = std::env::temp_dir().join(format!("termul-setup-invalid-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let bad = dir.join("bad.conf");
        let raw = vec![0xff, 0xfe, b'a', b'b'];
        std::fs::write(&bad, &raw).unwrap();
        assert!(apply_terminal_config(TerminalKind::Kitty, &bad).is_err());
        assert_eq!(std::fs::read(&bad).unwrap(), raw);

        let bad_toml = dir.join("alacritty.toml");
        let bad_toml_str = "[keyboard\nbroken = ";
        std::fs::write(&bad_toml, bad_toml_str).unwrap();
        assert!(apply_terminal_config(TerminalKind::Alacritty, &bad_toml).is_err());
        assert_eq!(std::fs::read_to_string(&bad_toml).unwrap(), bad_toml_str);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn alacritty_partial_array_tables_merges_missing_and_reports_conflict() {
        let dir = std::env::temp_dir().join(format!("termul-setup-partial-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("alacritty.toml");

        // Has marker, Super alias for Cmd+P, Comma alias for Cmd+,, and a conflicting Cmd+T binding.
        let initial = r#"# termul Cmd shortcut passthrough (CSI u)
[[keyboard.bindings]]
key = "p"
mods = "Super"
chars = "\u001b[112;9u"

[[keyboard.bindings]]
key = "Comma"
mods = "Command"
chars = "\u001b[44;9u"

[[keyboard.bindings]]
key = "T"
mods = "Command"
action = "CreateNewTab"
"#;
        std::fs::write(&path, initial).unwrap();

        let out = apply_terminal_config(TerminalKind::Alacritty, &path).unwrap();
        assert!(!out.created);
        assert_eq!(out.already_present, vec!["Cmd+P", "Cmd+,"]);
        assert_eq!(
            out.added,
            vec![
                "Shift+Cmd+P",
                "Cmd+F",
                "Shift+Cmd+F",
                "Opt+Tab",
                "Ctrl+Tab",
                "Ctrl+Shift+Tab",
                "Shift+Enter",
            ]
        );
        assert_eq!(out.conflicts.len(), 1);
        assert!(out.conflicts[0].contains("Cmd+T"));

        let updated = std::fs::read_to_string(&path).unwrap();
        let parsed: toml::Value = toml::from_str(&updated).expect("merged TOML must be valid");
        let arr = parsed["keyboard"]["bindings"].as_array().unwrap();
        // 3 original + 7 added = 10 (conflicting Cmd+T was not duplicated)
        assert_eq!(arr.len(), 10);
        assert!(updated.contains("[112;10u"));
        assert!(updated.contains("[102;9u"));
        assert!(updated.contains("[102;10u"));
        assert!(updated.contains("[9;3u"));
        assert!(updated.contains("[9;5u"));
        assert!(updated.contains("[9;6u"));
        assert!(updated.contains("[13;2u"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn alacritty_partial_inline_bindings_array_merges_valid_toml() {
        let dir = std::env::temp_dir().join(format!("termul-setup-inline-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("alacritty.toml");

        let initial = r#"[font]
size = 13.0

[keyboard]
bindings = [
  { key = "P", mods = "Command", chars = "\u001b[112;9u" } # no trailing comma
]
"#;
        std::fs::write(&path, initial).unwrap();

        let out = apply_terminal_config(TerminalKind::Alacritty, &path).unwrap();
        assert!(!out.created);
        assert_eq!(out.already_present, vec!["Cmd+P"]);
        assert_eq!(out.added.len(), BINDINGS.len() - 1);
        assert!(out.conflicts.is_empty());

        let updated = std::fs::read_to_string(&path).unwrap();
        assert!(updated.contains("# no trailing comma"));
        let parsed: toml::Value = toml::from_str(&updated).expect("inline merged TOML must be valid");
        assert_eq!(parsed["keyboard"]["bindings"].as_array().unwrap().len(), BINDINGS.len());

        // Second run is idempotent
        let second = apply_terminal_config(TerminalKind::Alacritty, &path).unwrap();
        assert!(second.added.is_empty());
        assert_eq!(second.already_present.len(), BINDINGS.len());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), updated);

        // Empty inline bindings = []
        let empty_path = dir.join("empty.toml");
        std::fs::write(&empty_path, "[keyboard]\nbindings = []\n").unwrap();
        let empty_out = apply_terminal_config(TerminalKind::Alacritty, &empty_path).unwrap();
        assert_eq!(empty_out.added.len(), BINDINGS.len());
        let empty_parsed: toml::Value =
            toml::from_str(&std::fs::read_to_string(&empty_path).unwrap()).unwrap();
        assert_eq!(
            empty_parsed["keyboard"]["bindings"].as_array().unwrap().len(),
            BINDINGS.len()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ghostty_and_kitty_partial_configs_append_only_missing_and_stay_idempotent() {
        let dir = std::env::temp_dir().join(format!("termul-setup-gk-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let kitty = dir.join("kitty.conf");
        std::fs::write(
            &kitty,
            "# termul Cmd shortcut passthrough\nfont_size 13\nmap cmd+p send_text all \\x1b[112;9u\n",
        )
        .unwrap();
        let out = apply_terminal_config(TerminalKind::Kitty, &kitty).unwrap();
        assert_eq!(out.already_present, vec!["Cmd+P"]);
        assert_eq!(out.added.len(), BINDINGS.len() - 1);
        let text = std::fs::read_to_string(&kitty).unwrap();
        assert_eq!(text.matches("[112;9u").count(), 1);
        assert!(text.contains("[9;3u"));
        assert!(text.contains("[9;5u"));
        assert!(text.contains("[9;6u"));

        let second = apply_terminal_config(TerminalKind::Kitty, &kitty).unwrap();
        assert!(second.added.is_empty());
        assert_eq!(std::fs::read_to_string(&kitty).unwrap(), text);

        let ghostty = dir.join("config");
        std::fs::write(&ghostty, "keybind = super+f=text:\\x1b[102;9u\n").unwrap();
        let gout = apply_terminal_config(TerminalKind::Ghostty, &ghostty).unwrap();
        assert_eq!(gout.already_present, vec!["Cmd+F"]);
        assert_eq!(gout.added.len(), BINDINGS.len() - 1);
        let gtext = std::fs::read_to_string(&ghostty).unwrap();
        assert_eq!(gtext.matches("[102;9u").count(), 1);
        assert!(gtext.contains("[44;9u"));
        assert!(gtext.contains("[9;5u"));
        assert!(gtext.contains("[9;6u"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn alacritty_conflicting_shift_return_is_reported_not_duplicated() {
        let dir =
            std::env::temp_dir().join(format!("termul-setup-shift-ret-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("alacritty.toml");

        let initial = r#"[[keyboard.bindings]]
key = "Return"
mods = "Shift"
chars = "\n"
"#;
        std::fs::write(&path, initial).unwrap();

        let out = apply_terminal_config(TerminalKind::Alacritty, &path).unwrap();
        assert_eq!(out.conflicts.len(), 1);
        assert!(out.conflicts[0].contains("Shift+Enter"));
        assert!(!out.added.contains(&"Shift+Enter"));

        let updated = std::fs::read_to_string(&path).unwrap();
        assert!(!updated.contains("[13;2u"));
        let parsed: toml::Value = toml::from_str(&updated).expect("merged TOML must be valid");
        assert_eq!(
            parsed["keyboard"]["bindings"].as_array().unwrap().len(),
            BINDINGS.len()
        );

        // Also check "Enter" alias matches during conflict detection.
        let enter_path = dir.join("alacritty-enter.toml");
        std::fs::write(
            &enter_path,
            "[[keyboard.bindings]]\nkey = \"Enter\"\nmods = \"Shift\"\nchars = \"\\n\"\n",
        )
        .unwrap();
        let enter_out = apply_terminal_config(TerminalKind::Alacritty, &enter_path).unwrap();
        assert_eq!(enter_out.conflicts.len(), 1);
        assert!(enter_out.conflicts[0].contains("Shift+Enter"));
        assert!(!enter_out.added.contains(&"Shift+Enter"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detects_terminal_and_suppresses_over_ssh() {
        let ghostty = detect_current_terminal_with(|k| match k {
            "GHOSTTY_RESOURCES_DIR" => Some("/Applications/Ghostty.app".into()),
            _ => None,
        });
        assert_eq!(ghostty, Some(TerminalKind::Ghostty));

        let kitty = detect_current_terminal_with(|k| match k {
            "KITTY_WINDOW_ID" => Some("1".into()),
            _ => None,
        });
        assert_eq!(kitty, Some(TerminalKind::Kitty));

        for var in ["ALACRITTY_WINDOW_ID", "ALACRITTY_SOCKET", "ALACRITTY_LOG"] {
            let alacritty = detect_current_terminal_with(|k| match k {
                "TERM" => Some("xterm-256color".into()),
                name if name == var => Some("1".into()),
                _ => None,
            });
            assert_eq!(alacritty, Some(TerminalKind::Alacritty), "via {var}");
        }

        let via_tp = detect_current_terminal_with(|k| match k {
            "TERM_PROGRAM" => Some("WezTerm".into()),
            _ => None,
        });
        assert_eq!(via_tp, Some(TerminalKind::Wezterm));

        let via_term = detect_current_terminal_with(|k| match k {
            "TERM" => Some("alacritty-direct".into()),
            _ => None,
        });
        assert_eq!(via_term, Some(TerminalKind::Alacritty));

        let ssh = detect_current_terminal_with(|k| match k {
            "SSH_CONNECTION" => Some("1.2.3.4 22 5.6.7.8 22".into()),
            "ALACRITTY_WINDOW_ID" => Some("1".into()),
            _ => None,
        });
        assert_eq!(ssh, None);

        let ssh_tty = detect_current_terminal_with(|k| match k {
            "SSH_TTY" => Some("/dev/pts/0".into()),
            "KITTY_WINDOW_ID" => Some("1".into()),
            _ => None,
        });
        assert_eq!(ssh_tty, None);
    }

    #[test]
    fn inspect_terminal_config_handles_missing_v1_complete_and_conflict_only() {
        let dir = std::env::temp_dir().join(format!("termul-setup-inspect-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("alacritty.toml");

        // Missing file -> all bindings missing, file_exists = false
        let missing = inspect_terminal_config(TerminalKind::Alacritty, &path).unwrap();
        assert!(!missing.file_exists);
        assert_eq!(missing.missing.len(), BINDINGS.len());
        assert!(missing.already_present.is_empty());

        // Older v1 config (9 bindings, missing Shift+Enter)
        let v1: String = snippet_for(TerminalKind::Alacritty)
            .split("[[keyboard.bindings]]")
            .filter(|chunk| !chunk.contains("[13;2u"))
            .collect::<Vec<_>>()
            .join("[[keyboard.bindings]]");
        std::fs::write(&path, &v1).unwrap();
        let v1_check = inspect_terminal_config(TerminalKind::Alacritty, &path).unwrap();
        assert!(v1_check.file_exists);
        assert_eq!(v1_check.missing, vec!["Shift+Enter"]);
        assert_eq!(v1_check.already_present.len(), BINDINGS.len() - 1);
        assert!(v1_check.conflicts.is_empty());

        // Complete config -> nothing missing
        std::fs::write(&path, snippet_for(TerminalKind::Alacritty)).unwrap();
        let full = inspect_terminal_config(TerminalKind::Alacritty, &path).unwrap();
        assert!(full.file_exists);
        assert!(full.missing.is_empty());
        assert_eq!(full.already_present.len(), BINDINGS.len());

        // Conflict-only config (9 exact + conflicting Shift+Return) -> missing is empty, conflict recorded
        let conflict_only = format!(
            "{v1}\n[[keyboard.bindings]]\nkey = \"Return\"\nmods = \"Shift\"\nchars = \"\\n\"\n"
        );
        std::fs::write(&path, conflict_only).unwrap();
        let conflict_check = inspect_terminal_config(TerminalKind::Alacritty, &path).unwrap();
        assert!(conflict_check.missing.is_empty());
        assert_eq!(conflict_check.conflicts.len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dismissal_persists_per_version_and_gates_startup_prompt() {
        let dir = std::env::temp_dir().join(format!("termul-setup-dismiss-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("alacritty.toml");
        let state = dir.join("setup-keys-state.toml");
        let ver = setup_keys_version_id();

        // Initially prompts when config is missing
        let check = check_startup_setup_keys_prompt_with(
            None,
            Some(TerminalKind::Alacritty),
            Some(cfg.clone()),
            &state,
            &ver,
        );
        assert!(check.is_some());

        // Env opt-out suppresses prompt
        assert!(check_startup_setup_keys_prompt_with(
            Some("1"),
            Some(TerminalKind::Alacritty),
            Some(cfg.clone()),
            &state,
            &ver,
        )
        .is_none());

        // Non-auto-apply terminal never prompts
        assert!(check_startup_setup_keys_prompt_with(
            None,
            Some(TerminalKind::Wezterm),
            Some(dir.join("wezterm.lua")),
            &state,
            &ver,
        )
        .is_none());

        // Dismissing current version suppresses prompt for this version only
        assert!(!is_version_dismissed_at(&state, TerminalKind::Alacritty, &ver));
        dismiss_version_at(&state, TerminalKind::Alacritty, &ver).unwrap();
        assert!(is_version_dismissed_at(&state, TerminalKind::Alacritty, &ver));
        assert!(check_startup_setup_keys_prompt_with(
            None,
            Some(TerminalKind::Alacritty),
            Some(cfg.clone()),
            &state,
            &ver,
        )
        .is_none());

        // Different version ID prompts again
        let next_ver = "v999-0000000000000001";
        assert!(!is_version_dismissed_at(&state, TerminalKind::Alacritty, next_ver));
        assert!(check_startup_setup_keys_prompt_with(
            None,
            Some(TerminalKind::Alacritty),
            Some(cfg),
            &state,
            next_ver,
        )
        .is_some());

        // Conflict-only config does not nag
        let conflict_cfg = dir.join("conflict.toml");
        let v1: String = snippet_for(TerminalKind::Alacritty)
            .split("[[keyboard.bindings]]")
            .filter(|chunk| !chunk.contains("[13;2u"))
            .collect::<Vec<_>>()
            .join("[[keyboard.bindings]]");
        std::fs::write(
            &conflict_cfg,
            format!("{v1}\n[[keyboard.bindings]]\nkey = \"Return\"\nmods = \"Shift\"\nchars = \"\\n\"\n"),
        )
        .unwrap();
        assert!(check_startup_setup_keys_prompt_with(
            None,
            Some(TerminalKind::Alacritty),
            Some(conflict_cfg),
            &state,
            next_ver,
        )
        .is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
