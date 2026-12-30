#![deny(clippy::disallowed_methods, clippy::disallowed_types)]

//! `ccore` — Critical Core of `termul`.
//!
//! This crate is the ONLY crate in the workspace allowed to:
//! - call `unsafe` code or POSIX/macOS C functions (`libc`, `nix`, CoreGraphics)
//! - read, write, watch, or remove files on disk
//! - create or connect to local Unix domain sockets
//! - spawn child processes or pseudo-terminals (PTYs)
//! - read environment variables
//!
//! No crate in this workspace — including `ccore` itself — performs TCP/UDP/IP networking.
//!
//! Every other crate (`termul-core`, `termul-proto`, `termul-store`, `termul-server`,
//! `termul-client`, and `termul`) sets `#![forbid(unsafe_code)]` and denies direct OS APIs
//! via the workspace `clippy.toml`.
//!
//! ## Modules
//! - `policy`: Central security constants and allowlists.
//! - `paths`: XDG/temp path resolution and private directory verification.
//! - `host_info`: Hostname, home/cwd/editor lookup, nested-session guard, env allowlist, metadata-only exists check.
//! - `config_store`: Read/write/watch ONLY `config.toml` and `setup-keys-state.toml`.
//! - `database`: Open ONLY `state.db` (or in-memory DB) with private permissions.
//! - `ssh_config`: Read ONLY `~/.ssh/config` (and safe `Include` files) and return host alias names only.
//! - `terminal_config`: Read/write ONLY Ghostty, Kitty, or Alacritty config files.
//! - `ipc`: Local Unix domain socket server/client, daemon lock/PID lifecycle, and OS signals.
//! - `pty`: POSIX pseudo-terminal spawning (shell only in production), non-blocking I/O mux, safe quoting.
//! - `process_inspect`: Read-only foreground process inspection (`/proc` on Linux, `proc_pidinfo`/`sysctl` on macOS).
//! - `terminal_io`: Outer terminal raw mode, alternate screen, OSC 52/0 output, macOS modifier bit polling.
//! - `external_tools`: Hardcoded clipboard utilities (`pbcopy`/`wl-copy`/`xclip`/`xsel`) and `http(s)://` URL opener.

pub mod config_store;
pub mod database;
pub mod external_tools;
pub mod host_info;
pub mod ipc;
pub mod paths;
pub mod policy;
pub mod process_inspect;
pub mod pty;
pub mod ssh_config;
pub mod terminal_config;
pub mod terminal_io;
