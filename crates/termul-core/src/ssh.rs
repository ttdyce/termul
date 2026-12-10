use crate::model::SshContext;
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

const SSH_VALUE_FLAGS: &[char] = &[
    'B', 'b', 'c', 'D', 'E', 'e', 'F', 'I', 'i', 'J', 'L', 'l', 'm', 'O', 'o', 'P', 'p', 'Q',
    'R', 'S', 'W', 'w',
];

const SSH_BOOL_FLAGS: &[char] = &[
    '4', '6', 'A', 'a', 'C', 'f', 'G', 'g', 'K', 'k', 'M', 'N', 'n', 'q', 's', 'T', 't', 'V',
    'v', 'X', 'x', 'Y', 'y',
];

const MAX_SSH_CONFIG_INCLUDE_DEPTH: usize = 16;

/// Parses an argument vector (starting with argv[0] = executable) and extracts
/// local SSH destination context if it invokes ssh or a supported wrapper.
pub fn parse_ssh_argv(argv: &[String]) -> Option<SshContext> {
    let exe = argv.first()?;
    let bin = Path::new(exe)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(exe.as_str());

    match bin {
        "ssh" | "slogin" => parse_openssh_args(&argv[1..], argv, false),
        "autossh" => parse_openssh_args(&argv[1..], argv, true),
        "mosh" => parse_mosh_args(&argv[1..], argv),
        "et" => parse_et_args(&argv[1..], argv),
        "tailscale" if argv.get(1).map(|s| s.as_str()) == Some("ssh") => {
            parse_tailscale_ssh(&argv[2..], argv)
        }
        "gcloud"
            if argv.get(1).map(|s| s.as_str()) == Some("compute")
                && argv.get(2).map(|s| s.as_str()) == Some("ssh") =>
        {
            parse_gcloud_ssh(&argv[3..], argv)
        }
        _ => None,
    }
}

fn parse_openssh_args(
    args: &[String],
    raw_command: &[String],
    is_autossh: bool,
) -> Option<SshContext> {
    let mut i = 0;
    let mut user: Option<String> = None;
    let mut jump_host: Option<String> = None;
    let mut end_of_opts = false;

    while i < args.len() {
        let arg = &args[i];
        if !end_of_opts && arg == "--" {
            end_of_opts = true;
            i += 1;
            continue;
        }
        if !end_of_opts && arg.starts_with('-') && arg.len() > 1 {
            // Handle long options if passed (rare in OpenSSH)
            if arg.starts_with("--") {
                i += 1;
                continue;
            }

            let chars: Vec<char> = arg[1..].chars().collect();
            let mut idx = 0;
            while idx < chars.len() {
                let ch = chars[idx];
                // autossh accepts `-M <monitor_port>` (including combined like `-fM 0` or `-fM0`),
                // whereas ssh uses `-M` as boolean ControlMaster.
                let takes_value = SSH_VALUE_FLAGS.contains(&ch) || (is_autossh && ch == 'M');
                if takes_value {
                    let val = if idx + 1 < chars.len() {
                        chars[idx + 1..].iter().collect::<String>()
                    } else {
                        i += 1;
                        args.get(i).cloned().unwrap_or_default()
                    };
                    if ch == 'l' && !val.is_empty() {
                        user = Some(val);
                    } else if ch == 'J' && !val.is_empty() {
                        jump_host = Some(val);
                    }
                    break;
                } else {
                    // Boolean flags (including known SSH_BOOL_FLAGS) advance one char.
                    let _ = SSH_BOOL_FLAGS.contains(&ch);
                    idx += 1;
                }
            }
            i += 1;
            continue;
        }

        // First positional argument is the destination host.
        return build_ssh_context(arg, user, jump_host, raw_command, false);
    }

    None
}

fn parse_mosh_args(args: &[String], raw_command: &[String]) -> Option<SshContext> {
    let value_long_flags = [
        "--ssh",
        "--port",
        "--bind-server",
        "--family",
        "--predict",
        "--experimental-remote-ip",
        "--client",
        "--server",
    ];
    let mut i = 0;
    let mut end_of_opts = false;

    while i < args.len() {
        let arg = &args[i];
        if !end_of_opts && arg == "--" {
            end_of_opts = true;
            i += 1;
            continue;
        }
        if !end_of_opts && arg.starts_with('-') && arg.len() > 1 {
            if arg == "-p" {
                i += 2;
                continue;
            }
            if value_long_flags.iter().any(|f| arg == f) {
                i += 2;
                continue;
            }
            if arg.starts_with("--") {
                i += 1;
                continue;
            }
            // Short boolean flags (-a, -n, -4, -6, -P, etc.)
            i += 1;
            continue;
        }
        return build_ssh_context(arg, None, None, raw_command, false);
    }

    None
}

