use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config as NucleoConfig, Matcher, Utf32Str};
use termul_core::{
    now_unix_secs, Axis, Config, FavoriteId, KeyBindingList, LayoutPreset, SplitId, TabBarPosition,
    TabId, WindowId,
};
use termul_proto::{
    CharFindKind, CommandAction, ExtractedItem, GlobalSearchHit, ScrollbackSelectionKind,
    SearchHit, SearchMode, SearchPreset, TabSummary, UiSnapshot,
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
        let super_mod = key
            .modifiers
            .intersects(KeyModifiers::SUPER | KeyModifiers::META);
        let alt_mod = key.modifiers.contains(KeyModifiers::ALT);
        let ctrl_mod = key.modifiers.contains(KeyModifiers::CONTROL);
        let plain_mod = !key.modifiers.intersects(
            KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::META,
        );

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
            KeyCode::Backspace | KeyCode::Char('\x08') => {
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
            KeyCode::Char(c) if ctrl_mod && alt_mod && !super_mod => {
                match c.to_ascii_lowercase() {
                    'h' => {
                        if self.delete_word_left() {
                            TextInputOutcome::Edited
                        } else {
                            TextInputOutcome::Moved
                        }
                    }
                    _ => TextInputOutcome::Unhandled,
                }
            }
            KeyCode::Char(c) if alt_mod && !ctrl_mod && !super_mod => {
                match c.to_ascii_lowercase() {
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
                }
            }
            KeyCode::Char(c) if ctrl_mod && !alt_mod && !super_mod => {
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
                    'h' => {
                        if self.backspace() {
                            TextInputOutcome::Edited
                        } else {
                            TextInputOutcome::Moved
                        }
                    }
                    'd' if allow_bare_delete => {
                        if self.delete() {
                            TextInputOutcome::Edited
                        } else {
                            TextInputOutcome::Moved
                        }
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
    CopyCwd,
    Detach,
    Shutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneTransferMode {
    Join,
    Send,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayTrigger {
    RecentTabSwitcher,
    SshPicker,
    FavoriteManager,
    Settings,
    ArchiveDrawer,
    ScrollbackSearch,
    ScrollbackSearchRegex,
    ScrollbackSearchPreset(SearchPreset),
    VisibleScreenSearch,
    GlobalSearch,
    ScrollbackMode,
    WindowSwitcher,
    MoveTabToWindow,
    CreateWindow,
    RenameCurrentWindow,
    DeleteCurrentWindow,
    RenameCurrentTab,
    SaveCurrentFavorite,
    JoinPane,
    SendPane,
    PathPicker,
    KeyBindings,
}

pub const SETTINGS_ROW_COUNT: usize = 16;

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
    pub search_mode: SearchMode,
    pub search_error: Option<String>,
    pub search_query: TextInput,
    pub search_matches: Vec<SearchHit>,
    pub search_selected: Option<usize>,
    pub search_origin: Option<(i32, u16)>,
    pub exit_at_bottom: bool,
    pub awaiting_focus: bool,
    pub saw_nonzero_offset: bool,
    pub exit_on_bottom_damage: bool,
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
pub struct SplitSearchState {
    pub query: TextInput,
    pub mode: SearchMode,
    pub matches: Vec<SearchHit>,
    pub selected: usize,
    pub error: Option<String>,
}

impl SplitSearchState {
    pub fn new(mode: SearchMode) -> Self {
        Self {
            query: TextInput::default(),
            mode,
            matches: Vec::new(),
            selected: 0,
            error: None,
        }
    }
}

pub fn visible_search_total_matches(results: &[(SplitId, Vec<SearchHit>)]) -> usize {
    results.iter().map(|(_, hits)| hits.len()).sum()
}

pub fn resolve_visible_search_match(
    results: &[(SplitId, Vec<SearchHit>)],
    flat_idx: usize,
) -> Option<(&SplitId, usize, &SearchHit)> {
    let mut rem = flat_idx;
    for (sid, hits) in results {
        if rem < hits.len() {
            return Some((sid, rem, &hits[rem]));
        }
        rem -= hits.len();
    }
    None
}

#[derive(Debug, Clone)]
pub enum OverlayState {
    None,
    RecentTabSwitcher {
        selected: usize,
        hold_cycling: bool,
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
    VisibleScreenSearch {
        tab_id: TabId,
        query: TextInput,
        mode: SearchMode,
        results: Vec<(SplitId, Vec<SearchHit>)>,
        selected: usize,
        error: Option<String>,
        return_to_scrollback: Option<Box<ScrollbackState>>,
    },
    GlobalSearch {
        query: TextInput,
        hits: Vec<GlobalSearchHit>,
        selected: usize,
        loading: bool,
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
    MoveTabPicker {
        query: TextInput,
        selected: usize,
    },
    PanePicker {
        mode: PaneTransferMode,
        query: TextInput,
        selected: usize,
        axis: Axis,
    },
    PathPicker {
        split_id: SplitId,
        query: TextInput,
        items: Vec<ExtractedItem>,
        selected: usize,
        loading: bool,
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
    PasteConfirm {
        split_id: SplitId,
        text: String,
        scroll: usize,
    },
    DeleteWindowConfirm {
        window_id: WindowId,
        window_name: String,
    },
    SetupKeysConfirm {
        terminal: crate::setup_keys::TerminalKind,
        config_path: std::path::PathBuf,
        missing: Vec<&'static str>,
        file_exists: bool,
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
            name: "Move Tab to Window",
            description: "Move active tab to another window",
            shortcut: "Ctrl+Space m",
            action: PaletteAction::OpenOverlay(OverlayTrigger::MoveTabToWindow),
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
            name: "Toggle Sync Typing",
            description: "Broadcast keyboard input to all panes in the active tab",
            shortcut: "",
            action: PaletteAction::Command(CommandAction::ToggleSyncTyping),
        },
        PaletteEntry {
            name: "Next Layout",
            description: "Cycle split layout preset",
            shortcut: "Ctrl+Space =",
            action: PaletteAction::Command(CommandAction::NextLayout),
        },
        PaletteEntry {
            name: "Layout: Even Horizontal",
            description: "",
            shortcut: "",
            action: PaletteAction::Command(CommandAction::ApplyLayout(LayoutPreset::EvenHorizontal)),
        },
        PaletteEntry {
            name: "Layout: Even Vertical",
            description: "",
            shortcut: "",
            action: PaletteAction::Command(CommandAction::ApplyLayout(LayoutPreset::EvenVertical)),
        },
        PaletteEntry {
            name: "Layout: Main Horizontal",
            description: "",
            shortcut: "",
            action: PaletteAction::Command(CommandAction::ApplyLayout(LayoutPreset::MainHorizontal)),
        },
        PaletteEntry {
            name: "Layout: Main Vertical",
            description: "",
            shortcut: "",
            action: PaletteAction::Command(CommandAction::ApplyLayout(LayoutPreset::MainVertical)),
        },
        PaletteEntry {
            name: "Layout: Tiled",
            description: "",
            shortcut: "",
            action: PaletteAction::Command(CommandAction::ApplyLayout(LayoutPreset::Tiled)),
        },
        PaletteEntry {
            name: "Join Pane from Tab",
            description: "Move another tab's pane into current tab",
            shortcut: "Ctrl+Space @",
            action: PaletteAction::OpenOverlay(OverlayTrigger::JoinPane),
        },
        PaletteEntry {
            name: "Send Pane to Tab",
            description: "Move focused pane into another tab",
            shortcut: "Ctrl+Space >",
            action: PaletteAction::OpenOverlay(OverlayTrigger::SendPane),
        },
        PaletteEntry {
            name: "Break Pane to New Tab",
            description: "Split focused pane out into its own tab",
            shortcut: "Ctrl+Space !",
            action: PaletteAction::Command(CommandAction::BreakPane),
        },
        PaletteEntry {
            name: "Focus Last Split",
            description: "",
            shortcut: "Ctrl+Space ;",
            action: PaletteAction::Command(CommandAction::FocusLastSplit),
        },
        PaletteEntry {
            name: "Pick File Path / URL (PathPicker)",
            description: "fpp extract paths and URLs from pane",
            shortcut: "Ctrl+Space f",
            action: PaletteAction::OpenOverlay(OverlayTrigger::PathPicker),
        },
        PaletteEntry {
            name: "Copy Current Directory (CWD)",
            description: "",
            shortcut: "Ctrl+Space Y",
            action: PaletteAction::CopyCwd,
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
            name: "Recent Tab Switcher",
            description: "Switch between open tabs in most-recently-used order",
            shortcut: "Cmd+P / Ctrl+Tab / Ctrl+Space p",
            action: PaletteAction::OpenOverlay(OverlayTrigger::RecentTabSwitcher),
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
            name: "Search Visible Splits (On Screen)",
            description: "Search visible text across all splits without scrollback",
            shortcut: "Cmd+F Cmd+F",
            action: PaletteAction::OpenOverlay(OverlayTrigger::VisibleScreenSearch),
        },
        PaletteEntry {
            name: "Global Search (All Tabs)",
            description: "Search visible screen text across open tabs",
            shortcut: "Shift+Cmd+F",
            action: PaletteAction::OpenOverlay(OverlayTrigger::GlobalSearch),
        },
        PaletteEntry {
            name: "Search Scrollback (Regex)",
            description: "copycat regex search",
            shortcut: "Ctrl+R in search",
            action: PaletteAction::OpenOverlay(OverlayTrigger::ScrollbackSearchRegex),
        },
        PaletteEntry {
            name: "Search Scrollback: URLs",
            description: "copycat URL search",
            shortcut: "",
            action: PaletteAction::OpenOverlay(OverlayTrigger::ScrollbackSearchPreset(
                SearchPreset::Url,
            )),
        },
        PaletteEntry {
            name: "Search Scrollback: File Paths",
            description: "copycat path search",
            shortcut: "",
            action: PaletteAction::OpenOverlay(OverlayTrigger::ScrollbackSearchPreset(
                SearchPreset::FilePath,
            )),
        },
        PaletteEntry {
            name: "Search Scrollback: Git Hashes",
            description: "copycat SHA search",
            shortcut: "",
            action: PaletteAction::OpenOverlay(OverlayTrigger::ScrollbackSearchPreset(
                SearchPreset::GitHash,
            )),
        },
        PaletteEntry {
            name: "Search Scrollback: IP Addresses",
            description: "copycat IPv4 search",
            shortcut: "",
            action: PaletteAction::OpenOverlay(OverlayTrigger::ScrollbackSearchPreset(
                SearchPreset::IpAddress,
            )),
        },
        PaletteEntry {
            name: "Search Scrollback: Numbers",
            description: "copycat digit search",
            shortcut: "",
            action: PaletteAction::OpenOverlay(OverlayTrigger::ScrollbackSearchPreset(
                SearchPreset::Digit,
            )),
        },
        PaletteEntry {
            name: "Enter Scrollback Mode",
            description: "",
            shortcut: "Ctrl+Space [ / PgUp",
            action: PaletteAction::OpenOverlay(OverlayTrigger::ScrollbackMode),
        },
        PaletteEntry {
            name: "Switch / Create Window",
            description: "Switch windows or opened tabs",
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

/// Returns open tabs in Most Recently Used order (current active tab at index 0,
/// then previous tabs, appending any remaining open tabs not listed in `snapshot.recent_tabs`).
pub fn recent_tab_list(snapshot: &UiSnapshot) -> Vec<&termul_proto::TabSummary> {
    let mut out: Vec<&termul_proto::TabSummary> = Vec::with_capacity(snapshot.tabs.len());
    for tid in &snapshot.recent_tabs {
        if let Some(tab) = snapshot.tabs.iter().find(|t| &t.id == tid) {
            if !out.iter().any(|t| t.id == tab.id) {
                out.push(tab);
            }
        }
    }
    if out.len() < snapshot.tabs.len() {
        if let Some(active) = snapshot
            .tabs
            .iter()
            .find(|t| t.id == snapshot.active_tab)
        {
            if !out.iter().any(|t| t.id == active.id) {
                out.push(active);
            }
        }
        for tab in &snapshot.tabs {
            if !out.iter().any(|t| t.id == tab.id) {
                out.push(tab);
            }
        }
    }
    out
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

pub fn filter_pane_picker_tabs<'a>(snapshot: &'a UiSnapshot, query: &str) -> Vec<&'a TabSummary> {
    let trimmed = query.trim();
    let candidates: Vec<&'a TabSummary> = snapshot
        .tabs
        .iter()
        .filter(|t| t.id != snapshot.active_tab)
        .collect();
    if trimmed.is_empty() {
        return candidates;
    }
    let mut matcher = Matcher::new(NucleoConfig::DEFAULT);
    let pat = Pattern::parse(trimmed, CaseMatching::Ignore, Normalization::Smart);
    let mut buf = Vec::new();
    let mut scored: Vec<(u32, &'a TabSummary)> = candidates
        .into_iter()
        .filter_map(|tab| {
            buf.clear();
            pat.score(Utf32Str::new(&tab.title, &mut buf), &mut matcher)
                .map(|s| (s, tab))
        })
        .collect();
    scored.sort_by_key(|a| std::cmp::Reverse(a.0));
    scored.into_iter().map(|(_, t)| t).collect()
}

pub fn paste_contains_newline(text: &str) -> bool {
    text.contains('\n') || text.contains('\r')
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PastePreview {
    pub newline_count: usize,
    pub char_count: usize,
    pub preview_lines: Vec<(usize, String, bool)>,
    pub extra_lines: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasteWindowPreview {
    pub newline_count: usize,
    pub char_count: usize,
    pub total_lines: usize,
    pub scroll: usize,
    pub lines: Vec<(usize, String, bool)>,
}

/// Counts total display lines in `text` (matching `summarize_paste_for_confirm` semantics)
/// without allocating line buffers.
pub fn paste_confirm_line_count(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut line_start = 0usize;
    let mut lines = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\r' => {
                lines += 1;
                if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    i += 2;
                } else {
                    i += 1;
                }
                line_start = i;
            }
            b'\n' => {
                lines += 1;
                i += 1;
                line_start = i;
            }
            _ => i += 1,
        }
    }
    if line_start < bytes.len() {
        lines += 1;
    }
    lines
}

/// Returns a clamped, zero-waste windowed slice of lines from `text` for the paste confirmation
/// modal: scans line boundaries in one pass and only sanitizes lines inside `[scroll .. scroll + visible_rows]`.
pub fn summarize_paste_window(text: &str, scroll: usize, visible_rows: usize) -> PasteWindowPreview {
    let bytes = text.as_bytes();
    let mut total_lines = 0usize;
    let mut newline_count = 0usize;
    let mut line_start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\r' => {
                total_lines += 1;
                newline_count += 1;
                if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    i += 2;
                } else {
                    i += 1;
                }
                line_start = i;
            }
            b'\n' => {
                total_lines += 1;
                newline_count += 1;
                i += 1;
                line_start = i;
            }
            _ => i += 1,
        }
    }
    if line_start < bytes.len() {
        total_lines += 1;
    }

    let vis = visible_rows.max(1);
    let max_scroll = total_lines.saturating_sub(vis);
    let clamped_scroll = scroll.min(max_scroll);
    let end_line = clamped_scroll.saturating_add(vis);

    let mut lines = Vec::with_capacity(vis.min(total_lines));
    let mut idx = 0usize;
    line_start = 0usize;
    i = 0usize;
    while i < bytes.len() && idx < end_line {
        match bytes[i] {
            b'\r' => {
                if idx >= clamped_scroll {
                    lines.push((idx + 1, sanitize_paste_line(&text[line_start..i]), true));
                }
                idx += 1;
                if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    i += 2;
                } else {
                    i += 1;
                }
                line_start = i;
            }
            b'\n' => {
                if idx >= clamped_scroll {
                    lines.push((idx + 1, sanitize_paste_line(&text[line_start..i]), true));
                }
                idx += 1;
                i += 1;
                line_start = i;
            }
            _ => i += 1,
        }
    }
    if idx < end_line && idx >= clamped_scroll && line_start < bytes.len() {
        lines.push((idx + 1, sanitize_paste_line(&text[line_start..]), false));
    }

    PasteWindowPreview {
        newline_count,
        char_count: text.chars().count(),
        total_lines,
        scroll: clamped_scroll,
        lines,
    }
}

fn sanitize_paste_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    for ch in line.chars() {
        if ch == '\t' {
            out.push_str("  ");
        } else if ch.is_control() {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

pub fn summarize_paste_for_confirm(text: &str, max_lines: usize) -> PastePreview {
    let mut lines: Vec<(String, bool)> = Vec::new();
    let mut newline_count = 0usize;
    let mut line_start = 0usize;
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\r' => {
                lines.push((sanitize_paste_line(&text[line_start..i]), true));
                newline_count += 1;
                if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    i += 2;
                } else {
                    i += 1;
                }
                line_start = i;
            }
            b'\n' => {
                lines.push((sanitize_paste_line(&text[line_start..i]), true));
                newline_count += 1;
                i += 1;
                line_start = i;
            }
            _ => i += 1,
        }
    }
    if line_start < bytes.len() {
        lines.push((sanitize_paste_line(&text[line_start..]), false));
    }

    let total_lines = lines.len();
    let extra_lines = total_lines.saturating_sub(max_lines);
    let preview_lines = lines
        .into_iter()
        .take(max_lines)
        .enumerate()
        .map(|(idx, (line_str, has_nl))| (idx + 1, line_str, has_nl))
        .collect();

    PastePreview {
        newline_count,
        char_count: text.chars().count(),
        preview_lines,
        extra_lines,
    }
}

#[derive(Debug, Clone, Copy)]
pub enum WindowSwitcherEntry<'a> {
    Window(&'a termul_proto::WindowSummary),
    Tab {
        window: &'a termul_proto::WindowSummary,
        tab: &'a TabSummary,
        tab_index: usize,
        is_last_in_window: bool,
    },
}

pub fn filter_window_switcher<'a>(
    snapshot: &'a UiSnapshot,
    query: &str,
) -> Vec<WindowSwitcherEntry<'a>> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        let mut out = Vec::new();
        for w in &snapshot.windows {
            out.push(WindowSwitcherEntry::Window(w));
            let len = w.tabs.len();
            for (idx, tab) in w.tabs.iter().enumerate() {
                out.push(WindowSwitcherEntry::Tab {
                    window: w,
                    tab,
                    tab_index: idx + 1,
                    is_last_in_window: idx + 1 == len,
                });
            }
        }
        return out;
    }

    let mut matcher = Matcher::new(NucleoConfig::DEFAULT);
    let pat = Pattern::parse(trimmed, CaseMatching::Ignore, Normalization::Smart);
    let mut buf = Vec::new();
    let mut scored: Vec<(u32, WindowSwitcherEntry<'a>)> = Vec::new();

    for w in &snapshot.windows {
        buf.clear();
        if let Some(mut score) = pat.score(Utf32Str::new(&w.name, &mut buf), &mut matcher) {
            if w.name.eq_ignore_ascii_case(trimmed) {
                score = score.saturating_add(64);
            }
            scored.push((score, WindowSwitcherEntry::Window(w)));
        }

        let len = w.tabs.len();
        for (idx, tab) in w.tabs.iter().enumerate() {
            buf.clear();
            let direct_score = pat.score(Utf32Str::new(&tab.title, &mut buf), &mut matcher);
            buf.clear();
            let combined = format!("{} {}", w.name, tab.title);
            let combined_score = pat.score(Utf32Str::new(&combined, &mut buf), &mut matcher);
            if direct_score.is_some() || combined_score.is_some() {
                let score = direct_score
                    .map(|s| s.saturating_add(32))
                    .unwrap_or(0)
                    .max(combined_score.unwrap_or(0));
                scored.push((
                    score,
                    WindowSwitcherEntry::Tab {
                        window: w,
                        tab,
                        tab_index: idx + 1,
                        is_last_in_window: idx + 1 == len,
                    },
                ));
            }
        }
    }

    scored.sort_by_key(|a| std::cmp::Reverse(a.0));
    scored.into_iter().map(|(_, entry)| entry).collect()
}

