//! Central security policy constants and allowlists for `ccore`.
//!
//! Reviewing this single file gives an overview of every hard limit and allowlist
//! enforced across the entire `termul` application.

/// `termul` does not perform any TCP, UDP, or IP networking.
pub const ALLOW_NETWORK: bool = false;

/// Directory permissions used for private `termul` directories (`rwx------`).
pub const PRIVATE_DIR_MODE: u32 = 0o700;

/// File permissions used for private `termul` files (`rw-------`).
pub const PRIVATE_FILE_MODE: u32 = 0o600;

/// Maximum size allowed when reading or writing `config.toml` or `setup-keys-state.toml`.
pub const MAX_CONFIG_BYTES: usize = 1024 * 1024;

/// Maximum size allowed when reading or writing a managed terminal config file.
pub const MAX_TERMINAL_CONFIG_BYTES: usize = 1024 * 1024;

/// Maximum size allowed when reading an SSH config file.
pub const MAX_SSH_CONFIG_BYTES: usize = 1024 * 1024;

/// Maximum recursion depth when following SSH `Include` directives.
pub const MAX_SSH_INCLUDE_DEPTH: usize = 16;

/// Maximum raw UTF-8 bytes encoded into an OSC 52 clipboard escape sequence.
pub const MAX_OSC52_RAW_BYTES: usize = 100 * 1024;

/// Maximum character count written into an OSC 0 outer terminal title sequence.
pub const MAX_OSC_TITLE_CHARS: usize = 120;

/// Maximum buffered outbound bytes per PTY before rejecting writes with `WouldBlock`.
pub const MAX_PTY_WRITE_QUEUE_BYTES: usize = 2 * 1024 * 1024;

/// Only these URL schemes may be passed to the OS URL opener (`open` / `xdg-open`).
pub const ALLOWED_URL_SCHEMES: &[&str] = &["http://", "https://"];

/// Allowlist of non-secret environment variables that UI/client code may query
/// via `ccore::host_info::terminal_env_var`.
pub const ALLOWED_TERMINAL_ENV_VARS: &[&str] = &[
    "TERM",
    "TERM_PROGRAM",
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
    "SSH_CONNECTION",
    "SSH_TTY",
    "TERMUL_NO_SETUP_KEYS_PROMPT",
    "LC_ALL",
    "LC_CTYPE",
    "LANG",
];

/// Returns `true` if `file_name` looks like an SSH private key, public key,
/// known_hosts, or authorized_keys file that `ssh_config` must never open.
pub fn is_forbidden_ssh_filename(file_name: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();
    if lower.starts_with("id_") {
        return true;
    }
    if lower.ends_with(".pem") || lower.ends_with(".key") || lower.ends_with(".pub") {
        return true;
    }
    matches!(
        lower.as_str(),
        "known_hosts" | "known_hosts.old" | "authorized_keys" | "authorized_keys2"
    )
}
