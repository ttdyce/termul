use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config as NucleoConfig, Matcher, Utf32Str};
use termul_core::{now_unix_secs, Axis, FavoriteId, SplitId, TabBarPosition, TabId, WindowId};
use termul_proto::{CommandAction, SearchHit, UiSnapshot};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptKind {
    RenameTab(TabId),
    SaveFavorite(TabId),
    RenameFavorite {
        id: FavoriteId,
        current_name: String,
    },
    CreateWindow,
    RenameWindow {
        id: WindowId,
        current_name: String,
    },
}

#[derive(Debug, Clone)]
pub enum QuickItemKind {
    Favorite(FavoriteId),
    ActiveTab(TabId),
    ArchivedTab(TabId),
}

#[derive(Debug, Clone)]
pub struct QuickItem {
    pub label: String,
    pub detail: String,
    pub group: &'static str,
    pub kind: QuickItemKind,
    pub score: u32,
}

#[derive(Debug, Clone)]
pub struct PaletteEntry {
    pub name: &'static str,
    pub shortcut: &'static str,
    pub action: PaletteAction,
}

#[derive(Debug, Clone)]
pub enum PaletteAction {
    Command(CommandAction),
    FocusRelativeTab(isize),
    FocusRelativeWindow(isize),
    OpenOverlay(OverlayTrigger),
    CloseWithGuard,
    Detach,
    Shutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayTrigger {
    QuickSwitcher,
    SshPicker,
    FavoriteManager,
    Settings,
    ArchiveDrawer,
    ScrollbackSearch,
    WindowSwitcher,
    CreateWindow,
    RenameCurrentWindow,
    DeleteCurrentWindow,
    RenameCurrentTab,
    SaveCurrentFavorite,
}

pub const SETTINGS_ROW_COUNT: usize = 9;

#[derive(Debug, Clone)]
pub enum OverlayState {
    None,
    QuickSwitcher {
        query: String,
        selected: usize,
        cmd_hold_cycling: bool,
    },
    SshPicker {
        query: String,
        selected: usize,
    },
    FavoriteManager {
        query: String,
        selected: usize,
    },
    Settings {
        selected: usize,
    },
    CommandPalette {
        query: String,
        selected: usize,
    },
    ScrollbackSearch {
        split_id: SplitId,
        query: String,
        matches: Vec<SearchHit>,
        selected: usize,
    },
    ArchiveDrawer {
        query: String,
        selected: usize,
    },
    WindowSwitcher {
        query: String,
        selected: usize,
    },
    TextPrompt {
        kind: PromptKind,
        input: String,
    },
    PinnedCloseConfirm,
    DeleteWindowConfirm {
        window_id: WindowId,
        window_name: String,
    },
}

impl OverlayState {
    pub fn is_open(&self) -> bool {
        !matches!(self, OverlayState::None)
    }
}

pub fn all_palette_entries() -> Vec<PaletteEntry> {
    vec![
        PaletteEntry {
            name: "New Tab",
            shortcut: "Ctrl+Space c",
            action: PaletteAction::Command(CommandAction::NewTab {
                title: None,
                cmd: None,
            }),
        },
        PaletteEntry {
            name: "Next Tab",
            shortcut: "Shift+Right / Ctrl+Space ]",
            action: PaletteAction::FocusRelativeTab(1),
        },
        PaletteEntry {
            name: "Previous Tab",
            shortcut: "Shift+Left / Ctrl+Space [",
            action: PaletteAction::FocusRelativeTab(-1),
        },
        PaletteEntry {
            name: "Last Used Tab",
            shortcut: "Ctrl+Space Tab",
            action: PaletteAction::Command(CommandAction::FocusLastTab),
        },
        PaletteEntry {
            name: "Pin All Tabs",
            shortcut: "",
            action: PaletteAction::Command(CommandAction::PinAllTabs),
        },
        PaletteEntry {
            name: "Split Right",
            shortcut: "Ctrl+Space \\",
            action: PaletteAction::Command(CommandAction::Split(Axis::Horizontal)),
        },
        PaletteEntry {
            name: "Split Down",
            shortcut: "Ctrl+Space -",
            action: PaletteAction::Command(CommandAction::Split(Axis::Vertical)),
        },
        PaletteEntry {
            name: "Close Split / Tab",
            shortcut: "Ctrl+Space x",
            action: PaletteAction::CloseWithGuard,
        },
        PaletteEntry {
            name: "Zoom / Unzoom Active Split",
            shortcut: "Ctrl+Space z",
            action: PaletteAction::Command(CommandAction::ToggleZoom),
        },
        PaletteEntry {
            name: "Pin / Unpin Tab",
            shortcut: "Ctrl+Space i",
            action: PaletteAction::Command(CommandAction::TogglePin(None)),
        },
        PaletteEntry {
            name: "Rename Tab",
            shortcut: "Ctrl+Space r",
            action: PaletteAction::OpenOverlay(OverlayTrigger::RenameCurrentTab),
        },
        PaletteEntry {
            name: "Save Tab as Favorite",
            shortcut: "Ctrl+Space *",
            action: PaletteAction::OpenOverlay(OverlayTrigger::SaveCurrentFavorite),
        },
        PaletteEntry {
            name: "Archive Tab Now",
            shortcut: "Ctrl+Space a",
            action: PaletteAction::Command(CommandAction::ArchiveTab(None)),
        },
        PaletteEntry {
            name: "Open Archive Drawer",
            shortcut: "Ctrl+Space A",
            action: PaletteAction::OpenOverlay(OverlayTrigger::ArchiveDrawer),
        },
        PaletteEntry {
            name: "Quick Switcher (Tabs, Favorites, Archive)",
            shortcut: "Cmd+P / Ctrl+Space p",
            action: PaletteAction::OpenOverlay(OverlayTrigger::QuickSwitcher),
        },
        PaletteEntry {
            name: "Pick SSH Host",
            shortcut: "",
            action: PaletteAction::OpenOverlay(OverlayTrigger::SshPicker),
        },
        PaletteEntry {
            name: "Manage Favorites (Spawn / Rename / Delete)",
            shortcut: "",
            action: PaletteAction::OpenOverlay(OverlayTrigger::FavoriteManager),
        },
        PaletteEntry {
            name: "Open Settings",
            shortcut: "Cmd+,",
            action: PaletteAction::OpenOverlay(OverlayTrigger::Settings),
        },
        PaletteEntry {
            name: "Search Scrollback",
            shortcut: "Cmd+F / Ctrl+Space /",
            action: PaletteAction::OpenOverlay(OverlayTrigger::ScrollbackSearch),
        },
        PaletteEntry {
            name: "Switch / Create Window",
            shortcut: "Ctrl+Space w",
            action: PaletteAction::OpenOverlay(OverlayTrigger::WindowSwitcher),
        },
        PaletteEntry {
            name: "Next Window",
            shortcut: "Ctrl+Shift+Right / Ctrl+Space )",
            action: PaletteAction::FocusRelativeWindow(1),
        },
        PaletteEntry {
            name: "Previous Window",
            shortcut: "Ctrl+Shift+Left / Ctrl+Space (",
            action: PaletteAction::FocusRelativeWindow(-1),
        },
        PaletteEntry {
            name: "Last Used Window",
            shortcut: "Opt+Tab",
            action: PaletteAction::Command(CommandAction::SwitchLastWindow),
        },
        PaletteEntry {
            name: "Create New Window",
            shortcut: "Ctrl+Space W",
            action: PaletteAction::OpenOverlay(OverlayTrigger::CreateWindow),
        },
        PaletteEntry {
            name: "Rename Current Window",
            shortcut: "Ctrl+Space R",
            action: PaletteAction::OpenOverlay(OverlayTrigger::RenameCurrentWindow),
        },
        PaletteEntry {
            name: "Delete Current Window",
            shortcut: "Ctrl+Space X",
            action: PaletteAction::OpenOverlay(OverlayTrigger::DeleteCurrentWindow),
        },
        PaletteEntry {
            name: "Detach Client",
            shortcut: "Ctrl+Space d",
            action: PaletteAction::Detach,
        },
        PaletteEntry {
            name: "Reload Config",
            shortcut: "",
            action: PaletteAction::Command(CommandAction::ReloadConfig),
        },
        PaletteEntry {
            name: "Status Bar: Bottom",
            shortcut: "",
            action: PaletteAction::Command(CommandAction::SetTabBarPosition(TabBarPosition::Bottom)),
        },
        PaletteEntry {
            name: "Status Bar: Top",
            shortcut: "",
            action: PaletteAction::Command(CommandAction::SetTabBarPosition(TabBarPosition::Top)),
        },
        PaletteEntry {
            name: "Status Bar: Left",
            shortcut: "",
            action: PaletteAction::Command(CommandAction::SetTabBarPosition(TabBarPosition::Left)),
        },
        PaletteEntry {
            name: "Status Bar: Right",
            shortcut: "",
            action: PaletteAction::Command(CommandAction::SetTabBarPosition(TabBarPosition::Right)),
        },
        PaletteEntry {
            name: "Kill Daemon Server",
            shortcut: "",
            action: PaletteAction::Shutdown,
        },
    ]
}

/// Builds Quick Switcher items with Favorites always pinned to the top.
pub fn filter_quick_items(snapshot: &UiSnapshot, query: &str) -> Vec<QuickItem> {
    let mut matcher = Matcher::new(NucleoConfig::DEFAULT);
    let pat = if query.trim().is_empty() {
        None
    } else {
        Some(Pattern::parse(
            query.trim(),
            CaseMatching::Ignore,
            Normalization::Smart,
        ))
    };
    let mut buf = Vec::new();

    let score_str = |text: &str, matcher: &mut Matcher, buf: &mut Vec<char>| -> Option<u32> {
        match &pat {
            None => Some(0),
            Some(p) => {
                buf.clear();
                p.score(Utf32Str::new(text, buf), matcher)
            }
        }
    };

    let mut favs = Vec::new();
    for fav in &snapshot.favorites {
        let hay = format!("{} favorite", fav.name);
        if let Some(score) = score_str(&hay, &mut matcher, &mut buf) {
            favs.push(QuickItem {
                label: fav.name.clone(),
                detail: format!("{} split(s)", fav.split_count),
                group: "★ Favorite",
                kind: QuickItemKind::Favorite(fav.id.clone()),
                score,
            });
        }
    }
    if pat.is_some() {
        favs.sort_by_key(|a| std::cmp::Reverse(a.score));
    }

    let mut rest = Vec::new();
    for tab in &snapshot.tabs {
        let hay = format!("{} tab", tab.title);
        if let Some(score) = score_str(&hay, &mut matcher, &mut buf) {
            rest.push(QuickItem {
                label: tab.title.clone(),
                detail: format!(
                    "{}{} split(s)",
                    if tab.pinned { "pinned · " } else { "" },
                    tab.split_count
                ),
                group: "Tab",
                kind: QuickItemKind::ActiveTab(tab.id.clone()),
                score,
            });
        }
    }

    for arch in &snapshot.archived_tabs {
        let hay = format!("{} {} archive", arch.title, arch.status_label);
        if let Some(score) = score_str(&hay, &mut matcher, &mut buf) {
            rest.push(QuickItem {
                label: arch.title.clone(),
                detail: format!("{} · {}", arch.window_name, arch.status_label),
                group: "Archive",
                kind: QuickItemKind::ArchivedTab(arch.id.clone()),
                score,
            });
        }
    }

    if pat.is_some() {
        rest.sort_by_key(|a| std::cmp::Reverse(a.score));
    }

    // Favorites remain pinned at top of Quick Switcher.
    favs.extend(rest);
    favs
}

pub fn filter_ssh_hosts<'a>(snapshot: &'a UiSnapshot, query: &str) -> Vec<&'a str> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return snapshot.ssh_hosts.iter().map(String::as_str).collect();
    }
    let mut matcher = Matcher::new(NucleoConfig::DEFAULT);
    let pat = Pattern::parse(trimmed, CaseMatching::Ignore, Normalization::Smart);
    let mut buf = Vec::new();
    let mut scored: Vec<(u32, &'a str)> = snapshot
        .ssh_hosts
        .iter()
        .filter_map(|host| {
            buf.clear();
            pat.score(Utf32Str::new(host, &mut buf), &mut matcher)
                .map(|s| (s, host.as_str()))
        })
        .collect();
    scored.sort_by_key(|a| std::cmp::Reverse(a.0));
    scored.into_iter().map(|(_, h)| h).collect()
}