fn parse_et_args(args: &[String], raw_command: &[String]) -> Option<SshContext> {
    // Note: `--logtostderr` is a boolean flag in Eternal Terminal, not a value flag.
    let value_flags = [
        "-p",
        "--port",
        "-c",
        "--command",
        "-t",
        "--tunnel",
        "-r",
        "--reversetunnel",
        "--host",
        "--ssh-option",
        "-u",
        "--username",
        "-j",
        "--jumphost",
        "--jport",
    ];
    let mut i = 0;
    let mut end_of_opts = false;
    let mut user = None;
    let mut jump_host = None;

    while i < args.len() {
        let arg = &args[i];
        if !end_of_opts && arg == "--" {
            end_of_opts = true;
            i += 1;
            continue;
        }
        if !end_of_opts && arg.starts_with('-') && arg.len() > 1 {
            if let Some(val) = arg.strip_prefix("--jumphost=") {
                if !val.is_empty() {
                    jump_host = Some(val.to_string());
                }
                i += 1;
                continue;
            }
            if let Some(val) = arg.strip_prefix("--username=") {
                if !val.is_empty() {
                    user = Some(val.to_string());
                }
                i += 1;
                continue;
            }
            if arg == "-j" || arg == "--jumphost" {
                jump_host = args.get(i + 1).filter(|s| !s.is_empty()).cloned();
                i += 2;
                continue;
            }
            if arg == "-u" || arg == "--username" {
                user = args.get(i + 1).filter(|s| !s.is_empty()).cloned();
                i += 2;
                continue;
            }
            if value_flags.iter().any(|f| arg == f) {
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        return build_ssh_context(arg, user, jump_host, raw_command, true);
    }

    None
}

fn parse_tailscale_ssh(args: &[String], raw_command: &[String]) -> Option<SshContext> {
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            return args
                .get(i + 1)
                .and_then(|dest| build_ssh_context(dest, None, None, raw_command, false));
        }
        if arg.starts_with('-') {
            i += 1;
            continue;
        }
        return build_ssh_context(arg, None, None, raw_command, false);
    }
    None
}

fn parse_gcloud_ssh(args: &[String], raw_command: &[String]) -> Option<SshContext> {
    let bool_flags = [
        "--tunnel-through-iap",
        "--dry-run",
        "--plain",
        "--force-key-file-overwrite",
        "--strict-host-key-checking",
        "--internal-ip",
        "--troubleshoot",
        "--quiet",
        "-q",
        "--help",
        "-h",
    ];
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            break;
        }
        if arg.starts_with('-') {
            if arg.contains('=')
                || arg.starts_with("--no-")
                || bool_flags.contains(&arg.as_str())
            {
                i += 1;
            } else {
                // Assume `--flag value`
                i += 2;
            }
            continue;
        }
        return build_ssh_context(arg, None, None, raw_command, false);
    }
    None
}

/// Strips optional `:port` from a host authority while preserving IPv6 addresses
/// (both bracketed `[2001:db8::1]:2222` and bare `2001:db8::1`).
fn strip_host_port(host: &str) -> &str {
    if let Some(after_open) = host.strip_prefix('[') {
        if let Some(close_idx) = after_open.find(']') {
            return &after_open[..close_idx];
        }
        return host;
    }
    if host.matches(':').count() == 1 {
        return host.split_once(':').map(|(h, _)| h).unwrap_or(host);
    }
    host
}

