use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config as NucleoConfig, Matcher, Utf32Str};
use termul_core::{
    now_unix_secs, Axis, Config, FavoriteId, SplitId, TabBarPosition, TabId, WindowId,
};
use termul_proto::{
    CharFindKind, CommandAction, ScrollbackSelectionKind, SearchHit, UiSnapshot,
};
use unicode_width::UnicodeWidthChar;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TextInput {
    pub text: String,
    pub cursor: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextInputOutcome {
    Unhandled,
    Moved,
    Edited,
}

impl From<&str> for TextInput {
    fn from(s: &str) -> Self {
        Self::new(s)
    }
}

impl From<String> for TextInput {
    fn from(s: String) -> Self {
        Self::new(s)
    }
}

impl TextInput {
    pub fn new(initial: impl Into<String>) -> Self {
        let text = initial.into();
        let cursor = text.len();
        Self { text, cursor }
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }

    fn clamp_cursor(&mut self) {
        self.cursor = self.cursor.min(self.text.len());
        while self.cursor > 0 && !self.text.is_char_boundary(self.cursor) {
            self.cursor -= 1;
        }
    }

    fn prev_char_boundary(&self, idx: usize) -> usize {
        let mut i = idx.min(self.text.len());
        if i == 0 {
            return 0;
        }
        i -= 1;
        while i > 0 && !self.text.is_char_boundary(i) {
            i -= 1;
        }
        i
    }

    fn next_char_boundary(&self, idx: usize) -> usize {
        let idx = idx.min(self.text.len());
        if idx >= self.text.len() {
            return self.text.len();
        }
        let mut i = idx + 1;
        while i < self.text.len() && !self.text.is_char_boundary(i) {
            i += 1;
        }
        i
    }

    fn is_word_char(ch: char) -> bool {
        ch.is_alphanumeric() || ch == '_'
    }

    fn word_left_boundary(&self, idx: usize) -> usize {
        let mut i = idx.min(self.text.len());
        while i > 0 {
            let p = self.prev_char_boundary(i);
            let ch = self.text[p..i].chars().next().unwrap_or(' ');
            if Self::is_word_char(ch) {
                break;
            }
            i = p;
        }
        while i > 0 {
            let p = self.prev_char_boundary(i);
            let ch = self.text[p..i].chars().next().unwrap_or(' ');
            if !Self::is_word_char(ch) {
                break;
            }
            i = p;
        }
        i
    }

    fn word_right_boundary(&self, idx: usize) -> usize {
        let mut i = idx.min(self.text.len());
        let len = self.text.len();
        while i < len {
            let n = self.next_char_boundary(i);
            let ch = self.text[i..n].chars().next().unwrap_or(' ');
            if Self::is_word_char(ch) {
                break;
            }
            i = n;
        }
        while i < len {
            let n = self.next_char_boundary(i);
            let ch = self.text[i..n].chars().next().unwrap_or(' ');
            if !Self::is_word_char(ch) {
                break;
            }
            i = n;
        }
        i
    }

    pub fn insert_char(&mut self, ch: char) {
        self.clamp_cursor();
        self.text.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
    }

    pub fn insert_str(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        self.clamp_cursor();
        self.text.insert_str(self.cursor, s);
        self.cursor += s.len();
    }

    pub fn move_left(&mut self) -> bool {
        self.clamp_cursor();
        if self.cursor == 0 {
            return false;
        }
        self.cursor = self.prev_char_boundary(self.cursor);
        true
    }

    pub fn move_right(&mut self) -> bool {
        self.clamp_cursor();
        if self.cursor >= self.text.len() {
            return false;
        }
        self.cursor = self.next_char_boundary(self.cursor);
        true
    }

    pub fn move_home(&mut self) -> bool {
        self.clamp_cursor();
        if self.cursor == 0 {
            return false;
        }
        self.cursor = 0;
        true
    }

    pub fn move_end(&mut self) -> bool {
        self.clamp_cursor();
        if self.cursor == self.text.len() {
            return false;
        }
        self.cursor = self.text.len();
        true
    }

    pub fn move_word_left(&mut self) -> bool {
        self.clamp_cursor();
        let next = self.word_left_boundary(self.cursor);
        if next == self.cursor {
            return false;
        }
        self.cursor = next;
        true
    }

    pub fn move_word_right(&mut self) -> bool {
        self.clamp_cursor();
        let next = self.word_right_boundary(self.cursor);
        if next == self.cursor {
            return false;
        }
        self.cursor = next;
        true
    }

    pub fn backspace(&mut self) -> bool {
        self.clamp_cursor();
        if self.cursor == 0 {
            return false;
        }
        let prev = self.prev_char_boundary(self.cursor);
        self.text.drain(prev..self.cursor);
        self.cursor = prev;
        true
    }

    pub fn delete(&mut self) -> bool {
        self.clamp_cursor();
        if self.cursor >= self.text.len() {
            return false;
        }
        let next = self.next_char_boundary(self.cursor);
        self.text.drain(self.cursor..next);
        true
    }

    pub fn delete_word_left(&mut self) -> bool {
        self.clamp_cursor();
        if self.cursor == 0 {
            return false;
        }
        let target = self.word_left_boundary(self.cursor);
        if target == self.cursor {
            return false;
        }
        self.text.drain(target..self.cursor);
        self.cursor = target;
        true
    }

    pub fn delete_word_right(&mut self) -> bool {
        self.clamp_cursor();
        if self.cursor >= self.text.len() {
            return false;
        }
        let target = self.word_right_boundary(self.cursor);
        if target == self.cursor {
            return false;
        }
        self.text.drain(self.cursor..target);
        true
    }

    pub fn delete_to_start(&mut self) -> bool {
        self.clamp_cursor();
        if self.cursor == 0 {
            return false;
        }
        self.text.drain(0..self.cursor);
        self.cursor = 0;
        true
    }

    pub fn delete_to_end(&mut self) -> bool {
        self.clamp_cursor();
        if self.cursor >= self.text.len() {
            return false;
        }
        self.text.truncate(self.cursor);
        true
    }

    /// Computes a horizontally scrolled visible substring keeping `cursor` within `max_cols`,
    /// returning `(visible_text, cursor_display_col_within_visible_text)`.
    pub fn visible_window(&self, max_cols: usize) -> (String, u16) {
        if max_cols == 0 {
            return (String::new(), 0);
        }
        let cursor = self.cursor.min(self.text.len());
        let mut cursor_col = 0usize;
        let mut chars: Vec<(usize, char, usize, usize)> = Vec::new(); // (byte_idx, ch, col_start, width)
        let mut total_col = 0usize;
        for (byte_idx, ch) in self.text.char_indices() {
            let clean_ch = if ch.is_control() { ' ' } else { ch };
            let w = UnicodeWidthChar::width(clean_ch).unwrap_or(1);
            if byte_idx == cursor {
                cursor_col = total_col;
            }
            chars.push((byte_idx, clean_ch, total_col, w));
            total_col += w;
        }
        if cursor >= self.text.len() {
            cursor_col = total_col;
        }

        let start_col = if cursor_col >= max_cols {
            cursor_col - max_cols + 1
        } else {
            0
        };
        let end_col = start_col + max_cols;
        let mut out = String::new();
        let mut drawn_start: Option<usize> = None;
        for &(_bidx, ch, col_start, w) in &chars {
            if col_start < start_col {
                continue;
            }
            if col_start + w > end_col {
                break;
            }
            if drawn_start.is_none() {
                drawn_start = Some(col_start);
            }
            out.push(ch);
        }
        let rel_cursor = cursor_col.saturating_sub(drawn_start.unwrap_or(start_col));
        (out, rel_cursor.min(max_cols) as u16)
    }

    pub fn handle_key(&mut self, key: KeyEvent, allow_bare_delete: bool) -> TextInputOutcome {
        let super_mod = key.modifiers.contains(KeyModifiers::SUPER);
        let alt_mod = key.modifiers.contains(KeyModifiers::ALT);
        let ctrl_mod = key.modifiers.contains(KeyModifiers::CONTROL);
        let plain_mod = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);

        match key.code {
            KeyCode::Left => {
                if super_mod {
                    self.move_home();
                    TextInputOutcome::Moved
                } else if alt_mod || ctrl_mod {
                    self.move_word_left();
                    TextInputOutcome::Moved
                } else if plain_mod {
                    self.move_left();
                    TextInputOutcome::Moved
                } else {
                    TextInputOutcome::Unhandled
                }
            }
            KeyCode::Right => {
                if super_mod {
                    self.move_end();
                    TextInputOutcome::Moved
                } else if alt_mod || ctrl_mod {
                    self.move_word_right();
                    TextInputOutcome::Moved
                } else if plain_mod {
                    self.move_right();
                    TextInputOutcome::Moved
                } else {
                    TextInputOutcome::Unhandled
                }
            }
            KeyCode::Home => {
                self.move_home();
                TextInputOutcome::Moved
            }
            KeyCode::End => {
                self.move_end();
                TextInputOutcome::Moved
            }
            KeyCode::Backspace => {
                let changed = if super_mod {
                    self.delete_to_start()
                } else if alt_mod || ctrl_mod {
                    self.delete_word_left()
                } else {
                    self.backspace()
                };
                if changed {
                    TextInputOutcome::Edited
                } else {
                    TextInputOutcome::Moved
                }
            }
            KeyCode::Delete => {
                let changed = if super_mod {
                    self.delete_to_end()
                } else if alt_mod || ctrl_mod {
                    self.delete_word_right()
                } else if allow_bare_delete {
                    self.delete()
                } else {
                    return TextInputOutcome::Unhandled;
                };
                if changed {
                    TextInputOutcome::Edited
                } else {
                    TextInputOutcome::Moved
                }
            }
            KeyCode::Char(c) if key.modifiers == KeyModifiers::ALT => match c.to_ascii_lowercase() {
                'b' => {
                    self.move_word_left();
                    TextInputOutcome::Moved
                }
                'f' => {
                    self.move_word_right();
                    TextInputOutcome::Moved
                }
                'd' => {
                    if self.delete_word_right() {
                        TextInputOutcome::Edited
                    } else {
                        TextInputOutcome::Moved
                    }
                }
                _ => TextInputOutcome::Unhandled,
            },
            KeyCode::Char(c) if key.modifiers == KeyModifiers::CONTROL => {
                match c.to_ascii_lowercase() {
                    'a' => {
                        self.move_home();
                        TextInputOutcome::Moved
                    }
                    'e' => {
                        self.move_end();
                        TextInputOutcome::Moved
                    }
                    'b' => {
                        self.move_left();
                        TextInputOutcome::Moved
                    }
                    'f' => {
                        self.move_right();
                        TextInputOutcome::Moved
                    }
                    'w' => {
                        if self.delete_word_left() {
                            TextInputOutcome::Edited
                        } else {
                            TextInputOutcome::Moved
                        }
                    }
                    'u' => {
                        if self.delete_to_start() {
                            TextInputOutcome::Edited
                        } else {
                            TextInputOutcome::Moved
                        }
                    }
                    'k' => {
                        if self.delete_to_end() {
                            TextInputOutcome::Edited
                        } else {
                            TextInputOutcome::Moved
                        }
                    }
                    _ => TextInputOutcome::Unhandled,
                }
            }
            KeyCode::Char(c) if plain_mod => {
                let ch = if key.modifiers.contains(KeyModifiers::SHIFT) && c.is_ascii_lowercase() {
                    c.to_ascii_uppercase()
                } else {
                    c
                };
                self.insert_char(ch);
                TextInputOutcome::Edited
            }
            _ => TextInputOutcome::Unhandled,
        }
    }
}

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
    pub description: &'static str,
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
    ScrollbackMode,
    WindowSwitcher,
    CreateWindow,
    RenameCurrentWindow,
    DeleteCurrentWindow,
    RenameCurrentTab,
    SaveCurrentFavorite,
    KeyBindings,
}

