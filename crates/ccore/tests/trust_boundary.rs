//! Automated proof tests verifying the `ccore` trust boundary.
//!
//! A supervisor can read this single file and run `cargo test -p ccore` to verify that:
//! 1. Every non-`ccore` crate forbids `unsafe` and denies disallowed OS/net/fs/process APIs.
//! 2. No production source file outside `crates/ccore` references forbidden OS APIs.
//! 3. Even `ccore` itself contains zero TCP/UDP/IP networking code.
//! 4. No non-`ccore` crate manifest pulls in OS crates or enables `testing` in production,
//!    and no workspace crate has a `build.rs` build script.
//! 5. `Cargo.lock` contains no known HTTP, TLS, DNS, or web client/server crates.

use std::fs;
use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .expect("crates/ccore must sit two levels below workspace root")
        .to_path_buf()
}

fn non_ccore_crates() -> Vec<&'static str> {
    vec![
        "termul-core",
        "termul-proto",
        "termul-store",
        "termul-server",
        "termul-client",
        "termul",
    ]
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry_res in entries {
        let entry = match entry_res {
            Ok(e) => e,
            Err(_) => continue,
        };
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

/// Strips comments, string literals, and `#[cfg(test)]` items/blocks from Rust source.
/// Uses brace-depth tracking so production code placed *after* a `#[cfg(test)]` module
/// is still scanned.
fn strip_non_production_rust(src: &str) -> String {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;

    let mut pending_cfg_test = false;
    let mut skip_block_depth: Option<usize> = None;
    let mut brace_depth = 0usize;

    while i < len {
        // Line comment: // ...
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            if i < len {
                out.push('\n');
                i += 1;
            }
            continue;
        }

        // Block comment: /* ... */ (supports nesting)
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    if bytes[i] == b'\n' {
                        out.push('\n');
                    }
                    i += 1;
                }
            }
            out.push(' ');
            continue;
        }

        // Raw string literal: r#"..."#
        if bytes[i] == b'r' {
            let mut j = i + 1;
            while j < len && bytes[j] == b'#' {
                j += 1;
            }
            if j < len && bytes[j] == b'"' {
                let hashes = j - (i + 1);
                i = j + 1;
                while i < len {
                    if bytes[i] == b'"' {
                        let mut k = 0usize;
                        while k < hashes && i + 1 + k < len && bytes[i + 1 + k] == b'#' {
                            k += 1;
                        }
                        if k == hashes {
                            i += 1 + hashes;
                            break;
                        }
                    }
                    if bytes[i] == b'\n' {
                        out.push('\n');
                    }
                    i += 1;
                }
                if skip_block_depth.is_none() {
                    out.push(' ');
                }
                continue;
            }
        }

        // Normal string literal: "..."
        if bytes[i] == b'"' {
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            if skip_block_depth.is_none() {
                out.push(' ');
            }
            continue;
        }

        // Char literal: 'x' or '\n' (skip carefully without breaking Rust lifetimes like `'a`)
        if bytes[i] == b'\'' && i + 1 < len {
            let next = bytes[i + 1];
            if next == b'\\' {
                let mut j = i + 2;
                while j < len && j < i + 10 && bytes[j] != b'\'' {
                    j += 1;
                }
                if j < len && bytes[j] == b'\'' {
                    i = j + 1;
                    continue;
                }
            } else if i + 2 < len && bytes[i + 2] == b'\'' {
                i += 3;
                continue;
            }
        }

        // Detect `#[cfg(test)]` attribute outside an already-skipped block.
        if skip_block_depth.is_none() && src[i..].starts_with("#[cfg(test)]") {
            pending_cfg_test = true;
            i += "#[cfg(test)]".len();
            continue;
        }

        let ch = src[i..].chars().next().unwrap();
        let ch_len = ch.len_utf8();
        i += ch_len;

        if ch == '{' {
            brace_depth += 1;
            if pending_cfg_test {
                skip_block_depth = Some(brace_depth);
                pending_cfg_test = false;
            }
            if skip_block_depth.is_none() {
                out.push(ch);
            }
            continue;
        }

        if ch == '}' {
            if let Some(target_depth) = skip_block_depth {
                if brace_depth == target_depth {
                    skip_block_depth = None;
                }
                brace_depth = brace_depth.saturating_sub(1);
                continue;
            }
            brace_depth = brace_depth.saturating_sub(1);
            out.push(ch);
            continue;
        }

        if ch == ';' && pending_cfg_test {
            // Handles `#[cfg(test)] mod tests;`
            pending_cfg_test = false;
            continue;
        }

        if skip_block_depth.is_none() {
            out.push(ch);
        } else if ch == '\n' {
            out.push('\n');
        }
    }

    out
}

