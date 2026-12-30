//! Read-only SSH host alias indexer.
//!
//! What this module does:
//! - Reads `$HOME/.ssh/config` and recursively follows `Include` directives ONLY when
//!   the canonical target file resides inside `$HOME/.ssh/` or `/etc/ssh/ssh_config.d/`.
//! - Returns ONLY non-wildcard `Host` alias names (for the Quick Switcher UI).
//!
//! What this module refuses to do:
//! - Never returns raw SSH config contents, hostnames, ports, users, or jump hosts.
//! - Refuses to open any file whose name matches `policy::is_forbidden_ssh_filename`
//!   (such as `id_*`, `*.pem`, `*.key`, `*.pub`, `known_hosts`, or `authorized_keys`).
//! - Caps file size at `policy::MAX_SSH_CONFIG_BYTES` and include depth at
//!   `policy::MAX_SSH_INCLUDE_DEPTH`, with a cycle guard for symlinks/self-includes.

use crate::host_info;
use crate::policy;
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

/// Reads `$HOME/.ssh/config` (and allowed `Include` files) and returns a deduplicated
/// list of non-wildcard `Host` aliases.
pub fn list_ssh_host_aliases() -> Vec<String> {
    let home = match host_info::home_dir() {
        Some(h) => h,
        None => return Vec::new(),
    };
    let ssh_dir = home.join(".ssh");
    let config_file = ssh_dir.join("config");
    let allowed_roots = vec![ssh_dir, PathBuf::from("/etc/ssh/ssh_config.d")];
    load_ssh_config_hosts_in_allowed_roots(&config_file, &allowed_roots, Some(&home))
}

fn load_ssh_config_hosts_in_allowed_roots(
    entry_path: &Path,
    allowed_roots: &[PathBuf],
    home: Option<&Path>,
) -> Vec<String> {
    let base_dir = match entry_path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };

    let mut canonical_roots = Vec::new();
    for root in allowed_roots {
        if let Ok(canon) = std::fs::canonicalize(root) {
            canonical_roots.push(canon);
        } else {
            canonical_roots.push(root.clone());
        }
    }

    let mut state = SshScanState {
        base_dir,
        home,
        allowed_roots: &canonical_roots,
        visited_files: HashSet::new(),
        hosts: Vec::new(),
        seen_hosts: HashSet::new(),
    };
    read_ssh_file_recursive(entry_path, 0, &mut state);
    state.hosts
}

struct SshScanState<'a> {
    base_dir: &'a Path,
    home: Option<&'a Path>,
    allowed_roots: &'a [PathBuf],
    visited_files: HashSet<PathBuf>,
    hosts: Vec<String>,
    seen_hosts: HashSet<String>,
}

fn is_path_inside_allowed_roots(canonical_path: &Path, allowed_roots: &[PathBuf]) -> bool {
    for root in allowed_roots {
        if canonical_path.starts_with(root) {
            return true;
        }
    }
    false
}

fn is_safe_ssh_config_file(path: &Path, canonical_path: &Path, allowed_roots: &[PathBuf]) -> bool {
    if !is_path_inside_allowed_roots(canonical_path, allowed_roots) {
        return false;
    }
    let raw_name = match path.file_name() {
        Some(n) => n.to_string_lossy(),
        None => return false,
    };
    if policy::is_forbidden_ssh_filename(&raw_name) {
        return false;
    }
    let canon_name = match canonical_path.file_name() {
        Some(n) => n.to_string_lossy(),
        None => return false,
    };
    !policy::is_forbidden_ssh_filename(&canon_name)
}

fn read_ssh_file_recursive(path: &Path, depth: usize, state: &mut SshScanState<'_>) {
    if depth > policy::MAX_SSH_INCLUDE_DEPTH {
        return;
    }

    let canonical = match std::fs::canonicalize(path) {
        Ok(c) => c,
        Err(_) => return,
    };

    if !is_safe_ssh_config_file(path, &canonical, state.allowed_roots) {
        return;
    }

    if !state.visited_files.insert(canonical.clone()) {
        return;
    }

    let meta = match std::fs::metadata(&canonical) {
        Ok(m) => m,
        Err(_) => return,
    };
    if !meta.is_file() || meta.len() > policy::MAX_SSH_CONFIG_BYTES as u64 {
        return;
    }

    let content = match std::fs::read_to_string(&canonical) {
        Ok(c) => c,
        Err(_) => return,
    };

    let includes =
        collect_hosts_and_includes(&content, &mut state.hosts, &mut state.seen_hosts);
    for pattern in includes {
        let matches = expand_include_glob(&pattern, state.base_dir, state.home);
        for inc_path in matches {
            read_ssh_file_recursive(&inc_path, depth + 1, state);
        }
    }
}

fn parse_directive(raw_line: &str) -> Option<(&str, &str)> {
    let before_comment = match raw_line.split_once('#') {
        Some((head, _)) => head,
        None => raw_line,
    };
    let line = before_comment.trim();
    if line.is_empty() {
        return None;
    }

    let mut sep_idx = None;
    for (idx, ch) in line.char_indices() {
        if ch.is_whitespace() || ch == '=' {
            sep_idx = Some(idx);
            break;
        }
    }
    let idx = sep_idx?;
    let keyword = &line[..idx];
    let mut rest = line[idx..].trim_start();
    if let Some(after_eq) = rest.strip_prefix('=') {
        rest = after_eq.trim_start();
    }
    Some((keyword, rest))
}