pub fn filter_favorites<'a>(
    snapshot: &'a UiSnapshot,
    query: &str,
) -> Vec<&'a termul_proto::FavoriteSummary> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return snapshot.favorites.iter().collect();
    }
    let mut matcher = Matcher::new(NucleoConfig::DEFAULT);
    let pat = Pattern::parse(trimmed, CaseMatching::Ignore, Normalization::Smart);
    let mut buf = Vec::new();
    let mut scored: Vec<(u32, &'a termul_proto::FavoriteSummary)> = snapshot
        .favorites
        .iter()
        .filter_map(|fav| {
            buf.clear();
            pat.score(Utf32Str::new(&fav.name, &mut buf), &mut matcher)
                .map(|s| (s, fav))
        })
        .collect();
    scored.sort_by_key(|a| std::cmp::Reverse(a.0));
    scored.into_iter().map(|(_, f)| f).collect()
}

pub fn filter_palette_entries(query: &str) -> Vec<PaletteEntry> {
    let all = all_palette_entries();
    if query.trim().is_empty() {
        return all;
    }
    let mut matcher = Matcher::new(NucleoConfig::DEFAULT);
    let pat = Pattern::parse(query.trim(), CaseMatching::Ignore, Normalization::Smart);
    let mut buf = Vec::new();
    let mut scored: Vec<(u32, PaletteEntry)> = all
        .into_iter()
        .filter_map(|e| {
            buf.clear();
            let hay = format!("{} {}", e.name, e.shortcut);
            pat.score(Utf32Str::new(&hay, &mut buf), &mut matcher)
                .map(|s| (s, e))
        })
        .collect();
    scored.sort_by_key(|a| std::cmp::Reverse(a.0));
    scored.into_iter().map(|(_, e)| e).collect()
}

