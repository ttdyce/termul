use crate::model::{SplitLeaf, Tab};

const SHELL_NAMES: &[&str] = &[
    "bash", "zsh", "fish", "sh", "dash", "nu", "ksh", "tcsh", "csh", "ash", "elvish",
];

/// Returns true if `name` refers to an interactive shell rather than a foreground task.
pub fn is_shell_process(name: &str) -> bool {
    let trimmed = name.trim();
    let base = trimmed.rsplit('/').next().unwrap_or(trimmed);
    let base = base.trim_start_matches('-');
    SHELL_NAMES.contains(&base)
}

/// Computes the smart display title for a tab from manual override, SSH context,
/// directory basename, and foreground process.
pub fn compute_tab_title(tab: &Tab, focused_leaf: &SplitLeaf) -> String {
    if let Some(ref manual) = tab.title_override {
        if !manual.is_empty() {
            return manual.clone();
        }
    }

    if let Some(ref ssh) = focused_leaf.ssh {
        if !ssh.alias.is_empty() {
            return ssh.alias.clone();
        }
    }

    let dir_label = focused_leaf
        .cwd
        .file_name()
        .map(|s| s.to_string_lossy())
        .filter(|s| !s.is_empty())
        .map(|s| s.into_owned())
        .unwrap_or_else(|| {
            let s = focused_leaf.cwd.to_string_lossy();
            if s.is_empty() {
                "termul".to_string()
            } else {
                s.into_owned()
            }
        });

    let proc_name = focused_leaf.process_name.trim();
    if !proc_name.is_empty() && !is_shell_process(proc_name) {
        format!("{dir_label} · {proc_name}")
    } else {
        dir_label
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{SplitId, SplitNode, SshContext, TabId, TabLifecycle};
    use std::path::PathBuf;

    fn make_tab(leaf: SplitLeaf, title_override: Option<&str>) -> (Tab, SplitLeaf) {
        let id = leaf.id.clone();
        let tab = Tab {
            id: TabId::from("t1"),
            title_override: title_override.map(str::to_string),
            pinned: false,
            favorite_id: None,
            lifecycle: TabLifecycle::Active,
            root: SplitNode::Leaf(leaf.clone()),
            focused_split: id,
            zoomed_split: None,
            last_focused_at: 0,
            last_output_at: 0,
        };
        (tab, leaf)
    }

    #[test]
    fn smart_naming_priority() {
        let mut leaf = SplitLeaf::new(SplitId::from("s1"), PathBuf::from("/home/user/code/termul"));
        leaf.process_name = "zsh".to_string();
        let (tab, l) = make_tab(leaf.clone(), None);
        assert_eq!(compute_tab_title(&tab, &l), "termul");

        leaf.process_name = "cargo".to_string();
        let (tab, l) = make_tab(leaf.clone(), None);
        assert_eq!(compute_tab_title(&tab, &l), "termul · cargo");

        leaf.ssh = Some(SshContext {
            alias: "prod-db".to_string(),
            user: None,
            jump_host: None,
            raw_command: vec!["ssh".into(), "prod-db".into()],
        });
        let (tab, l) = make_tab(leaf.clone(), None);
        assert_eq!(compute_tab_title(&tab, &l), "prod-db");

        let (tab, l) = make_tab(leaf, Some("custom"));
        assert_eq!(compute_tab_title(&tab, &l), "custom");
    }

    #[test]
    fn login_shell_paths_and_non_utf8_cwd() {
        assert!(is_shell_process("-zsh"));
        assert!(is_shell_process("-/bin/zsh"));
        assert!(is_shell_process("/bin/-zsh"));
        assert!(is_shell_process(" /opt/homebrew/bin/fish "));
        assert!(!is_shell_process("cargo"));

        #[cfg(unix)]
        {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;
            let cwd = PathBuf::from(OsStr::from_bytes(b"/home/user/proj_\xff"));
            let leaf = SplitLeaf::new(SplitId::from("s1"), cwd);
            let (tab, l) = make_tab(leaf, None);
            assert_eq!(compute_tab_title(&tab, &l), "proj_\u{FFFD}");
        }
    }
}
