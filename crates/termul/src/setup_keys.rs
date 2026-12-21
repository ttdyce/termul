use anyhow::{anyhow, Result};
use clap::ValueEnum;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum TerminalKind {
    Ghostty,
    Wezterm,
    Kitty,
    Alacritty,
    Iterm2,
}

const MARKER: &str = "termul Cmd shortcut passthrough";

struct KeyBindingSpec {
    label: &'static str,
    csi_suffix: &'static str,
    alacritty_key: &'static str,
    alacritty_mods: &'static str,
    ghostty_line: &'static str,
    kitty_line: &'static str,
}

const BINDINGS: [KeyBindingSpec; 9] = [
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
"#
        }
    }
}

fn xdg_config_base(home: &Path) -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        let p = PathBuf::from(xdg);
        if p.is_absolute() {
            return p;
        }
    }
    home.join(".config")
}

pub fn default_config_path(terminal: TerminalKind) -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    let cfg_base = xdg_config_base(&home);
    match terminal {
        TerminalKind::Ghostty => {
            let xdg_path = cfg_base.join("ghostty").join("config");
            #[cfg(target_os = "macos")]
            {
                let mac_path = home
                    .join("Library")
                    .join("Application Support")
                    .join("com.mitchellh.ghostty")
                    .join("config");
                if mac_path.exists() || !xdg_path.exists() {
                    return Some(mac_path);
                }
            }
            Some(xdg_path)
        }
        TerminalKind::Kitty => Some(cfg_base.join("kitty").join("kitty.conf")),
        TerminalKind::Wezterm => Some(cfg_base.join("wezterm").join("wezterm.lua")),
        TerminalKind::Alacritty => Some(cfg_base.join("alacritty").join("alacritty.toml")),
        TerminalKind::Iterm2 => None,
    }
}

fn ensure_parent_dir(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    Ok(())
}

enum ExistingFile {
    Missing,
    Present(String),
}

