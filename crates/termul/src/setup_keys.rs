use anyhow::{anyhow, Result};
use clap::ValueEnum;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum TerminalKind {
    Ghostty,
    Wezterm,
    Kitty,
    Iterm2,
}

const MARKER: &str = "termul Cmd shortcut passthrough";

pub fn snippet_for(terminal: TerminalKind) -> &'static str {
    match terminal {
        TerminalKind::Ghostty => {
            r#"# termul Cmd shortcut passthrough (CSI u)
keybind = super+p=text:\x1b[112;9u
keybind = super+shift+p=text:\x1b[112;10u
keybind = super+f=text:\x1b[102;9u
keybind = super+t=text:\x1b[116;9u
"#
        }
        TerminalKind::Kitty => {
            r#"# termul Cmd shortcut passthrough (CSI u)
map cmd+p send_text all \x1b[112;9u
map cmd+shift+p send_text all \x1b[112;10u
map cmd+f send_text all \x1b[102;9u
map cmd+t send_text all \x1b[116;9u
"#
        }
        TerminalKind::Wezterm => {
            r#"-- termul Cmd shortcut passthrough (CSI u) — add inside config.keys = { ... }
{ key = "p", mods = "SUPER", action = wezterm.action.SendString("\x1b[112;9u") },
{ key = "P", mods = "SUPER|SHIFT", action = wezterm.action.SendString("\x1b[112;10u") },
{ key = "f", mods = "SUPER", action = wezterm.action.SendString("\x1b[102;9u") },
{ key = "t", mods = "SUPER", action = wezterm.action.SendString("\x1b[116;9u") },
"#
        }
        TerminalKind::Iterm2 => {
            r#"# termul Cmd shortcut passthrough (iTerm2)
# In iTerm2: Settings -> Profiles -> Keys -> Key Bindings -> '+' -> Action: Send Escape Sequence:
#   Cmd+P       -> [112;9u
#   Shift+Cmd+P -> [112;10u
#   Cmd+F       -> [102;9u
#   Cmd+T       -> [116;9u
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
        TerminalKind::Iterm2 => None,
    }
}

/// Applies `snippet` to `path` idempotently without ever wiping an unreadable/non-UTF-8 file.
pub fn apply_snippet_to_path(path: &Path, snippet: &str) -> Result<bool> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let existing = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            return Err(anyhow!(
                "refusing to overwrite {}: failed to read existing config ({e})",
                path.display()
            ));
        }
    };
    if existing.contains(MARKER) {
        return Ok(false);
    }
    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push('\n');
    updated.push_str(snippet);
    std::fs::write(path, updated)?;
    Ok(true)
}

pub fn run_setup_keys(terminal: TerminalKind, apply: bool) -> Result<()> {
    let snippet = snippet_for(terminal);
    if !apply {
        print!("{snippet}");
        return Ok(());
    }

    match terminal {
        TerminalKind::Ghostty | TerminalKind::Kitty => {
            let Some(path) = default_config_path(terminal) else {
                print!("{snippet}");
                return Ok(());
            };
            if apply_snippet_to_path(&path, snippet)? {
                println!("Appended termul keybindings to {}", path.display());
            } else {
                println!("termul keybindings already present in {}", path.display());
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
            TerminalKind::Iterm2,
        ] {
            let s = snippet_for(kind);
            assert!(s.contains("[112;9u"));
            assert!(s.contains("[112;10u"));
            assert!(s.contains("[102;9u"));
            assert!(s.contains("[116;9u"));
        }
        assert!(snippet_for(TerminalKind::Wezterm).contains(r#"key = "P", mods = "SUPER|SHIFT""#));
    }

    #[test]
    fn apply_refuses_to_wipe_non_utf8_config_and_is_idempotent() {
        let dir = std::env::temp_dir().join(format!("termul-setup-keys-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        // Non-UTF-8 file must return Err and remain untouched
        let bad = dir.join("bad.conf");
        let raw = vec![0xff, 0xfe, b'a', b'b'];
        std::fs::write(&bad, &raw).unwrap();
        let err = apply_snippet_to_path(&bad, snippet_for(TerminalKind::Kitty));
        assert!(err.is_err());
        assert_eq!(std::fs::read(&bad).unwrap(), raw);

        // Valid file gets appended once, second call is a no-op
        let ok = dir.join("kitty.conf");
        std::fs::write(&ok, "font_size 13\n").unwrap();
        assert!(apply_snippet_to_path(&ok, snippet_for(TerminalKind::Kitty)).unwrap());
        let first = std::fs::read_to_string(&ok).unwrap();
        assert!(first.contains("font_size 13"));
        assert!(first.contains(MARKER));
        assert!(!apply_snippet_to_path(&ok, snippet_for(TerminalKind::Kitty)).unwrap());
        assert_eq!(std::fs::read_to_string(&ok).unwrap(), first);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