pub fn initial_window_switcher_index(snapshot: &UiSnapshot) -> usize {
    let entries = filter_window_switcher(snapshot, "");
    if let Some(idx) = entries.iter().position(|entry| {
        matches!(
            entry,
            WindowSwitcherEntry::Tab { window, tab, .. }
                if window.is_current && (tab.is_active || tab.id == snapshot.active_tab)
        )
    }) {
        return idx;
    }
    entries
        .iter()
        .position(|entry| matches!(entry, WindowSwitcherEntry::Window(w) if w.is_current))
        .unwrap_or(0)
}

pub fn filter_move_tab_windows<'a>(
    snapshot: &'a UiSnapshot,
    query: &str,
) -> Vec<&'a termul_proto::WindowSummary> {
    let q_lower = query.trim().to_lowercase();
    snapshot
        .windows
        .iter()
        .filter(|w| !w.is_current && (q_lower.is_empty() || w.name.to_lowercase().contains(&q_lower)))
        .collect()
}

pub fn filter_extracted_items<'a>(
    items: &'a [ExtractedItem],
    query: &str,
) -> Vec<&'a ExtractedItem> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return items.iter().collect();
    }
    let mut matcher = Matcher::new(NucleoConfig::DEFAULT);
    let pat = Pattern::parse(trimmed, CaseMatching::Ignore, Normalization::Smart);
    let mut buf = Vec::new();
    let mut scored: Vec<(u32, &'a ExtractedItem)> = items
        .iter()
        .filter_map(|item| {
            buf.clear();
            let hay = format!("{} {} {}", item.display, item.target, item.context);
            pat.score(Utf32Str::new(&hay, &mut buf), &mut matcher)
                .map(|s| (s, item))
        })
        .collect();
    scored.sort_by_key(|a| std::cmp::Reverse(a.0));
    scored.into_iter().map(|(_, i)| i).collect()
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

fn fmt_optional_combo(prefix: &str, direct: &KeyBindingList, fallback: Option<String>) -> String {
    let direct_disp = if direct.is_empty() {
        None
    } else {
        Some(format_key_list_display(direct))
    };
    match (direct_disp, fallback) {
        (Some(d), Some(f)) => format!("{d}  /  {f}"),
        (Some(d), None) => d,
        (None, Some(f)) => f,
        (None, None) => format!("{prefix} ..."),
    }
}

pub fn format_key_list_display(list: &KeyBindingList) -> String {
    list.as_slice()
        .iter()
        .map(|s| format_key_display(s))
        .collect::<Vec<_>>()
        .join("  /  ")
}

fn format_chord_token(spec: &str) -> String {
    let trimmed = spec.trim();
    if trimmed.len() == 1 {
        return trimmed.to_string();
    }
    format_key_display(trimmed)
}

pub fn format_prefix_chords_display(prefix: &str, list: &KeyBindingList) -> String {
    if list.is_empty() {
        return "(unbound)".to_string();
    }
    list.as_slice()
        .iter()
        .map(|s| format!("{prefix} {}", format_chord_token(s)))
        .collect::<Vec<_>>()
        .join("  /  ")
}

fn join_shortcuts(parts: Vec<String>) -> String {
    let non_empty: Vec<String> = parts
        .into_iter()
        .filter(|s| !s.is_empty() && s != "(unbound)")
        .collect();
    if non_empty.is_empty() {
        "(unbound)".to_string()
    } else {
        non_empty.join("  /  ")
    }
}

pub fn build_key_bindings(config: &Config) -> Vec<KeyBindingItem> {
    let p = format_key_list_display(&config.keys.prefix);
    let p_primary = format_key_display(config.keys.prefix.primary());
    let qs = format_key_list_display(&config.keys.quick_switcher);
    let cp = format_key_list_display(&config.keys.command_palette);
    let sr = format_key_list_display(&config.keys.search);
    let gsr = format_key_list_display(&config.keys.global_search);
    let nt = format_key_list_display(&config.keys.new_tab);
    let chords = &config.keys.prefix_chords;

    let item = |category: &'static str, action: &str, shortcut: String| KeyBindingItem {
        category,
        action: action.to_string(),
        shortcut,
    };

    let mut out = vec![
        item(
            "GENERAL & OVERLAYS",
            "Command Prefix",
            format!("{p} (press twice to send)"),
        ),
        item(
            "GENERAL & OVERLAYS",
            "Command Palette",
            join_shortcuts(vec![cp, format_prefix_chords_display(&p_primary, &chords.command_palette)]),
        ),
        item(
            "GENERAL & OVERLAYS",
            "Recent Tab Switcher (hold modifier to cycle)",
            join_shortcuts(vec![qs, format_prefix_chords_display(&p_primary, &chords.quick_switcher)]),
        ),
        item(
            "GENERAL & OVERLAYS",
            "Show Key Bindings (Keyboard Shortcuts)",
            format_prefix_chords_display(&p_primary, &chords.key_bindings),
        ),
        item(
            "GENERAL & OVERLAYS",
            "Search Scrollback",
            join_shortcuts(vec![sr.clone(), format_prefix_chords_display(&p_primary, &chords.search)]),
        ),
        item(
            "GENERAL & OVERLAYS",
            "Search Visible Splits (On Screen)",
            format!("{sr} {sr}"),
        ),
        item(
            "GENERAL & OVERLAYS",
            "Global Search (All Open Tabs)",
            join_shortcuts(vec![gsr]),
        ),
        item(
            "GENERAL & OVERLAYS",
            "Pick File Path / URL (PathPicker)",
            format_prefix_chords_display(&p_primary, &chords.path_picker),
        ),
        item(
            "GENERAL & OVERLAYS",
            "Copy Current Directory (CWD)",
            format_prefix_chords_display(&p_primary, &chords.copy_cwd),
        ),
        item(
            "GENERAL & OVERLAYS",
            "Open Settings",
            fmt_optional_combo(&p_primary, &config.keys.settings, None),
        ),
        item(
            "GENERAL & OVERLAYS",
            "Detach Client",
            format_prefix_chords_display(&p_primary, &chords.detach),
        ),
        item(
            "TABS",
            "New Tab",
            join_shortcuts(vec![nt, format_prefix_chords_display(&p_primary, &chords.new_tab)]),
        ),
        item(
            "TABS",
            "Previous Tab",
            fmt_optional_combo(
                &p_primary,
                &config.keys.prev_tab,
                Some(format_prefix_chords_display(&p_primary, &chords.prev_tab)),
            ),
        ),
        item(
            "TABS",
            "Next Tab",
            fmt_optional_combo(
                &p_primary,
                &config.keys.next_tab,
                Some(format_prefix_chords_display(&p_primary, &chords.next_tab)),
            ),
        ),
        item(
            "TABS",
            "Last Used Tab",
            format_prefix_chords_display(&p_primary, &chords.last_tab),
        ),
        item(
            "TABS",
            "Focus Tab 1-9 / Last Tab",
            format!("{p_primary} 1-9  /  {}", format_prefix_chords_display(&p_primary, &chords.focus_last_tab_index)),
        ),
        item(
            "TABS",
            "Rename Active Tab",
            format_prefix_chords_display(&p_primary, &chords.rename_tab),
        ),
        item(
            "TABS",
            "Move Tab to Window",
            format_prefix_chords_display(&p_primary, &chords.move_tab_to_window),
        ),
        item(
            "TABS",
            "Pin / Unpin Tab",
            format_prefix_chords_display(&p_primary, &chords.toggle_pin),
        ),
        item(
            "TABS",
            "Save Tab as Favorite",
            format_prefix_chords_display(&p_primary, &chords.save_favorite),
        ),
        item(
            "TABS",
            "Archive Active Tab",
            format_prefix_chords_display(&p_primary, &chords.archive_tab),
        ),
        item(
            "TABS",
            "Open Archive Drawer",
            format_prefix_chords_display(&p_primary, &chords.archive_drawer),
        ),
        item(
            "TABS",
            "Close Split / Tab",
            format_prefix_chords_display(&p_primary, &chords.close_split_or_tab),
        ),
        item(
            "SPLITS",
            "Split Right (Horizontal)",
            format_prefix_chords_display(&p_primary, &chords.split_horizontal),
        ),
        item(
            "SPLITS",
            "Split Down (Vertical)",
            format_prefix_chords_display(&p_primary, &chords.split_vertical),
        ),
        item(
            "SPLITS",
            "Focus Split (Left/Down/Up/Right)",
            format!(
                "{} / {} / {} / {}",
                format_prefix_chords_display(&p_primary, &chords.focus_left),
                format_prefix_chords_display(&p_primary, &chords.focus_down),
                format_prefix_chords_display(&p_primary, &chords.focus_up),
                format_prefix_chords_display(&p_primary, &chords.focus_right),
            ),
        ),
        item(
            "SPLITS",
            "Focus Last Split",
            format_prefix_chords_display(&p_primary, &chords.focus_last_split),
        ),
        item(
            "SPLITS",
            "Resize Split (repeatable)",
            format!(
                "{} / {} / {} / {}",
                format_prefix_chords_display(&p_primary, &chords.resize_left),
                format_prefix_chords_display(&p_primary, &chords.resize_down),
                format_prefix_chords_display(&p_primary, &chords.resize_up),
                format_prefix_chords_display(&p_primary, &chords.resize_right),
            ),
        ),
        item(
            "SPLITS",
            "Cycle Split Layout (repeatable)",
            format_prefix_chords_display(&p_primary, &chords.next_layout),
        ),
        item(
            "SPLITS",
            "Join Pane from Tab / Send Pane to Tab / Break Pane",
            format!(
                "{}  /  {}  /  {}",
                format_prefix_chords_display(&p_primary, &chords.join_pane),
                format_prefix_chords_display(&p_primary, &chords.send_pane),
                format_prefix_chords_display(&p_primary, &chords.break_pane),
            ),
        ),
        item(
            "SPLITS",
            "Zoom / Unzoom Active Split",
            format_prefix_chords_display(&p_primary, &chords.toggle_zoom),
        ),
        item(
            "WINDOWS",
            "Window & Tab Switcher",
            format_prefix_chords_display(&p_primary, &chords.window_switcher),
        ),
        item(
            "WINDOWS",
            "Previous Window",
            fmt_optional_combo(
                &p_primary,
                &config.keys.prev_window,
                Some(format_prefix_chords_display(&p_primary, &chords.prev_window)),
            ),
        ),
        item(
            "WINDOWS",
            "Next Window",
            fmt_optional_combo(
                &p_primary,
                &config.keys.next_window,
                Some(format_prefix_chords_display(&p_primary, &chords.next_window)),
            ),
        ),
        item(
            "WINDOWS",
            "Last Used Window",
            fmt_optional_combo(&p_primary, &config.keys.last_window, None),
        ),
        item(
            "WINDOWS",
            "Create / Rename / Delete Window",
            format!(
                "{}  /  {}  /  {}",
                format_prefix_chords_display(&p_primary, &chords.create_window),
                format_prefix_chords_display(&p_primary, &chords.rename_window),
                format_prefix_chords_display(&p_primary, &chords.delete_window),
            ),
        ),
        item(
            "SCROLLBACK MODE",
            "Enter Scrollback Mode / Enter & Page Up",
            join_shortcuts(vec![
                format_prefix_chords_display(&p_primary, &chords.scrollback_mode),
                format_prefix_chords_display(&p_primary, &chords.scrollback_page_up),
            ]),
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
            "Toggle Regex / Cycle Preset / Copy Match",
            "Ctrl+R (regex)  /  Ctrl+G or Tab (preset)  /  Ctrl+Y (copy)".into(),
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
    ];
    if config.vim_navigator {
        out.push(item(
            "SPLITS",
            "Vim Navigator (Focus Split / Last Split)",
            "Ctrl+h/j/k/l  /  Ctrl+\\ (passes through to Vim)".into(),
        ));
    }
    out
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
    fn recent_tab_list_orders_by_mru_and_falls_back_to_active_then_tabs() {
        let make_tab = |id: &str, title: &str, active: bool| TabSummary {
            id: TabId::from(id),
            title: title.into(),
            pinned: false,
            is_favorite: false,
            split_count: 1,
            is_active: active,
            preview: None,
        };
        let mut snap = UiSnapshot {
            window_id: WindowId::from("w1"),
            window_name: "main".into(),
            windows: vec![],
            active_tab: TabId::from("t2"),
            tabs: vec![
                make_tab("t1", "api-server", false),
                make_tab("t2", "web", true),
                make_tab("t3", "logs", false),
            ],
            focused_split: SplitId::from("s1"),
            zoomed: false,
            sync_typing: false,
            splits: vec![],
            borders: vec![],
            focused_ssh: None,
            archive_count: 1,
            archived_tabs: vec![ArchivedTabSummary {
                id: TabId::from("t4"),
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
            recent_tabs: vec![TabId::from("t2"), TabId::from("t3"), TabId::from("t1")],
        };

        let ordered: Vec<&str> = recent_tab_list(&snap).into_iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ordered, vec!["t2", "t3", "t1"]);

        // Empty `recent_tabs` falls back to active tab first, then remaining open tabs.
        snap.recent_tabs.clear();
        let fallback: Vec<&str> = recent_tab_list(&snap).into_iter().map(|t| t.id.as_str()).collect();
        assert_eq!(fallback, vec!["t2", "t1", "t3"]);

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
    fn text_input_supports_meta_bs_control_alt_h_ctrl_d_and_shifted_editing_keys() {
        // META behaves like SUPER/Cmd for Backspace, Delete, Left, Right
        let mut ti = TextInput::new("one two three");
        assert_eq!(
            ti.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::META), true),
            TextInputOutcome::Moved
        );
        assert_eq!(ti.cursor, 0);
        assert_eq!(
            ti.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::META), true),
            TextInputOutcome::Moved
        );
        assert_eq!(ti.cursor, ti.text.len());
        assert_eq!(
            ti.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::META), true),
            TextInputOutcome::Edited
        );
        assert_eq!(ti.text, "");

        let mut ti_del = TextInput::new("alpha beta");
        ti_del.move_home();
        assert_eq!(
            ti_del.handle_key(KeyEvent::new(KeyCode::Delete, KeyModifiers::META), true),
            TextInputOutcome::Edited
        );
        assert_eq!(ti_del.text, "");

        // CSI u BS ('\x08') with NONE, ALT, and SUPER
        let mut ti_bs = TextInput::new("aaa bbb ccc");
        assert_eq!(
            ti_bs.handle_key(KeyEvent::new(KeyCode::Char('\x08'), KeyModifiers::NONE), true),
            TextInputOutcome::Edited
        );
        assert_eq!(ti_bs.text, "aaa bbb cc");
        assert_eq!(
            ti_bs.handle_key(KeyEvent::new(KeyCode::Char('\x08'), KeyModifiers::ALT), true),
            TextInputOutcome::Edited
        );
        assert_eq!(ti_bs.text, "aaa bbb ");
        assert_eq!(
            ti_bs.handle_key(KeyEvent::new(KeyCode::Char('\x08'), KeyModifiers::SUPER), true),
            TextInputOutcome::Edited
        );
        assert_eq!(ti_bs.text, "");

        // Legacy ESC+\x08 -> (Char('h'), CONTROL|ALT) deletes word left; Ctrl+H deletes char left
        let mut ti_h = TextInput::new("foo bar");
        assert_eq!(
            ti_h.handle_key(
                KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL | KeyModifiers::ALT),
                true
            ),
            TextInputOutcome::Edited
        );
        assert_eq!(ti_h.text, "foo ");
        assert_eq!(
            ti_h.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL), true),
            TextInputOutcome::Edited
        );
        assert_eq!(ti_h.text, "foo");

        // Ctrl+D respects allow_bare_delete
        let mut ti_d = TextInput::new("xyz");
        ti_d.move_home();
        assert_eq!(
            ti_d.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL), false),
            TextInputOutcome::Unhandled
        );
        assert_eq!(ti_d.text, "xyz");
        assert_eq!(
            ti_d.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL), true),
            TextInputOutcome::Edited
        );
        assert_eq!(ti_d.text, "yz");

        // Shifted Ctrl+W, Ctrl+U, Alt+D (e.g. CapsLock active)
        let mut ti_sh = TextInput::new("one two three four");
        assert_eq!(
            ti_sh.handle_key(
                KeyEvent::new(KeyCode::Char('W'), KeyModifiers::CONTROL | KeyModifiers::SHIFT),
                true
            ),
            TextInputOutcome::Edited
        );
        assert_eq!(ti_sh.text, "one two three ");
        assert_eq!(
            ti_sh.handle_key(
                KeyEvent::new(KeyCode::Char('U'), KeyModifiers::CONTROL | KeyModifiers::SHIFT),
                true
            ),
            TextInputOutcome::Edited
        );
        assert_eq!(ti_sh.text, "");

        let mut ti_altd = TextInput::new("hello world");
        ti_altd.move_home();
        assert_eq!(
            ti_altd.handle_key(
                KeyEvent::new(KeyCode::Char('D'), KeyModifiers::ALT | KeyModifiers::SHIFT),
                true
            ),
            TextInputOutcome::Edited
        );
        assert_eq!(ti_altd.text, " world");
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

    #[test]
    fn paste_confirm_detection_and_preview_summary() {
        assert!(!paste_contains_newline("echo hello"));
        assert!(paste_contains_newline("echo hello\n"));
        assert!(paste_contains_newline("echo hello\r"));
        assert!(paste_contains_newline("echo hello\r\n"));

        let single_nl = summarize_paste_for_confirm("rm -rf /\n", 5);
        assert_eq!(single_nl.newline_count, 1);
        assert_eq!(single_nl.extra_lines, 0);
        assert_eq!(
            single_nl.preview_lines,
            vec![(1, "rm -rf /".to_string(), true)]
        );

        let mixed = summarize_paste_for_confirm("first\r\nsecond\rthird\n\x1b[31mred\tline", 3);
        assert_eq!(mixed.newline_count, 3);
        assert_eq!(mixed.extra_lines, 1);
        assert_eq!(
            mixed.preview_lines,
            vec![
                (1, "first".to_string(), true),
                (2, "second".to_string(), true),
                (3, "third".to_string(), true),
            ]
        );

        let sanitized = summarize_paste_for_confirm("a\x1b[2J\t\x07b\n", 5);
        assert_eq!(
            sanitized.preview_lines,
            vec![(1, "a [2J   b".to_string(), true)]
        );
    }

    #[test]
    fn window_switcher_lists_windows_and_tabs_and_fuzzy_filters() {
        use termul_proto::WindowSummary;
        let make_tab = |id: &str, title: &str, active: bool| TabSummary {
            id: TabId::from(id),
            title: title.into(),
            pinned: false,
            is_favorite: false,
            split_count: 1,
            is_active: active,
            preview: None,
        };
        let snap = UiSnapshot {
            window_id: WindowId::from("w1"),
            window_name: "main".into(),
            windows: vec![
                WindowSummary {
                    id: WindowId::from("w1"),
                    name: "main".into(),
                    tab_count: 2,
                    is_current: true,
                    tabs: vec![
                        make_tab("t1", "shell", false),
                        make_tab("t2", "api-server", true),
                    ],
                },
                WindowSummary {
                    id: WindowId::from("w2"),
                    name: "work".into(),
                    tab_count: 1,
                    is_current: false,
                    tabs: vec![make_tab("t3", "worker-logs", true)],
                },
            ],
            active_tab: TabId::from("t2"),
            tabs: vec![],
            focused_split: SplitId::from("s1"),
            zoomed: false,
            sync_typing: false,
            splits: vec![],
            borders: vec![],
            focused_ssh: None,
            archive_count: 0,
            archived_tabs: vec![],
            favorites: vec![],
            ssh_hosts: vec![],
            recent_tabs: vec![],
        };

        let all = filter_window_switcher(&snap, "");
        assert_eq!(all.len(), 5);
        assert!(matches!(all[0], WindowSwitcherEntry::Window(w) if w.name == "main"));
        assert!(matches!(all[1], WindowSwitcherEntry::Tab { tab, tab_index: 1, is_last_in_window: false, .. } if tab.id.as_str() == "t1"));
        assert!(matches!(all[2], WindowSwitcherEntry::Tab { tab, tab_index: 2, is_last_in_window: true, .. } if tab.id.as_str() == "t2"));
        assert!(matches!(all[3], WindowSwitcherEntry::Window(w) if w.name == "work"));
        assert!(matches!(all[4], WindowSwitcherEntry::Tab { tab, tab_index: 1, is_last_in_window: true, .. } if tab.id.as_str() == "t3"));
        assert_eq!(initial_window_switcher_index(&snap), 2);

        let logs_hits = filter_window_switcher(&snap, "worker");
        assert!(!logs_hits.is_empty());
        assert!(matches!(
            logs_hits[0],
            WindowSwitcherEntry::Tab { tab, window, .. } if tab.id.as_str() == "t3" && window.name == "work"
        ));

        let win_hits = filter_window_switcher(&snap, "work");
        assert!(win_hits
            .iter()
            .any(|e| matches!(e, WindowSwitcherEntry::Window(w) if w.name == "work")));
    }

    #[test]
    fn summarize_paste_window_slices_and_clamps_and_palette_has_new_entries() {
        let text: String = (1..=12).map(|i| format!("line-{i:02}\n")).collect();
        assert_eq!(paste_confirm_line_count(&text), 12);

        let w0 = summarize_paste_window(&text, 0, 4);
        assert_eq!(w0.total_lines, 12);
        assert_eq!(w0.newline_count, 12);
        assert_eq!(w0.scroll, 0);
        assert_eq!(w0.lines.len(), 4);
        assert_eq!(w0.lines[0].0, 1);
        assert_eq!(w0.lines[0].1, "line-01");
        assert_eq!(w0.lines[3].0, 4);

        let w_mid = summarize_paste_window(&text, 5, 4);
        assert_eq!(w_mid.scroll, 5);
        assert_eq!(w_mid.lines[0].0, 6);
        assert_eq!(w_mid.lines[3].0, 9);

        // Overshoot clamps cleanly to total_lines - visible_rows
        let w_end = summarize_paste_window(&text, 999, 4);
        assert_eq!(w_end.scroll, 8);
        assert_eq!(w_end.lines[0].0, 9);
        assert_eq!(w_end.lines[3].0, 12);

        // Palette exposes both Global Search and Toggle Sync Typing
        let entries = all_palette_entries();
        assert!(entries
            .iter()
            .any(|e| matches!(e.action, PaletteAction::OpenOverlay(OverlayTrigger::GlobalSearch))));
        assert!(entries
            .iter()
            .any(|e| matches!(e.action, PaletteAction::Command(CommandAction::ToggleSyncTyping))));
    }
}