fn split_tokens(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut had_token = false;

    for ch in input.chars() {
        if ch == '"' {
            in_quotes = !in_quotes;
            had_token = true;
        } else if ch.is_whitespace() && !in_quotes {
            if had_token || !current.is_empty() {
                tokens.push(current.clone());
                current.clear();
                had_token = false;
            }
        } else {
            current.push(ch);
            had_token = true;
        }
    }
    if had_token || !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn collect_hosts_and_includes(
    content: &str,
    hosts: &mut Vec<String>,
    seen_hosts: &mut HashSet<String>,
) -> Vec<String> {
    let mut includes = Vec::new();
    for raw_line in content.lines() {
        let (keyword, rest) = match parse_directive(raw_line) {
            Some(pair) => pair,
            None => continue,
        };
        if keyword.eq_ignore_ascii_case("host") {
            for token in split_tokens(rest) {
                if token.is_empty()
                    || token.contains('*')
                    || token.contains('?')
                    || token.starts_with('!')
                {
                    continue;
                }
                if seen_hosts.insert(token.clone()) {
                    hosts.push(token);
                }
            }
        } else if keyword.eq_ignore_ascii_case("include") {
            for token in split_tokens(rest) {
                if !token.is_empty() {
                    includes.push(token);
                }
            }
        }
    }
    includes
}

fn expand_tilde(pattern: &str, home: Option<&Path>) -> PathBuf {
    if let Some(rest) = pattern.strip_prefix("~/") {
        if let Some(h) = home {
            return h.join(rest);
        }
    } else if pattern == "~" {
        if let Some(h) = home {
            return h.to_path_buf();
        }
    }
    PathBuf::from(pattern)
}

fn expand_include_glob(pattern: &str, base_dir: &Path, home: Option<&Path>) -> Vec<PathBuf> {
    let expanded = expand_tilde(pattern, home);
    let full = if expanded.is_absolute() {
        expanded
    } else {
        base_dir.join(expanded)
    };

    if !pattern.contains('*') && !pattern.contains('?') {
        if full.is_file() {
            return vec![full];
        }
        return Vec::new();
    }

    let mut current: Vec<PathBuf> = Vec::new();
    let mut started = false;

    for comp in full.components() {
        match comp {
            Component::RootDir => {
                current = vec![PathBuf::from("/")];
                started = true;
            }
            Component::Prefix(p) => {
                current = vec![PathBuf::from(p.as_os_str())];
                started = true;
            }
            Component::CurDir => {
                if !started {
                    current = vec![PathBuf::from(".")];
                    started = true;
                }
            }
            Component::ParentDir => {
                if !started {
                    current = vec![PathBuf::from("..")];
                    started = true;
                } else {
                    for p in &mut current {
                        p.push("..");
                    }
                }
            }
            Component::Normal(seg) => {
                if !started {
                    current = vec![PathBuf::from(".")];
                    started = true;
                }
                let seg_str = seg.to_string_lossy();
                let mut next = Vec::new();
                if seg_str.contains('*') || seg_str.contains('?') {
                    for dir in &current {
                        let entries = match std::fs::read_dir(dir) {
                            Ok(e) => e,
                            Err(_) => continue,
                        };
                        let mut matched_paths = Vec::new();
                        for entry_res in entries {
                            let entry = match entry_res {
                                Ok(e) => e,
                                Err(_) => continue,
                            };
                            let name = entry.file_name();
                            let name_str = name.to_string_lossy();
                            // Match standard glob(3): `*` skips dotfiles unless pattern starts with `.`.
                            if name_str.starts_with('.') && !seg_str.starts_with('.') {
                                continue;
                            }
                            if glob_match(&seg_str, &name_str) {
                                matched_paths.push(entry.path());
                            }
                        }
                        matched_paths.sort();
                        next.extend(matched_paths);
                    }
                } else {
                    for dir in &current {
                        let candidate = dir.join(seg);
                        if candidate.exists() {
                            next.push(candidate);
                        }
                    }
                }
                current = next;
                if current.is_empty() {
                    break;
                }
            }
        }
    }

    current.retain(|p| p.is_file());
    current.sort();
    current
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let mut pi = 0usize;
    let mut ti = 0usize;
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(si) = star_idx {
            pi = si + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }

    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_includes_with_cycle_guard_and_blocks_private_keys_and_escapes() {
        let root = std::env::temp_dir().join(format!("ccore-ssh-inc-{}", uuid::Uuid::new_v4()));
        let ssh_dir = root.join(".ssh");
        let conf_d = ssh_dir.join("config.d");
        std::fs::create_dir_all(&conf_d).unwrap();

        let outside_file = root.join("outside_secret");
        std::fs::write(&outside_file, "Host should-not-appear\n").unwrap();

        // A private-key-named file inside ~/.ssh/ must never be read.
        std::fs::write(ssh_dir.join("id_rsa"), "Host key-should-not-appear\n").unwrap();

        let main_cfg = ssh_dir.join("config");
        std::fs::write(
            &main_cfg,
            format!(
                "Include config.d/*.conf\nInclude id_rsa\nInclude {}\nHost main-box\n",
                outside_file.display()
            ),
        )
        .unwrap();
        std::fs::write(
            conf_d.join("a.conf"),
            "Include b.conf\nHost alpha\n",
        )
        .unwrap();
        std::fs::write(
            conf_d.join("b.conf"),
            "Include config\nInclude b.conf\nHost beta\n",
        )
        .unwrap();

        let hosts = load_ssh_config_hosts_in_allowed_roots(
            &main_cfg,
            &[ssh_dir.clone()],
            Some(&root),
        );
        assert_eq!(hosts, vec!["main-box", "alpha", "beta"]);

        let _ = std::fs::remove_dir_all(&root);
    }
}