fn contains_token(haystack: &str, token: &str) -> bool {
    let mut start = 0usize;
    while let Some(rel) = haystack[start..].find(token) {
        let pos = start + rel;
        let end = pos + token.len();

        let prev_is_ident = if pos == 0 {
            false
        } else {
            let prev = haystack[..pos].chars().next_back().unwrap();
            prev.is_ascii_alphanumeric() || prev == '_'
        };
        let next_is_ident = if end >= haystack.len() {
            false
        } else {
            let next = haystack[end..].chars().next().unwrap();
            next.is_ascii_alphanumeric() || next == '_'
        };

        let is_plain_word = token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_');
        let is_path_prefix = token.ends_with("::");
        if is_plain_word && (prev_is_ident || next_is_ident) {
            start = end;
            continue;
        }
        if is_path_prefix && prev_is_ident {
            start = end;
            continue;
        }
        return true;
    }
    false
}

#[test]
fn all_non_ccore_crates_forbid_unsafe_and_deny_disallowed_apis() {
    let root = workspace_root();
    for crate_name in non_ccore_crates() {
        let crate_dir = root.join("crates").join(crate_name).join("src");
        let root_file = if crate_dir.join("lib.rs").exists() {
            crate_dir.join("lib.rs")
        } else {
            crate_dir.join("main.rs")
        };
        let content = fs::read_to_string(&root_file)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", root_file.display()));

        assert!(
            content.contains("#![forbid(unsafe_code)]"),
            "{} must declare #![forbid(unsafe_code)]",
            root_file.display()
        );
        assert!(
            content.contains("deny(clippy::disallowed_methods, clippy::disallowed_types)"),
            "{} must deny clippy::disallowed_methods and clippy::disallowed_types",
            root_file.display()
        );
    }
}

#[test]
fn no_production_code_outside_ccore_uses_forbidden_os_apis() {
    let root = workspace_root();
    let forbidden_tokens = [
        "unsafe",
        "extern \"C\"",
        "std::net",
        "tokio::net",
        "TcpStream",
        "TcpListener",
        "UdpSocket",
        "UnixStream",
        "UnixListener",
        "std::fs",
        "tokio::fs",
        "OpenOptions",
        "std::process::Command",
        "tokio::process",
        "libc::",
        "nix::",
        "notify::",
        "dirs::",
        "CommandExt",
        "std::env::var",
        "std::env::vars",
        "std::env::set_var",
        "std::env::remove_var",
        "std::env::current_exe",
        "std::env::current_dir",
    ];

    for crate_name in non_ccore_crates() {
        let src_dir = root.join("crates").join(crate_name).join("src");
        let mut files = Vec::new();
        collect_rs_files(&src_dir, &mut files);
        assert!(!files.is_empty(), "expected .rs files in {}", src_dir.display());

        for file in files {
            let raw = fs::read_to_string(&file).unwrap();
            let prod = strip_non_production_rust(&raw);
            for token in &forbidden_tokens {
                assert!(
                    !contains_token(&prod, token),
                    "forbidden token `{token}` found in production code of {}",
                    file.display()
                );
            }
        }
    }
}