fn read_existing_config(path: &Path) -> Result<ExistingFile> {
    match std::fs::read_to_string(path) {
        Ok(s) => Ok(ExistingFile::Present(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(ExistingFile::Missing),
        Err(e) => Err(anyhow!(
            "refusing to overwrite {}: failed to read existing config ({e})",
            path.display()
        )),
    }
}

fn normalize_alacritty_key(key: &str) -> String {
    let lower = key.trim().to_ascii_lowercase();
    if lower == "comma" {
        ",".to_string()
    } else {
        lower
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

fn apply_alacritty_config(path: &Path) -> Result<ApplyOutcome> {
    let existing = match read_existing_config(path)? {
        ExistingFile::Missing => {
            ensure_parent_dir(path)?;
            std::fs::write(path, snippet_for(TerminalKind::Alacritty))?;
            return Ok(ApplyOutcome {
                created: true,
                added: BINDINGS.iter().map(|b| b.label).collect(),
                already_present: Vec::new(),
                conflicts: Vec::new(),
            });
        }
        ExistingFile::Present(s) => s,
    };

    if existing.trim().is_empty() {
        std::fs::write(path, snippet_for(TerminalKind::Alacritty))?;
        return Ok(ApplyOutcome {
            created: false,
            added: BINDINGS.iter().map(|b| b.label).collect(),
            already_present: Vec::new(),
            conflicts: Vec::new(),
        });
    }

    let parsed = toml::from_str::<toml::Value>(&existing).map_err(|err| {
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

    let mut outcome = ApplyOutcome::default();
    let mut missing = Vec::new();

    for spec in &BINDINGS {
        let expected_chars = format!("\u{001b}{}", spec.csi_suffix);
        let has_exact_chars = existing_bindings.iter().any(|entry| {
            entry
                .get("chars")
                .and_then(|c| c.as_str())
                .is_some_and(|c| c == expected_chars)
        });
        if has_exact_chars {
            outcome.already_present.push(spec.label);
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
            outcome.conflicts.push(format!(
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

    if missing.is_empty() {
        return Ok(outcome);
    }

    let table_block = format_alacritty_table_entries(&missing, !existing.contains(MARKER));
    let append_candidate = append_with_separator(&existing, &table_block);
    let updated = if toml::from_str::<toml::Value>(&append_candidate).is_ok() {
        append_candidate
    } else if let Some(inline_candidate) = insert_into_inline_alacritty_bindings(&existing, &missing)
    {
        inline_candidate
    } else {
        return Err(anyhow!(
            "could not automatically merge missing keybindings into {}; add manually:\n\n{}",
            path.display(),
            table_block
        ));
    };

    std::fs::write(path, updated)?;
    outcome.added = missing.iter().map(|b| b.label).collect();
    Ok(outcome)
}

fn apply_line_based_config(terminal: TerminalKind, path: &Path) -> Result<ApplyOutcome> {
    let existing = match read_existing_config(path)? {
        ExistingFile::Missing => {
            ensure_parent_dir(path)?;
            std::fs::write(path, snippet_for(terminal))?;
            return Ok(ApplyOutcome {
                created: true,
                added: BINDINGS.iter().map(|b| b.label).collect(),
                already_present: Vec::new(),
                conflicts: Vec::new(),
            });
        }
        ExistingFile::Present(s) => s,
    };

    let active_lines: Vec<&str> = existing
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();

    let mut outcome = ApplyOutcome::default();
    let mut missing = Vec::new();
    for spec in &BINDINGS {
        if active_lines.iter().any(|l| l.contains(spec.csi_suffix)) {
            outcome.already_present.push(spec.label);
        } else {
            missing.push(spec);
        }
    }

    if missing.is_empty() {
        return Ok(outcome);
    }

    let mut block = String::new();
    if !existing.contains(MARKER) {
        block.push_str("# termul Cmd shortcut passthrough (CSI u)\n");
    }
    for spec in &missing {
        let line = match terminal {
            TerminalKind::Ghostty => spec.ghostty_line,
            TerminalKind::Kitty => spec.kitty_line,
            _ => unreachable!("apply_line_based_config only handles Ghostty and Kitty"),
        };
        block.push_str(line);
        block.push('\n');
    }

    let updated = append_with_separator(&existing, &block);
    std::fs::write(path, updated)?;
    outcome.added = missing.iter().map(|b| b.label).collect();
    Ok(outcome)
}

pub fn apply_terminal_config(terminal: TerminalKind, path: &Path) -> Result<ApplyOutcome> {
    match terminal {
        TerminalKind::Alacritty => apply_alacritty_config(path),
        TerminalKind::Ghostty | TerminalKind::Kitty => apply_line_based_config(terminal, path),
        TerminalKind::Wezterm | TerminalKind::Iterm2 => Err(anyhow!(
            "automatic apply is not supported for {:?}",
            terminal
        )),
    }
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
            let outcome = apply_terminal_config(terminal, &path)?;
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
            vec!["Shift+Cmd+P", "Cmd+F", "Shift+Cmd+F", "Opt+Tab", "Ctrl+Tab", "Ctrl+Shift+Tab"]
        );
        assert_eq!(out.conflicts.len(), 1);
        assert!(out.conflicts[0].contains("Cmd+T"));

        let updated = std::fs::read_to_string(&path).unwrap();
        let parsed: toml::Value = toml::from_str(&updated).expect("merged TOML must be valid");
        let arr = parsed["keyboard"]["bindings"].as_array().unwrap();
        // 3 original + 6 added = 9 (conflicting Cmd+T was not duplicated)
        assert_eq!(arr.len(), 9);
        assert!(updated.contains("[112;10u"));
        assert!(updated.contains("[102;9u"));
        assert!(updated.contains("[102;10u"));
        assert!(updated.contains("[9;3u"));
        assert!(updated.contains("[9;5u"));
        assert!(updated.contains("[9;6u"));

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
}