pub fn filter_archived_tabs<'a>(
    snapshot: &'a UiSnapshot,
    query: &str,
) -> Vec<(&'a termul_proto::ArchivedTabSummary, String)> {
    let now = now_unix_secs();
    let mut matcher = Matcher::new(NucleoConfig::DEFAULT);
    let pat = if query.trim().is_empty() {
        None
    } else {
        Some(Pattern::parse(
            query.trim(),
            CaseMatching::Ignore,
            Normalization::Smart,
        ))
    };
    let mut buf = Vec::new();

    let mut out: Vec<(u32, &'a termul_proto::ArchivedTabSummary, String)> = snapshot
        .archived_tabs
        .iter()
        .filter_map(|arch| {
            let age = format_age(now - arch.archived_at);
            let status = if arch.warm {
                arch.status_label.clone()
            } else {
                format!("○ cold · {age}")
            };
            let score = match &pat {
                None => 0,
                Some(p) => {
                    buf.clear();
                    let hay = format!("{} {} {}", arch.title, status, arch.window_name);
                    p.score(Utf32Str::new(&hay, &mut buf), &mut matcher)?
                }
            };
            Some((score, arch, status))
        })
        .collect();

    if pat.is_some() {
        out.sort_by_key(|a| std::cmp::Reverse(a.0));
    }
    out.into_iter().map(|(_, a, s)| (a, s)).collect()
}

pub fn format_age(secs: i64) -> String {
    let s = secs.max(0);
    if s < 60 {
        format!("{s}s ago")
    } else if s < 3600 {
        format!("{}m ago", s / 60)
    } else if s < 86400 {
        format!("{}h ago", s / 3600)
    } else {
        format!("{}d ago", s / 86400)
    }
}

/// Returns sorted, deduplicated UTF-32 char indices in `label` that match `query`.
pub fn fuzzy_match_indices(label: &str, query: &str) -> Vec<u32> {
    let trimmed = query.trim();
    if trimmed.is_empty() || label.is_empty() {
        return Vec::new();
    }
    let mut matcher = Matcher::new(NucleoConfig::DEFAULT);
    let pat = Pattern::parse(trimmed, CaseMatching::Ignore, Normalization::Smart);
    let mut buf = Vec::new();
    let mut indices = Vec::new();
    if pat
        .indices(Utf32Str::new(label, &mut buf), &mut matcher, &mut indices)
        .is_some()
    {
        indices.sort_unstable();
        indices.dedup();
        indices
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use termul_core::WindowId;
    use termul_proto::{ArchivedTabSummary, FavoriteSummary, TabSummary};

    #[test]
    fn quick_switcher_pins_favorites_to_top_and_filters() {
        let snap = UiSnapshot {
            window_id: WindowId::from("w1"),
            window_name: "main".into(),
            windows: vec![],
            active_tab: TabId::from("t1"),
            tabs: vec![TabSummary {
                id: TabId::from("t1"),
                title: "api-server".into(),
                pinned: false,
                is_favorite: false,
                split_count: 1,
                is_active: true,
                preview: None,
            }],
            focused_split: SplitId::from("s1"),
            zoomed: false,
            splits: vec![],
            borders: vec![],
            focused_ssh: None,
            archive_count: 1,
            archived_tabs: vec![ArchivedTabSummary {
                id: TabId::from("t2"),
                window_id: WindowId::from("w1"),
                window_name: "main".into(),
                title: "api-worker".into(),
                warm: true,
                archived_at: 100,
                status_label: "● running: cargo".into(),
                ssh_alias: None,
                split_count: 1,
                preview: None,
            }],
            favorites: vec![FavoriteSummary {
                id: FavoriteId::from("f1"),
                name: "api-stack".into(),
                split_count: 3,
                preview: None,
            }],
            ssh_hosts: vec!["prod-api".into(), "staging-db".into()],
        };

        let all = filter_quick_items(&snap, "");
        assert_eq!(all[0].group, "★ Favorite");
        assert_eq!(all[0].label, "api-stack");

        let filtered = filter_quick_items(&snap, "api");
        assert_eq!(filtered[0].group, "★ Favorite");
        assert!(!filtered.iter().any(|i| i.label == "prod-api"));
        assert!(!filtered.iter().any(|i| i.label == "staging-db"));

        let ssh_filtered = filter_ssh_hosts(&snap, "prod");
        assert_eq!(ssh_filtered, vec!["prod-api"]);
    }

    #[test]
    fn command_palette_fuzzy_search() {
        let entries = filter_palette_entries("spl r");
        assert!(!entries.is_empty());
        assert_eq!(entries[0].name, "Split Right");
    }

    #[test]
    fn fuzzy_match_indices_extracts_char_positions_safely() {
        assert!(fuzzy_match_indices("api-server", "").is_empty());
        assert!(fuzzy_match_indices("api-server", "   ").is_empty());
        let idxs = fuzzy_match_indices("Split Right", "sr");
        assert!(!idxs.is_empty());
        assert!(idxs.contains(&0));
        assert!(idxs.contains(&6));

        // Multibyte UTF-8 label stays bounded by char count
        let utf8 = fuzzy_match_indices("日本語-api", "api");
        assert_eq!(utf8, vec![4, 5, 6]);
    }
}