fn build_ssh_context(
    dest: &str,
    flag_user: Option<String>,
    jump_host: Option<String>,
    raw_command: &[String],
    strip_bare_port: bool,
) -> Option<SshContext> {
    if dest.is_empty() {
        return None;
    }

    let (authority, is_uri) = if let Some(rest) = dest.strip_prefix("ssh://") {
        (rest.split('/').next().unwrap_or(rest), true)
    } else {
        (dest, false)
    };

    // Match OpenSSH's `strrchr(dest, '@')` so usernames containing `@` (e.g. OIDC/AD) work.
    let (parsed_user, raw_host) = match authority.rsplit_once('@') {
        Some((u, h)) => {
            let u_opt = (!u.is_empty()).then(|| u.to_string());
            (u_opt, h)
        }
        None => (None, authority),
    };

    let host = if is_uri || strip_bare_port {
        strip_host_port(raw_host)
    } else if let Some(after_open) = raw_host.strip_prefix('[') {
        after_open
            .find(']')
            .map(|idx| &after_open[..idx])
            .unwrap_or(raw_host)
    } else {
        raw_host
    };

    if host.is_empty() {
        return None;
    }

    Some(SshContext {
        alias: host.to_string(),
        user: parsed_user.or(flag_user),
        jump_host,
        raw_command: raw_command.to_vec(),
    })
}

/// Parses an SSH config directive line into `(keyword, rest_args)`, handling both
/// `Keyword args` and `Keyword = args` / `Keyword= args` / `Keyword=args`.
fn parse_ssh_config_directive(raw_line: &str) -> Option<(&str, &str)> {
    let line = raw_line.split('#').next().unwrap_or("").trim();
    if line.is_empty() {
        return None;
    }
    let sep_idx = line.find(|c: char| c.is_whitespace() || c == '=')?;
    let kw = &line[..sep_idx];
    let mut rest = line[sep_idx..].trim_start();
    if let Some(after_eq) = rest.strip_prefix('=') {
        rest = after_eq.trim_start();
    }
    Some((kw, rest))
}

/// Splits SSH config arguments supporting double-quoted tokens.
fn split_ssh_tokens(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut had_token = false;

    for ch in input.chars() {
        if ch == '"' {
            in_quotes = !in_quotes;
            had_token = true;
        } else if ch.is_whitespace() && !in_quotes {
            if had_token || !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
                had_token = false;
            }
        } else {
            cur.push(ch);
            had_token = true;
        }
    }
    if had_token || !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

/// Indexes non-wildcard `Host` aliases from SSH config file contents.
pub fn parse_ssh_config_hosts(content: &str) -> Vec<String> {
    let mut hosts = Vec::new();
    let mut seen = HashSet::new();
    collect_hosts_from_content(content, &mut hosts, &mut seen);
    hosts
}

