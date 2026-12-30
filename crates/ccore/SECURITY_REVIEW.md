# `ccore` Security Review Guide

This guide is written for a technical supervisor who can read general programming logic and wants to verify that **`termul` is safe and trustworthy to run** without auditing all ~48,000 lines of UI, rendering, and terminal-emulation code.

## Core Guarantee

All operating-system access, file I/O, process spawning, local socket IPC, environment-variable reads, and `unsafe` code live **exclusively** inside `crates/ccore` ("critical core").

No other crate in the workspace can call the OS directly:
- Every non-`ccore` crate root (`lib.rs` / `main.rs`) declares:
  - `#![forbid(unsafe_code)]` — a hard **Rust compiler guarantee** that zero `unsafe` blocks exist in that crate.
  - `#![cfg_attr(not(test), deny(clippy::disallowed_methods, clippy::disallowed_types))]` — enforced against the workspace root [`clippy.toml`](../../clippy.toml), banning `std::fs`, `std::net`, `tokio::net`, `std::process::Command`, `std::env::var*`, `Path::exists/is_file/is_dir`, and raw `rusqlite::Connection::open*`.
- [`crates/ccore/clippy.toml`](clippy.toml) bans TCP, UDP, and IP networking types **even inside `ccore` itself**.
- Non-`ccore` manifests contain zero OS-binding crates (`libc`, `nix`, `notify`, `dirs`, `socket2`).
- Automated proof tests in [`tests/trust_boundary.rs`](tests/trust_boundary.rs) verify all of the above plus check `Cargo.lock` for HTTP/TLS/DNS crates and confirm no workspace crate has a `build.rs` script.

## Capability Matrix

| Capability | Allowed? | Exact Scope |
| --- | --- | --- |
| TCP / UDP / IP networking | **NO** | Zero network code anywhere in the workspace (`policy::ALLOW_NETWORK = false`). |
| Local IPC socket | Yes | Single Unix socket at `paths::socket_path()`, bound with `umask(0o077)` and `0o600` permissions, guarded by exclusive `flock`. |
| Config files | Yes | Read/write/watch **only** `config.toml` and `setup-keys-state.toml` (`0o600`, max 1 MiB). |
| Database | Yes | Opens **only** `state.db` (`0o700` dir, `0o600` file, WAL mode). |
| Terminal configs | Yes | Read/write **only** Ghostty, Kitty, or Alacritty config files (max 1 MiB). |
| SSH config | Read-only | Reads **only** `~/.ssh/config` + safe `Include` files inside `~/.ssh/` or `/etc/ssh/ssh_config.d/`; blocks `id_*`, `*.pem`, `*.key`, `*.pub`, `known_hosts`, `authorized_keys`; returns **alias names only**. |
| Process spawning | Allowlisted | (1) `current_exe() "daemon"`, (2) user shell via PTY (`spawn_shell_pty`), (3) hardcoded clipboard tools (`pbcopy`, `wl-copy`, `xclip`, `xsel`), (4) `open` / `xdg-open` for validated `http://` or `https://` URLs. |
| Process inspection | Read-only | `tcgetpgrp` + `/proc/<pid>` (Linux) or `proc_pidinfo` / `sysctl(KERN_PROCARGS2)` (macOS) for active SSH badge detection. |
| Environment variables | Allowlisted | `terminal_env_var` checks `policy::ALLOWED_TERMINAL_ENV_VARS` before calling `std::env::var`. Dedicated helpers read only `HOME`, `SHELL`, `VISUAL`, `EDITOR`, `TERMUL`, `TERMUL_ALLOW_NESTED`, and XDG/`TERMUL_*` path overrides. |
| macOS modifier polling | Bitflags only | `CGEventSourceFlagsState(0)` reads only the 4 modifier bits (Shift/Ctrl/Opt/Cmd) on local macOS sessions. Never reads character keys; disabled over SSH or with `TERMUL_NO_OS_MODIFIER_POLL=1`. |
| `unsafe` code | `ccore` only | Every `unsafe` block is annotated with `// OS CALL:` and `// SAFETY:` comments. |

## File-by-File Reading Map (`crates/ccore/src/`)

| File | Responsibility | `unsafe` OS calls used |
| --- | --- | --- |
| `policy.rs` | All hard limits, URL scheme allowlist, env allowlist, forbidden SSH filename filter. | None |
| `paths.rs` | XDG/temp path computation and `0o700` symlink-safe directory verification. | `geteuid` |
| `host_info.rs` | Hostname, `$HOME`, cwd, editor, nested-session guard, env allowlist, metadata-only `exists()`. | `gethostname`, `malloc_trim` (Linux glibc only) |
| `config_store.rs` | Atomic `0o600` read/write and 150ms debounced watcher for `config.toml` & `setup-keys-state.toml`. | None |
| `database.rs` | Opens `state.db` (`0o600`, WAL, FK) or in-memory SQLite. | None |
| `ssh_config.rs` | Read-only SSH `Host` alias scanner with root confinement, depth/size limits, and key-file blocking. | None |
| `terminal_config.rs` | Read/write ONLY Ghostty, Kitty, or Alacritty config files. | None |
| `ipc.rs` | Local Unix socket server/client, `flock` daemon lock, PID-reuse-safe `kill-server`, signal handling. | `flock`, `umask`, `setsid`, `kill`, `proc_pidpath` (macOS) |
| `pty.rs` | Shell-only POSIX PTY spawner, single `poll(2)` I/O mux thread, safe shell argument quoting. | `tcgetpgrp`, `ioctl(TIOCSWINSZ)`, `write`, `read`, `kill`, `fcntl`, `pipe`, `pre_exec` (`signal`/`close`/`setsid`/`TIOCSCTTY`/`dup2`), `poll` |
| `process_inspect.rs` | Read-only foreground process metadata reader for tab titles and SSH badges. | `tcgetpgrp`, `proc_pidinfo`, `sysctl`, `proc_listpgrppids` (macOS) |
| `terminal_io.rs` | Outer TTY raw mode, alternate screen, panic restore hook, OSC 52/0 output, macOS modifier bits. | `CGEventSourceFlagsState` (macOS) |
| `external_tools.rs` | Hardcoded clipboard binaries and validated `http(s)://` URL opener. | None |

> **Test-only helpers**: `database::open_database_for_test` and `pty::spawn_command_pty_for_test` are gated behind `#[cfg(any(test, feature = "testing"))]`. Production builds never enable the `testing` feature, and `trust_boundary.rs` verifies this automatically.

## Independent Verification Commands

Run these two commands from the repository root:

```sh
# 1. Compiler + Clippy proof across all 7 crates (must exit 0 with zero warnings)
cargo clippy --workspace --lib --bins -- -D warnings

# 2. Run ccore unit tests + all trust-boundary proof tests
cargo test -p ccore
```

## Notes for Non-Rust Reviewers

- **`#![forbid(unsafe_code)]`**: Rust prevents raw pointer dereferences and direct C calls outside `unsafe { ... }` blocks. `#![forbid(...)]` tells the compiler to reject the build if *any* code in that crate writes `unsafe`, and individual functions cannot override it.
- **`clippy.toml` `disallowed-methods` / `disallowed-types`**: Rust's official linter (`cargo clippy`) reads this list and fails the build if any non-`ccore` crate calls `std::fs::read`, `std::process::Command`, `std::net::TcpStream`, etc.
- **No dynamic code loading / no network**: `termul` has no plugin runtime, no HTTP/TLS client libraries in `Cargo.lock`, and no TCP/UDP sockets anywhere.