#[test]
fn ccore_itself_has_zero_ip_networking() {
    let root = workspace_root();
    let src_dir = root.join("crates").join("ccore").join("src");
    let mut files = Vec::new();
    collect_rs_files(&src_dir, &mut files);
    assert!(!files.is_empty());

    let banned_net_tokens = [
        "std::net",
        "TcpStream",
        "TcpListener",
        "UdpSocket",
        "ToSocketAddrs",
        "reqwest",
        "hyper",
        "ureq",
        "curl",
    ];

    for file in files {
        let raw = fs::read_to_string(&file).unwrap();
        let prod = strip_non_production_rust(&raw);
        for token in &banned_net_tokens {
            assert!(
                !contains_token(&prod, token),
                "network token `{token}` found in ccore production code of {}",
                file.display()
            );
        }
    }
}

#[test]
fn manifests_have_no_os_deps_outside_ccore_and_no_build_scripts() {
    let root = workspace_root();
    let forbidden_deps = ["libc", "nix", "notify", "dirs", "socket2"];

    for crate_name in non_ccore_crates() {
        let manifest_path = root.join("crates").join(crate_name).join("Cargo.toml");
        let content = fs::read_to_string(&manifest_path).unwrap();

        let mut in_deps = false;
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('[') {
                in_deps = trimmed == "[dependencies]";
                continue;
            }
            if !in_deps || trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            for dep in &forbidden_deps {
                let prefix_eq = format!("{dep} ");
                let prefix_dot = format!("{dep}.");
                let prefix_tight = format!("{dep}=");
                assert!(
                    !(trimmed.starts_with(&prefix_eq)
                        || trimmed.starts_with(&prefix_dot)
                        || trimmed.starts_with(&prefix_tight)),
                    "non-ccore manifest {} must not depend on `{dep}` (line: {trimmed})",
                    manifest_path.display()
                );
            }
            if trimmed.contains("testing") {
                panic!(
                    "non-ccore manifest {} must not enable `testing` feature in [dependencies] (line: {trimmed})",
                    manifest_path.display()
                );
            }
        }
    }

    // Check that no workspace crate defines a build.rs script.
    let mut all_crates = non_ccore_crates();
    all_crates.push("ccore");
    for crate_name in all_crates {
        let build_rs = root.join("crates").join(crate_name).join("build.rs");
        assert!(
            !build_rs.exists(),
            "unexpected build script found at {}",
            build_rs.display()
        );
    }
}

#[test]
fn cargo_lock_contains_no_network_http_tls_or_dns_crates() {
    let root = workspace_root();
    let lock_content = fs::read_to_string(root.join("Cargo.lock")).unwrap();
    let banned_crates = [
        "reqwest",
        "hyper",
        "curl",
        "ureq",
        "rustls",
        "native-tls",
        "openssl",
        "h2",
        "quinn",
        "tungstenite",
        "surf",
        "isahc",
        "dns-lookup",
        "trust-dns",
        "hickory-resolver",
        "hickory-proto",
        "awc",
        "actix-web",
        "warp",
        "axum",
        "tonic",
    ];

    for line in lock_content.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("name = \"") {
            if let Some(pkg_name) = rest.strip_suffix('"') {
                assert!(
                    !banned_crates.contains(&pkg_name),
                    "Cargo.lock must not contain networking/HTTP/TLS/DNS crate `{pkg_name}`"
                );
            }
        }
    }
}

#[test]
fn scanner_still_catches_code_after_cfg_test_block() {
    let sample = r#"
        #[cfg(test)]
        mod tests {
            fn ok_in_test() {
                unsafe {}
            }
        }

        fn sneaky_after_test() {
            std::fs::read_to_string("/etc/passwd");
        }
    "#;
    let prod = strip_non_production_rust(sample);
    assert!(!contains_token(&prod, "unsafe"));
    assert!(contains_token(&prod, "std::fs"));
}