fn collect_hosts_from_content(
    content: &str,
    hosts: &mut Vec<String>,
    seen: &mut HashSet<String>,
) -> Vec<String> {
    let mut includes = Vec::new();
    for raw_line in content.lines() {
        let Some((kw, rest)) = parse_ssh_config_directive(raw_line) else {
            continue;
        };
        if kw.eq_ignore_ascii_case("host") {
            for token in split_ssh_tokens(rest) {
                if token.is_empty()
                    || token.contains('*')
                    || token.contains('?')
                    || token.starts_with('!')
                {
                    continue;
                }
                if seen.insert(token.clone()) {
                    hosts.push(token);
                }
            }
        } else if kw.eq_ignore_ascii_case("include") {
            for token in split_ssh_tokens(rest) {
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
        return if full.is_file() {
            vec![full]
        } else {
            Vec::new()
        };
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
                        let Ok(entries) = std::fs::read_dir(dir) else {
                            continue;
                        };
                        let mut matched_names = Vec::new();
                        for entry in entries.flatten() {
                            let name = entry.file_name();
                            let name_str = name.to_string_lossy();
                            // Match standard glob(3): `*` does not match dotfiles unless pattern starts with `.`.
                            if name_str.starts_with('.') && !seg_str.starts_with('.') {
                                continue;
                            }
                            if glob_match(&seg_str, &name_str) {
                                matched_names.push(entry.path());
                            }
                        }
                        matched_names.sort();
                        next.extend(matched_names);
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

fn load_ssh_config_recursive(
    path: &Path,
    base_dir: &Path,
    home: Option<&Path>,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
    hosts: &mut Vec<String>,
    seen: &mut HashSet<String>,
) {
    if depth > MAX_SSH_CONFIG_INCLUDE_DEPTH {
        return;
    }
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if !visited.insert(canonical) {
        return;
    }
    let Ok(content) = std::fs::read_to_string(path) else {
        return;
    };
    let includes = collect_hosts_from_content(&content, hosts, seen);
    for inc in includes {
        for inc_path in expand_include_glob(&inc, base_dir, home) {
            load_ssh_config_recursive(
                &inc_path,
                base_dir,
                home,
                depth + 1,
                visited,
                hosts,
                seen,
            );
        }
    }
}

/// Reads an SSH config file at `path` (recursively resolving `Include` directives relative
/// to `path.parent()`, with cycle and depth guards) and returns indexed non-wildcard `Host` entries.
pub fn load_ssh_config_hosts_from_path(path: &Path) -> Vec<String> {
    let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
    let home = dirs::home_dir();
    let mut hosts = Vec::new();
    let mut seen = HashSet::new();
    let mut visited = HashSet::new();
    load_ssh_config_recursive(
        path,
        base_dir,
        home.as_deref(),
        0,
        &mut visited,
        &mut hosts,
        &mut seen,
    );
    hosts
}

/// Reads `~/.ssh/config` (including `Include` files) and returns indexed non-wildcard `Host` entries.
pub fn load_user_ssh_config_hosts() -> Vec<String> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let path = home.join(".ssh").join("config");
    load_ssh_config_hosts_from_path(&path)
}

/// Simple case-sensitive glob matcher supporting `*` and `?`.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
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

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn parses_simple_ssh() {
        let ctx = parse_ssh_argv(&argv(&["ssh", "prod-db"])).unwrap();
        assert_eq!(ctx.alias, "prod-db");
        assert_eq!(ctx.user, None);
        assert_eq!(ctx.jump_host, None);
    }

    #[test]
    fn parses_combined_flags_and_value_flags() {
        let ctx = parse_ssh_argv(&argv(&[
            "ssh",
            "-Atv",
            "-p",
            "2222",
            "-i",
            "~/.ssh/id_ed25519",
            "-o",
            "StrictHostKeyChecking=no",
            "-J",
            "bastion",
            "-l",
            "deploy",
            "prod-web",
            "tail",
            "-f",
            "/var/log/app.log",
        ]))
        .unwrap();
        assert_eq!(ctx.alias, "prod-web");
        assert_eq!(ctx.user.as_deref(), Some("deploy"));
        assert_eq!(ctx.jump_host.as_deref(), Some("bastion"));
    }

    #[test]
    fn parses_attached_flag_values_and_user_at() {
        let ctx = parse_ssh_argv(&argv(&[
            "/usr/bin/ssh",
            "-Atp2222",
            "-Jjump.internal",
            "alice@staging-api",
        ]))
        .unwrap();
        assert_eq!(ctx.alias, "staging-api");
        assert_eq!(ctx.user.as_deref(), Some("alice"));
        assert_eq!(ctx.jump_host.as_deref(), Some("jump.internal"));
    }

    #[test]
    fn parses_end_of_options_marker() {
        let ctx = parse_ssh_argv(&argv(&["ssh", "-v", "--", "ops@core-01"])).unwrap();
        assert_eq!(ctx.alias, "core-01");
        assert_eq!(ctx.user.as_deref(), Some("ops"));
    }

    #[test]
    fn parses_ipv6_uris_multi_at_users_and_edge_cases() {
        let v6 = parse_ssh_argv(&argv(&["ssh", "ssh://deploy@[2001:db8::1]:2222"])).unwrap();
        assert_eq!(v6.alias, "2001:db8::1");
        assert_eq!(v6.user.as_deref(), Some("deploy"));

        let v6_bare = parse_ssh_argv(&argv(&["ssh", "2001:db8::1"])).unwrap();
        assert_eq!(v6_bare.alias, "2001:db8::1");

        let corp = parse_ssh_argv(&argv(&["ssh", "alice@corp.com@prod-db"])).unwrap();
        assert_eq!(corp.alias, "prod-db");
        assert_eq!(corp.user.as_deref(), Some("alice@corp.com"));

        // Empty user before `@` should not shadow `-l` user.
        let empty_u = parse_ssh_argv(&argv(&["ssh", "-l", "ops", "@prod-db"])).unwrap();
        assert_eq!(empty_u.alias, "prod-db");
        assert_eq!(empty_u.user.as_deref(), Some("ops"));

        // Combined autossh `-fM 0` and `-vM0`
        let a1 = parse_ssh_argv(&argv(&["autossh", "-fM", "0", "prod-db"])).unwrap();
        assert_eq!(a1.alias, "prod-db");
        let a2 = parse_ssh_argv(&argv(&["autossh", "-vM0", "prod-db"])).unwrap();
        assert_eq!(a2.alias, "prod-db");
    }

    #[test]
    fn parses_wrappers() {
        let m = parse_ssh_argv(&argv(&["mosh", "--ssh=ssh -p 2222", "bob@devbox"])).unwrap();
        assert_eq!(m.alias, "devbox");
        assert_eq!(m.user.as_deref(), Some("bob"));

        let a = parse_ssh_argv(&argv(&["autossh", "-M", "0", "-N", "tunnel-box"])).unwrap();
        assert_eq!(a.alias, "tunnel-box");

        let e = parse_ssh_argv(&argv(&["et", "-p", "2022", "ml-gpu:2022"])).unwrap();
        assert_eq!(e.alias, "ml-gpu");

        // et `--logtostderr` is boolean, `-u` takes username, `--jumphost=` works, IPv6 preserved
        let e2 = parse_ssh_argv(&argv(&[
            "et",
            "--logtostderr",
            "-u",
            "alice",
            "--jumphost=bastion",
            "[2001:db8::1]:2022",
        ]))
        .unwrap();
        assert_eq!(e2.alias, "2001:db8::1");
        assert_eq!(e2.user.as_deref(), Some("alice"));
        assert_eq!(e2.jump_host.as_deref(), Some("bastion"));

        let ts = parse_ssh_argv(&argv(&["tailscale", "ssh", "root@nas"])).unwrap();
        assert_eq!(ts.alias, "nas");
        assert_eq!(ts.user.as_deref(), Some("root"));

        let gc = parse_ssh_argv(&argv(&[
            "gcloud",
            "compute",
            "ssh",
            "--zone",
            "us-central1-a",
            "--no-tunnel-through-iap",
            "api-vm-1",
        ]))
        .unwrap();
        assert_eq!(gc.alias, "api-vm-1");
    }

    #[test]
    fn ignores_non_ssh_commands() {
        assert!(parse_ssh_argv(&argv(&["cargo", "watch", "-x", "test"])).is_none());
        assert!(parse_ssh_argv(&argv(&["tailscale", "status"])).is_none());
    }

    #[test]
    fn parses_ssh_config_hosts_ignoring_wildcards_and_equals_variants() {
        let cfg = r#"
# Production hosts
Host prod-db prod-api
  HostName 10.0.1.5

Host = eq-spaced-1 eq-spaced-2
Host= eq-after
Host =eq-before
Host=eq-tight
Host "quoted-host"

Host staging-* !staging-blocked
  User ubuntu

Host bastion
  HostName jump.example.com

Host *
  ServerAliveInterval 60
"#;
        assert_eq!(
            parse_ssh_config_hosts(cfg),
            vec![
                "prod-db",
                "prod-api",
                "eq-spaced-1",
                "eq-spaced-2",
                "eq-after",
                "eq-before",
                "eq-tight",
                "quoted-host",
                "bastion",
            ]
        );
    }

    #[test]
    fn loads_ssh_config_includes_with_cycle_guard() {
        let root = std::env::temp_dir().join(format!("termul-ssh-inc-{}", uuid::Uuid::new_v4()));
        let conf_d = root.join("config.d");
        std::fs::create_dir_all(&conf_d).unwrap();

        let main_cfg = root.join("config");
        std::fs::write(
            &main_cfg,
            "Include config.d/*.conf\nHost main-box\n",
        )
        .unwrap();
        std::fs::write(
            conf_d.join("01-prod.conf"),
            "Include ../config\nHost prod-a\n",
        )
        .unwrap();
        std::fs::write(
            conf_d.join("02-stage.conf"),
            "Host = stage-b\n",
        )
        .unwrap();

        let hosts = load_ssh_config_hosts_from_path(&main_cfg);
        assert_eq!(hosts, vec!["main-box", "prod-a", "stage-b"]);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn glob_matching() {
        assert!(glob_match("prod*", "prod-db"));
        assert!(glob_match("prod*", "prod"));
        assert!(!glob_match("prod*", "staging-db"));
        assert!(glob_match("db-?1", "db-01"));
        assert!(!glob_match("db-?1", "db-101"));
    }
}