pub const SETTINGS_ROW_COUNT: usize = 9;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollbackSearchDir {
    Forward,
    Backward,
}

#[derive(Debug, Clone, Default)]
pub struct ScrollbackState {
    pub split_id: SplitId,
    pub selection: Option<ScrollbackSelectionKind>,
    pub count_buf: String,
    pub pending_find: Option<CharFindKind>,
    pub last_find: Option<(CharFindKind, char)>,
    pub pending_yank: bool,
    pub search_input_active: bool,
    pub search_dir: Option<ScrollbackSearchDir>,
    pub search_query: TextInput,
    pub search_matches: Vec<SearchHit>,
    pub search_selected: Option<usize>,
    pub search_origin: Option<(i32, u16)>,
}

impl ScrollbackState {
    pub fn new(split_id: SplitId) -> Self {
        Self {
            split_id,
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone)]
pub enum OverlayState {
    None,
    QuickSwitcher {
        query: TextInput,
        selected: usize,
        cmd_hold_cycling: bool,
    },
    SshPicker {
        query: TextInput,
        selected: usize,
    },
    FavoriteManager {
        query: TextInput,
        selected: usize,
    },
    Settings {
        selected: usize,
    },
    CommandPalette {
        query: TextInput,
        selected: usize,
    },
    ScrollbackSearch {
        split_id: SplitId,
        query: TextInput,
        matches: Vec<SearchHit>,
        selected: usize,
    },
    Scrollback(Box<ScrollbackState>),
    ArchiveDrawer {
        query: TextInput,
        selected: usize,
    },
    WindowSwitcher {
        query: TextInput,
        selected: usize,
    },
    KeyBindings {
        query: TextInput,
        selected: usize,
    },
    TextPrompt {
        kind: PromptKind,
        input: TextInput,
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
            description: "",
            shortcut: "Ctrl+Space c",
            action: PaletteAction::Command(CommandAction::NewTab {
                title: None,
                cmd: None,
            }),
        },
        PaletteEntry {
            name: "Next Tab",
            description: "",
            shortcut: "Shift+Right / Ctrl+Space }",
            action: PaletteAction::FocusRelativeTab(1),
        },
        PaletteEntry {
            name: "Previous Tab",
            description: "",
            shortcut: "Shift+Left / Ctrl+Space {",
            action: PaletteAction::FocusRelativeTab(-1),
        },
        PaletteEntry {
            name: "Last Used Tab",
            description: "",
            shortcut: "Ctrl+Space Tab",
            action: PaletteAction::Command(CommandAction::FocusLastTab),
        },
        PaletteEntry {
            name: "Pin All Tabs",
            description: "",
            shortcut: "",
            action: PaletteAction::Command(CommandAction::PinAllTabs),
        },
        PaletteEntry {
            name: "Split Right",
            description: "",
            shortcut: "Ctrl+Space \\",
            action: PaletteAction::Command(CommandAction::Split(Axis::Horizontal)),
        },
        PaletteEntry {
            name: "Split Down",
            description: "",
            shortcut: "Ctrl+Space -",
            action: PaletteAction::Command(CommandAction::Split(Axis::Vertical)),
        },
        PaletteEntry {
            name: "Close Split / Tab",
            description: "",
            shortcut: "Ctrl+Space x",
            action: PaletteAction::CloseWithGuard,
        },
        PaletteEntry {
            name: "Zoom / Unzoom Active Split",
            description: "",
            shortcut: "Ctrl+Space z",
            action: PaletteAction::Command(CommandAction::ToggleZoom),
        },
        PaletteEntry {
            name: "Pin / Unpin Tab",
            description: "",
            shortcut: "Ctrl+Space i",
            action: PaletteAction::Command(CommandAction::TogglePin(None)),
        },
        PaletteEntry {
            name: "Rename Tab",
            description: "",
            shortcut: "Ctrl+Space r",
            action: PaletteAction::OpenOverlay(OverlayTrigger::RenameCurrentTab),
        },
        PaletteEntry {
            name: "Save Tab as Favorite",
            description: "",
            shortcut: "Ctrl+Space *",
            action: PaletteAction::OpenOverlay(OverlayTrigger::SaveCurrentFavorite),
        },
        PaletteEntry {
            name: "Archive Tab Now",
            description: "",
            shortcut: "Ctrl+Space a",
            action: PaletteAction::Command(CommandAction::ArchiveTab(None)),
        },
        PaletteEntry {
            name: "Open Archive Drawer",
            description: "",
            shortcut: "Ctrl+Space A",
            action: PaletteAction::OpenOverlay(OverlayTrigger::ArchiveDrawer),
        },
        PaletteEntry {
            name: "Quick Switcher (Tabs, Favorites, Archive)",
            description: "",
            shortcut: "Cmd+P / Ctrl+Space p",
            action: PaletteAction::OpenOverlay(OverlayTrigger::QuickSwitcher),
        },
        PaletteEntry {
            name: "Pick SSH Host",
            description: "",
            shortcut: "",
            action: PaletteAction::OpenOverlay(OverlayTrigger::SshPicker),
        },
        PaletteEntry {
            name: "Manage Favorites (Spawn / Rename / Delete)",
            description: "",
            shortcut: "",
            action: PaletteAction::OpenOverlay(OverlayTrigger::FavoriteManager),
        },
        PaletteEntry {
            name: "Open Settings",
            description: "",
            shortcut: "Cmd+,",
            action: PaletteAction::OpenOverlay(OverlayTrigger::Settings),
        },
        PaletteEntry {
            name: "Show Key Bindings",
            description: "Keyboard Shortcuts",
            shortcut: "Ctrl+Space ?",
            action: PaletteAction::OpenOverlay(OverlayTrigger::KeyBindings),
        },
        PaletteEntry {
            name: "Search Scrollback",
            description: "",
            shortcut: "Cmd+F / Ctrl+Space /",
            action: PaletteAction::OpenOverlay(OverlayTrigger::ScrollbackSearch),
        },
        PaletteEntry {
            name: "Enter Scrollback Mode",
            description: "",
            shortcut: "Ctrl+Space [ / PgUp",
            action: PaletteAction::OpenOverlay(OverlayTrigger::ScrollbackMode),
        },
        PaletteEntry {
            name: "Switch / Create Window",
            description: "",
            shortcut: "Ctrl+Space w",
            action: PaletteAction::OpenOverlay(OverlayTrigger::WindowSwitcher),
        },
        PaletteEntry {
            name: "Next Window",
            description: "",
            shortcut: "Ctrl+Shift+Right / Ctrl+Space )",
            action: PaletteAction::FocusRelativeWindow(1),
        },
        PaletteEntry {
            name: "Previous Window",
            description: "",
            shortcut: "Ctrl+Shift+Left / Ctrl+Space (",
            action: PaletteAction::FocusRelativeWindow(-1),
        },
        PaletteEntry {
            name: "Last Used Window",
            description: "",
            shortcut: "Opt+Tab",
            action: PaletteAction::Command(CommandAction::SwitchLastWindow),
        },
        PaletteEntry {
            name: "Create New Window",
            description: "",
            shortcut: "Ctrl+Space W",
            action: PaletteAction::OpenOverlay(OverlayTrigger::CreateWindow),
        },
        PaletteEntry {
            name: "Rename Current Window",
            description: "",
            shortcut: "Ctrl+Space R",
            action: PaletteAction::OpenOverlay(OverlayTrigger::RenameCurrentWindow),
        },
        PaletteEntry {
            name: "Delete Current Window",
            description: "",
            shortcut: "Ctrl+Space X",
            action: PaletteAction::OpenOverlay(OverlayTrigger::DeleteCurrentWindow),
        },
        PaletteEntry {
            name: "Detach Client",
            description: "",
            shortcut: "Ctrl+Space d",
            action: PaletteAction::Detach,
        },
        PaletteEntry {
            name: "Reload Config",
            description: "",
            shortcut: "",
            action: PaletteAction::Command(CommandAction::ReloadConfig),
        },
        PaletteEntry {
            name: "Status Bar: Bottom",
            description: "",
            shortcut: "",
            action: PaletteAction::Command(CommandAction::SetTabBarPosition(TabBarPosition::Bottom)),
        },
        PaletteEntry {
            name: "Status Bar: Top",
            description: "",
            shortcut: "",
            action: PaletteAction::Command(CommandAction::SetTabBarPosition(TabBarPosition::Top)),
        },
        PaletteEntry {
            name: "Status Bar: Left",
            description: "",
            shortcut: "",
            action: PaletteAction::Command(CommandAction::SetTabBarPosition(TabBarPosition::Left)),
        },
        PaletteEntry {
            name: "Status Bar: Right",
            description: "",
            shortcut: "",
            action: PaletteAction::Command(CommandAction::SetTabBarPosition(TabBarPosition::Right)),
        },
        PaletteEntry {
            name: "Kill Daemon Server",
            description: "",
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
            let hay = format!("{} {} {}", e.name, e.description, e.shortcut);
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

pub fn format_key_display(spec: &str) -> String {
    let mut parts = Vec::new();
    for raw in spec.split('+') {
        let p = match raw.trim().to_ascii_lowercase().as_str() {
            "ctrl" | "control" => "Ctrl",
            "cmd" | "super" | "meta" => "Cmd",
            "shift" => "Shift",
            "alt" | "opt" | "option" => "Opt",
            "space" => "Space",
            "left" => "Left",
            "right" => "Right",
            "up" => "Up",
            "down" => "Down",
            "tab" => "Tab",
            "enter" | "return" => "Enter",
            "esc" | "escape" => "Esc",
            "backspace" => "Backspace",
            "delete" | "del" => "Delete",
            "home" => "Home",
            "end" => "End",
            "pageup" | "pgup" => "PgUp",
            "pagedown" | "pgdn" => "PgDn",
            other => {
                if other.len() == 1 {
                    parts.push(other.to_ascii_uppercase());
                    continue;
                }
                parts.push(other.to_string());
                continue;
            }
        };
        parts.push(p.to_string());
    }
    parts.join("+")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyBindingItem {
    pub category: &'static str,
    pub action: String,
    pub shortcut: String,
}

fn fmt_optional_combo(prefix: &str, direct: &str, fallback: Option<String>) -> String {
    let direct_disp = if direct.trim().is_empty() {
        None
    } else {
        Some(format_key_display(direct))
    };
    match (direct_disp, fallback) {
        (Some(d), Some(f)) => format!("{d}  /  {f}"),
        (Some(d), None) => d,
        (None, Some(f)) => f,
        (None, None) => format!("{prefix} ..."),
    }
}

pub fn build_key_bindings(config: &Config) -> Vec<KeyBindingItem> {
    let p = format_key_display(&config.keys.prefix);
    let qs = format_key_display(&config.keys.quick_switcher);
    let cp = format_key_display(&config.keys.command_palette);
    let sr = format_key_display(&config.keys.search);

    let item = |category: &'static str, action: &str, shortcut: String| KeyBindingItem {
        category,
        action: action.to_string(),
        shortcut,
    };

    vec![
        item(
            "GENERAL & OVERLAYS",
            "Command Prefix",
            format!("{p} (press twice to send)"),
        ),
        item(
            "GENERAL & OVERLAYS",
            "Command Palette",
            format!("{cp}  /  {p} :  /  {p} Space"),
        ),
        item(
            "GENERAL & OVERLAYS",
            "Quick Switcher (hold modifier to cycle)",
            format!("{qs}  /  {p} p"),
        ),
        item(
            "GENERAL & OVERLAYS",
            "Show Key Bindings (Keyboard Shortcuts)",
            format!("{p} ?"),
        ),
        item(
            "GENERAL & OVERLAYS",
            "Search Scrollback",
            format!("{sr}  /  {p} /"),
        ),
        item(
            "GENERAL & OVERLAYS",
            "Open Settings",
            fmt_optional_combo(&p, &config.keys.settings, None),
        ),
        item("GENERAL & OVERLAYS", "Detach Client", format!("{p} d")),
        item("TABS", "New Tab", format!("Cmd+T  /  {p} c")),
        item(
            "TABS",
            "Previous Tab",
            fmt_optional_combo(&p, &config.keys.prev_tab, Some(format!("{p} {{"))),
        ),
        item(
            "TABS",
            "Next Tab",
            fmt_optional_combo(&p, &config.keys.next_tab, Some(format!("{p} }}  /  {p} ]"))),
        ),
        item("TABS", "Last Used Tab", format!("{p} Tab")),
        item("TABS", "Focus Tab 1-9 / Last Tab", format!("{p} 1-9  /  {p} 0")),
        item("TABS", "Rename Active Tab", format!("{p} r")),
        item("TABS", "Pin / Unpin Tab", format!("{p} i")),
        item("TABS", "Save Tab as Favorite", format!("{p} *")),
        item("TABS", "Archive Active Tab", format!("{p} a")),
        item("TABS", "Open Archive Drawer", format!("{p} A")),
        item("TABS", "Close Split / Tab", format!("{p} x")),
        item("SPLITS", "Split Right (Horizontal)", format!("{p} \\  /  {p} v")),
        item("SPLITS", "Split Down (Vertical)", format!("{p} -  /  {p} s")),
        item(
            "SPLITS",
            "Focus Split (Left/Down/Up/Right)",
            format!("{p} h/j/k/l  /  Arrows"),
        ),
        item(
            "SPLITS",
            "Resize Split",
            format!("{p} H/J/K/L"),
        ),
        item("SPLITS", "Zoom / Unzoom Active Split", format!("{p} z")),
        item("WINDOWS", "Window Switcher", format!("{p} w")),
        item(
            "WINDOWS",
            "Previous Window",
            fmt_optional_combo(&p, &config.keys.prev_window, Some(format!("{p} ("))),
        ),
        item(
            "WINDOWS",
            "Next Window",
            fmt_optional_combo(&p, &config.keys.next_window, Some(format!("{p} )"))),
        ),
        item(
            "WINDOWS",
            "Last Used Window",
            fmt_optional_combo(&p, &config.keys.last_window, None),
        ),
        item("WINDOWS", "Create / Rename / Delete Window", format!("{p} W  /  {p} R  /  {p} X")),
        item(
            "SCROLLBACK MODE",
            "Enter Scrollback Mode / Enter & Page Up",
            format!("{p} [  /  {p} PgUp"),
        ),
        item(
            "SCROLLBACK MODE",
            "Cursor Motion (with optional count)",
            "h/j/k/l  /  Arrows  /  w b e W B E".into(),
        ),
        item(
            "SCROLLBACK MODE",
            "Line / Paragraph / Bracket Jumps",
            "0 Home ^ _ $ End  /  { }  /  %".into(),
        ),
        item(
            "SCROLLBACK MODE",
            "Screen / History Jumps",
            "H M L  /  g G [n]g [n]G  /  Ctrl+Home/End".into(),
        ),
        item(
            "SCROLLBACK MODE",
            "Scroll Page / Half-Page / Line",
            "PgUp/Dn Ctrl+b/f  /  Ctrl+u/d  /  Ctrl+y/e".into(),
        ),
        item(
            "SCROLLBACK MODE",
            "Find Char on Line (repeat / reverse)",
            "f F t T <ch>  /  ;  /  ,".into(),
        ),
        item(
            "SCROLLBACK MODE",
            "Search Backward / Forward & Next/Prev",
            format!("{sr} ? /  /  n / N"),
        ),
        item(
            "SCROLLBACK MODE",
            "Visual Selection (Char / Line / Block / Swap)",
            "v Space  /  V  /  Ctrl+v  /  o".into(),
        ),
        item(
            "SCROLLBACK MODE",
            "Copy / Yank Line / Exit",
            "y Enter (sel)  /  yy Y  /  q Esc Ctrl+C".into(),
        ),
        item(
            "SEARCH & TEXT INPUT",
            "Find Match: Older (Up) / Newer (Down)",
            "Enter / Up (older)  /  Shift+Enter / Down (newer)".into(),
        ),
        item(
            "SEARCH & TEXT INPUT",
            "Move Cursor by Char / Word / Line Edges",
            "Left/Right  /  Opt+Arrows  /  Cmd+Arrows Home/End".into(),
        ),
        item(
            "SEARCH & TEXT INPUT",
            "Delete Char / Word / Line Start or End",
            "Bksp Del  /  Opt+Bksp/Del  /  Cmd+Bksp/Del".into(),
        ),
        item(
            "SEARCH & TEXT INPUT",
            "Copy Text While Searching",
            "Mouse Drag on split".into(),
        ),
    ]
}

pub fn filter_key_bindings(config: &Config, query: &str) -> Vec<KeyBindingItem> {
    let all = build_key_bindings(config);
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return all;
    }
    let mut matcher = Matcher::new(NucleoConfig::DEFAULT);
    let pat = Pattern::parse(trimmed, CaseMatching::Ignore, Normalization::Smart);
    let mut buf = Vec::new();
    let mut scored: Vec<(u32, KeyBindingItem)> = all
        .into_iter()
        .filter_map(|item| {
            buf.clear();
            let hay = format!("{} {} {}", item.category, item.action, item.shortcut);
            pat.score(Utf32Str::new(&hay, &mut buf), &mut matcher)
                .map(|s| (s, item))
        })
        .collect();
    scored.sort_by_key(|a| std::cmp::Reverse(a.0));
    scored.into_iter().map(|(_, item)| item).collect()
}

pub fn format_key_bindings_plain(config: &Config) -> String {
    let items = build_key_bindings(config);
    let max_action = items
        .iter()
        .map(|i| i.action.chars().count())
        .max()
        .unwrap_or(20)
        .max(20);
    let mut out = String::from("termul Key Bindings (Keyboard Shortcuts)\n");
    let mut last_cat = "";
    for item in items {
        if item.category != last_cat {
            out.push('\n');
            out.push_str(item.category);
            out.push('\n');
            last_cat = item.category;
        }
        out.push_str(&format!(
            "  {:<width$}  {}\n",
            item.action,
            item.shortcut,
            width = max_action
        ));
    }
    out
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

    #[test]
    fn text_input_cursor_movement_word_jumps_and_deletions() {
        let mut ti = TextInput::new("hello world foo");
        assert_eq!(ti.cursor, "hello world foo".len());

        // Move left by char
        assert!(ti.move_left());
        assert_eq!(ti.cursor, "hello world fo".len());

        // Move home and right
        assert!(ti.move_home());
        assert_eq!(ti.cursor, 0);
        assert!(ti.move_right());
        assert_eq!(ti.cursor, 1);

        // Opt+Right word jump -> after "hello"
        assert!(matches!(
            ti.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::ALT), true),
            TextInputOutcome::Moved
        ));
        assert_eq!(&ti.text[..ti.cursor], "hello");

