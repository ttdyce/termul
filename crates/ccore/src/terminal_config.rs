//! Managed terminal emulator config reader/writer (for `termul setup-keys`).
//!
//! What this module does:
//! - Resolves, reads, and writes ONLY the configuration file of one of three
//!   hardcoded terminal emulators: Ghostty, Kitty, or Alacritty.
//! - Provides a read-only path helper for WezTerm (`resolve_wezterm_config_path`)
//!   so `termul setup-keys wezterm` can print instructions.
//!
//! What this module refuses to do:
//! - Does not accept arbitrary file paths from callers.
//! - Rejects files larger than `policy::MAX_TERMINAL_CONFIG_BYTES`.

use crate::host_info;
use crate::policy;
use anyhow::{anyhow, Result};
use std::path::{Path, PathBuf};

/// The only terminal emulators whose config files `termul` is allowed to edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedTerminal {
    Ghostty,
    Kitty,
    Alacritty,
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

/// Resolves the default config file path for a managed terminal emulator.
pub fn resolve_managed_config_path(terminal: ManagedTerminal) -> Option<PathBuf> {
    let home = host_info::home_dir()?;
    let cfg_base = xdg_config_base(&home);
    match terminal {
        ManagedTerminal::Ghostty => {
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
        ManagedTerminal::Kitty => Some(cfg_base.join("kitty").join("kitty.conf")),
        ManagedTerminal::Alacritty => Some(cfg_base.join("alacritty").join("alacritty.toml")),
    }
}

/// Resolves the default WezTerm config path for display purposes only.
/// `ccore` does not edit WezTerm configs.
pub fn resolve_wezterm_config_path() -> Option<PathBuf> {
    let home = host_info::home_dir()?;
    let cfg_base = xdg_config_base(&home);
    Some(cfg_base.join("wezterm").join("wezterm.lua"))
}

/// Reads the existing config file for `terminal`.
/// Returns `(resolved_path, None)` if the file does not yet exist.
pub fn read_managed_terminal_config(terminal: ManagedTerminal) -> Result<(PathBuf, Option<String>)> {
    let path = match resolve_managed_config_path(terminal) {
        Some(p) => p,
        None => return Err(anyhow!("cannot determine config path (HOME is not set)")),
    };

    let meta = match std::fs::metadata(&path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok((path, None)),
        Err(err) => {
            return Err(anyhow!(
                "refusing to overwrite {}: failed to read existing config ({err})",
                path.display()
            ));
        }
    };

    if meta.len() > policy::MAX_TERMINAL_CONFIG_BYTES as u64 {
        return Err(anyhow!(
            "refusing to read {}: file exceeds {} bytes",
            path.display(),
            policy::MAX_TERMINAL_CONFIG_BYTES
        ));
    }

    match std::fs::read_to_string(&path) {
        Ok(content) => Ok((path, Some(content))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok((path, None)),
        Err(err) => Err(anyhow!(
            "refusing to overwrite {}: failed to read existing config ({err})",
            path.display()
        )),
    }
}

/// Writes `content` to the resolved config file for `terminal`, creating its parent directory
/// if missing. Rejects content larger than `policy::MAX_TERMINAL_CONFIG_BYTES`.
pub fn write_managed_terminal_config(terminal: ManagedTerminal, content: &str) -> Result<PathBuf> {
    if content.len() > policy::MAX_TERMINAL_CONFIG_BYTES {
        return Err(anyhow!(
            "refusing to write config: content exceeds {} bytes",
            policy::MAX_TERMINAL_CONFIG_BYTES
        ));
    }

    let path = match resolve_managed_config_path(terminal) {
        Some(p) => p,
        None => return Err(anyhow!("cannot determine config path (HOME is not set)")),
    };

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    std::fs::write(&path, content)?;
    Ok(path)
}