        // Insert mid-string
        ti.insert_char('-');
        assert_eq!(ti.text, "hello- world foo");

        // Opt+Left word jump -> back to 0 ("hello")
        assert!(matches!(
            ti.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::ALT), true),
            TextInputOutcome::Moved
        ));
        assert_eq!(ti.cursor, 0);

        // Cmd+Right -> end; Opt+Backspace -> deletes "foo"
        ti.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::SUPER), true);
        assert_eq!(ti.cursor, ti.text.len());
        assert!(matches!(
            ti.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::ALT), true),
            TextInputOutcome::Edited
        ));
        assert_eq!(ti.text, "hello- world ");

        // Opt+Left twice -> start of "hello"; Opt+Delete -> deletes "hello"
        ti.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::ALT), true);
        ti.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::ALT), true);
        ti.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::ALT), true);
        assert_eq!(ti.cursor, 0);
        assert!(matches!(
            ti.handle_key(KeyEvent::new(KeyCode::Delete, KeyModifiers::ALT), true),
            TextInputOutcome::Edited
        ));
        assert_eq!(ti.text, "- world ");

        // Cmd+Right -> end; Cmd+Backspace -> clears everything to start
        ti.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::SUPER), true);
        assert!(matches!(
            ti.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::SUPER), true),
            TextInputOutcome::Edited
        ));
        assert_eq!(ti.text, "");
        assert_eq!(ti.cursor, 0);

        // Readline & Cmd+Delete on multibyte UTF-8
        ti.insert_str("αβ γδ");
        ti.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL), true);
        assert_eq!(ti.cursor, 0);
        ti.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL), true);
        assert_eq!(&ti.text[..ti.cursor], "α");
        ti.handle_key(KeyEvent::new(KeyCode::Delete, KeyModifiers::SUPER), true);
        assert_eq!(ti.text, "α");

        // visible_window horizontal scrolling keeps cursor visible inside max_cols [0..5)
        let mut wide = TextInput::new("abcdefghij");
        assert_eq!(wide.visible_window(5), ("ghij".to_string(), 4));
        wide.move_home();
        wide.move_right();
        assert_eq!(wide.visible_window(5), ("abcde".to_string(), 1));
    }

    #[test]
    fn command_palette_finds_keyboard_shortcuts_by_nickname() {
        let by_nickname = filter_palette_entries("keyboard shortcuts");
        assert!(!by_nickname.is_empty());
        assert_eq!(by_nickname[0].name, "Show Key Bindings");
        assert!(matches!(
            by_nickname[0].action,
            PaletteAction::OpenOverlay(OverlayTrigger::KeyBindings)
        ));

        let by_name = filter_palette_entries("key bindings");
        assert!(!by_name.is_empty());
        assert_eq!(by_name[0].name, "Show Key Bindings");
    }

    #[test]
    fn key_bindings_catalog_reflects_custom_config_and_filters() {
        let mut cfg = Config::default();
        cfg.keys.prefix = "ctrl+a".into();
        let all = build_key_bindings(&cfg);
        assert!(all.iter().any(|k| k.shortcut.contains("Ctrl+A")));
        let filtered = filter_key_bindings(&cfg, "scrollback");
        assert!(!filtered.is_empty());
        assert!(filtered.iter().all(|k| {
            format!("{} {} {}", k.category, k.action, k.shortcut)
                .to_ascii_lowercase()
                .contains("scroll")
                || !fuzzy_match_indices(&format!("{} {}", k.category, k.action), "scrollback")
                    .is_empty()
        }));
        let plain = format_key_bindings_plain(&cfg);
        assert!(plain.contains("GENERAL & OVERLAYS"));
        assert!(plain.contains("SCROLLBACK MODE"));
    }
}
