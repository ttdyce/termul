use crate::overlays::{
    filter_archived_tabs, filter_extracted_items, filter_favorites, filter_key_bindings,
    filter_move_tab_windows, filter_palette_entries, filter_pane_picker_tabs,
    filter_ssh_hosts, filter_window_switcher, initial_window_switcher_index,
    paste_confirm_line_count, paste_contains_newline, recent_tab_list,
    resolve_visible_search_match, visible_search_total_matches, OverlayState, OverlayTrigger,
    PaletteAction, PaneTransferMode, PromptKind, ScrollbackSearchDir, ScrollbackState,
    SplitSearchState, TextInput, TextInputOutcome, WindowSwitcherEntry, SETTINGS_ROW_COUNT,
};
use crate::renderer::{HitRegions, SelectionOverlay, SplitGrid, TabDragOverlay};
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, ModifierKeyCode, MouseButton, MouseEvent,
    MouseEventKind,
};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use termul_core::{
    is_vim_process, Axis, BorderSegment, Config, Direction, KeyBindingList, NerdFontsMode,
    PrefixChordsConfig, Rect, SplitId, TabBarPosition, TabId, Theme, WindowId,
};
use termul_proto::{
    CharFindKind, ClientMsg, CommandAction, ExtractedItem, ExtractedItemKind, GlobalSearchHit,
    MouseMode, ScrollbackAction, ScrollbackMotion, ScrollbackSelectionKind, SearchHit, SearchMode,
    UiSnapshot, FLAG_WIDE_CHAR_SPACER,
};

const MULTI_CLICK_WINDOW: Duration = Duration::from_millis(450);
const EDGE_SCROLL_EDGE_ROW_DELAY: Duration = Duration::from_millis(120);
const EDGE_SCROLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionMode {
    Char,
    Word,
    Line,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EdgeScrollState {
    pub delta: i32,
    pub next_tick: Instant,
}

#[derive(Debug, Clone)]
pub struct TextSelection {
    pub split_id: SplitId,
    pub rect: Rect,
    pub mode: SelectionMode,
    pub anchor_start: (u16, i32),
    pub anchor_end: (u16, i32),
    pub start: (u16, i32),
    pub end: (u16, i32),
    pub active_drag: bool,
    pub last_local_col: u16,
    pub last_local_row: u16,
    pub left_top_row: bool,
    pub left_bottom_row: bool,
    pub edge_scrolled: bool,
    pub edge_scroll: Option<EdgeScrollState>,
    pub last_history_size: Option<u32>,
}

#[derive(Debug, Clone)]
struct LastClick {
    at: Instant,
    split_id: SplitId,
    col: u16,
    row: u16,
    count: u8,
}

#[derive(Debug, Clone)]
pub struct TabDragState {
    pub tab_id: TabId,
    pub target_index: Option<usize>,
    pub moved: bool,
}

#[derive(Debug, Default)]
pub struct MouseDragState {
    pub dragging_border: Option<BorderSegment>,
    pub dragging_tab: Option<TabDragState>,
    pub selecting: Option<TextSelection>,
    pub mouse_capture: Option<(SplitId, Rect, MouseMode)>,
    last_click: Option<LastClick>,
}

impl MouseDragState {
    pub fn clear(&mut self) {
        self.dragging_border = None;
        self.dragging_tab = None;
        self.selecting = None;
        self.mouse_capture = None;
        self.last_click = None;
    }

    pub fn tab_drag_overlay(&self) -> Option<TabDragOverlay> {
        let drag = self.dragging_tab.as_ref().filter(|d| d.moved)?;
        Some(TabDragOverlay {
            dragged_tab: drag.tab_id.clone(),
            target_index: drag.target_index,
        })
    }

    pub fn selection_overlay(&self) -> Option<SelectionOverlay> {
        let sel = self.selecting.as_ref()?;
        if sel.mode == SelectionMode::Char && sel.start == sel.end {
            return None;
        }
        Some(SelectionOverlay {
            split_id: sel.split_id.clone(),
            start_col: sel.start.0,
            start_row: sel.start.1,
            end_col: sel.end.0,
            end_row: sel.end.1,
        })
    }
}

#[derive(Debug)]
pub enum InputOutcome {
    None,
    Send(ClientMsg),
    SendMany(Vec<ClientMsg>),
    CopyClipboard(String),
    OpenUrl(String),
    Detach,
    Shutdown,
    Redraw,
    ApplySetupKeys {
        terminal: crate::setup_keys::TerminalKind,
        config_path: std::path::PathBuf,
    },
    SkipSetupKeysVersion {
        terminal: crate::setup_keys::TerminalKind,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyCombo {
    pub modifiers: KeyModifiers,
    pub code: KeyCode,
}

impl KeyCombo {
    pub fn new(modifiers: KeyModifiers, code: KeyCode) -> Self {
        let code = match code {
            KeyCode::Char(c) => KeyCode::Char(c.to_ascii_lowercase()),
            other => other,
        };
        Self { modifiers, code }
    }

    pub fn matches(&self, ev: &KeyEvent) -> bool {
        if self.modifiers != effective_key_modifiers(ev) {
            return false;
        }
        match (self.code, ev.code) {
            (KeyCode::Char(' '), KeyCode::Null) if self.modifiers.contains(KeyModifiers::CONTROL) => {
                true
            }
            (KeyCode::Char(a), KeyCode::Char(b)) => a.eq_ignore_ascii_case(&b),
            (a, b) => a == b,
        }
    }
}

pub fn parse_key_combo(spec: &str) -> Option<KeyCombo> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Handle literal `+` key (e.g. "+", "ctrl++", "ctrl+shift++").
    let (mod_prefix, explicit_plus) = if trimmed == "+" {
        ("", true)
    } else if let Some(prefix) = trimmed.strip_suffix("++") {
        (prefix, true)
    } else {
        (trimmed, false)
    };

    let mut modifiers = KeyModifiers::empty();
    let mut key_part: Option<&str> = if explicit_plus { Some("+") } else { None };

    for raw in mod_prefix.split('+') {
        let tok = raw.trim().to_ascii_lowercase();
        if tok.is_empty() {
            continue;
        }
        match tok.as_str() {
            "ctrl" | "control" => modifiers |= KeyModifiers::CONTROL,
            "shift" => modifiers |= KeyModifiers::SHIFT,
            "alt" | "opt" | "option" => modifiers |= KeyModifiers::ALT,
            "cmd" | "super" | "meta" => modifiers |= KeyModifiers::SUPER,
            _ => key_part = Some(raw.trim()),
        }
    }

    let part = key_part?;
    let code = match part.to_ascii_lowercase().as_str() {
        "space" => KeyCode::Char(' '),
        "plus" => KeyCode::Char('+'),
        "tab" => KeyCode::Tab,
        "enter" | "return" => KeyCode::Enter,
        "esc" | "escape" => KeyCode::Esc,
        "backspace" => KeyCode::Backspace,
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        _ => {
            let mut chars = part.chars();
            let c = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            if c.is_ascii_uppercase() && !modifiers.is_empty() {
                modifiers |= KeyModifiers::SHIFT;
            }
            KeyCode::Char(c.to_ascii_lowercase())
        }
    };
    Some(KeyCombo::new(modifiers, code))
}

fn parse_key_combo_list(list: &KeyBindingList, defaults: &[KeyCombo]) -> Vec<KeyCombo> {
    if list.is_empty() {
        return Vec::new();
    }
    let parsed: Vec<KeyCombo> = list
        .as_slice()
        .iter()
        .filter_map(|s| parse_key_combo(s))
        .collect();
    if parsed.is_empty() {
        defaults.to_vec()
    } else {
        parsed
    }
}

fn matches_any(combos: &[KeyCombo], ev: &KeyEvent) -> bool {
    combos.iter().any(|k| k.matches(ev))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefixChordKey {
    pub modifiers: KeyModifiers,
    pub code: KeyCode,
    pub allow_optional_shift: bool,
}

impl PrefixChordKey {
    pub fn matches(&self, ev: &KeyEvent) -> bool {
        let ev_mods = effective_key_modifiers(ev);
        if self.allow_optional_shift {
            if (ev_mods & !KeyModifiers::SHIFT) != (self.modifiers & !KeyModifiers::SHIFT) {
                return false;
            }
        } else if ev_mods != self.modifiers {
            return false;
        }
        match (self.code, ev.code) {
            (KeyCode::Char(' '), KeyCode::Null) if self.modifiers.contains(KeyModifiers::CONTROL) => {
                true
            }
            (KeyCode::Char(a), KeyCode::Char(b)) => {
                if self.modifiers.contains(KeyModifiers::CONTROL)
                    || self.modifiers.contains(KeyModifiers::ALT)
                    || self.modifiers.contains(KeyModifiers::SUPER)
                {
                    a.eq_ignore_ascii_case(&b)
                } else if a.is_ascii_uppercase() && b.is_ascii_lowercase() && ev_mods.contains(KeyModifiers::SHIFT) {
                    a.to_ascii_lowercase() == b
                } else {
                    a == b
                }
            }
            (a, b) => a == b,
        }
    }
}

fn is_shifted_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '?' | '_' | '|' | '!' | '@' | '{' | '}' | '(' | ')' | '>' | '<' | '*' | ':' | '"' | '~' | '+'
    )
}

pub fn parse_prefix_chord_key(spec: &str) -> Option<PrefixChordKey> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Single-character literal chord (e.g. "h", "H", "?", ":", "\\", "-", "_")
    if trimmed.chars().count() == 1 {
        let ch = trimmed.chars().next()?;
        if ch.is_ascii_uppercase() {
            return Some(PrefixChordKey {
                modifiers: KeyModifiers::SHIFT,
                code: KeyCode::Char(ch),
                allow_optional_shift: true,
            });
        }
        return Some(PrefixChordKey {
            modifiers: KeyModifiers::NONE,
            code: KeyCode::Char(ch),
            allow_optional_shift: is_shifted_punctuation(ch),
        });
    }

    let (mod_prefix, explicit_plus) = if let Some(prefix) = trimmed.strip_suffix("++") {
        (prefix, true)
    } else {
        (trimmed, false)
    };

    let mut modifiers = KeyModifiers::empty();
    let mut key_part: Option<&str> = if explicit_plus { Some("+") } else { None };
    let mut has_mod = false;

    for raw in mod_prefix.split('+') {
        let tok = raw.trim().to_ascii_lowercase();
        if tok.is_empty() {
            continue;
        }
        match tok.as_str() {
            "ctrl" | "control" => {
                modifiers |= KeyModifiers::CONTROL;
                has_mod = true;
            }
            "shift" => {
                modifiers |= KeyModifiers::SHIFT;
                has_mod = true;
            }
            "alt" | "opt" | "option" => {
                modifiers |= KeyModifiers::ALT;
                has_mod = true;
            }
            "cmd" | "super" | "meta" => {
                modifiers |= KeyModifiers::SUPER;
                has_mod = true;
            }
            _ => key_part = Some(raw.trim()),
        }
    }

    let part = key_part?;
    let mut allow_optional_shift = false;
    let code = match part.to_ascii_lowercase().as_str() {
        "space" => KeyCode::Char(' '),
        "plus" => {
            allow_optional_shift = !has_mod;
            KeyCode::Char('+')
        }
        "tab" => KeyCode::Tab,
        "enter" | "return" => KeyCode::Enter,
        "esc" | "escape" => KeyCode::Esc,
        "backspace" => KeyCode::Backspace,
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "pageup" | "pgup" => KeyCode::PageUp,
        "pagedown" | "pgdn" => KeyCode::PageDown,
        _ => {
            let mut chars = part.chars();
            let c = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            if c.is_ascii_uppercase() && !has_mod {
                modifiers |= KeyModifiers::SHIFT;
                allow_optional_shift = true;
            } else if is_shifted_punctuation(c) && !has_mod {
                allow_optional_shift = true;
            }
            KeyCode::Char(c)
        }
    };
    Some(PrefixChordKey {
        modifiers,
        code,
        allow_optional_shift,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrefixChordAction {
    LastTab,
    RecentTabSwitcher,
    CommandPalette,
    KeyBindings,
    Search,
    NewTab,
    CloseSplitOrTab,
    SplitHorizontal,
    SplitVertical,
    FocusLeft,
    FocusDown,
    FocusUp,
    FocusRight,
    ResizeLeft,
    ResizeDown,
    ResizeUp,
    ResizeRight,
    ToggleZoom,
    ToggleSyncTyping,
    TogglePin,
    SaveFavorite,
    ArchiveTab,
    ArchiveDrawer,
    WindowSwitcher,
    MoveTabToWindow,
    CreateWindow,
    RenameWindow,
    DeleteWindow,
    NextWindow,
    PrevWindow,
    RenameTab,
    NextTab,
    PrevTab,
    FocusFirstTab,
    FocusLastTabIndex,
    ScrollbackMode,
    ScrollbackPageUp,
    Detach,
    SendPrefix,
    NextLayout,
    JoinPane,
    SendPane,
    BreakPane,
    PathPicker,
    CopyCwd,
    FocusLastSplit,
}

impl PrefixChordAction {
    pub fn is_repeatable(self) -> bool {
        matches!(
            self,
            Self::FocusLeft
                | Self::FocusDown
                | Self::FocusUp
                | Self::FocusRight
                | Self::ResizeLeft
                | Self::ResizeDown
                | Self::ResizeUp
                | Self::ResizeRight
                | Self::NextLayout
                | Self::PrevTab
                | Self::NextTab
                | Self::PrevWindow
                | Self::NextWindow
        )
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedPrefixChords {
    custom: Vec<(PrefixChordKey, PrefixChordAction)>,
    defaults: Vec<(PrefixChordKey, PrefixChordAction)>,
}

impl Default for ResolvedPrefixChords {
    fn default() -> Self {
        Self::from_config(&PrefixChordsConfig::default())
    }
}

impl ResolvedPrefixChords {
    pub fn from_config(chords: &PrefixChordsConfig) -> Self {
        let def = PrefixChordsConfig::default();
        let mut custom = Vec::new();
        let mut defaults = Vec::new();

        macro_rules! push_field {
            ($field:ident, $action:expr) => {{
                let is_custom = chords.$field != def.$field;
                let dest = if is_custom { &mut custom } else { &mut defaults };
                for spec in chords.$field.as_slice() {
                    if let Some(k) = parse_prefix_chord_key(spec) {
                        dest.push((k, $action));
                    }
                }
            }};
        }

        push_field!(last_tab, PrefixChordAction::LastTab);
        push_field!(quick_switcher, PrefixChordAction::RecentTabSwitcher);
        push_field!(command_palette, PrefixChordAction::CommandPalette);
        push_field!(key_bindings, PrefixChordAction::KeyBindings);
        push_field!(search, PrefixChordAction::Search);
        push_field!(new_tab, PrefixChordAction::NewTab);
        push_field!(close_split_or_tab, PrefixChordAction::CloseSplitOrTab);
        push_field!(split_horizontal, PrefixChordAction::SplitHorizontal);
        push_field!(split_vertical, PrefixChordAction::SplitVertical);
        push_field!(focus_left, PrefixChordAction::FocusLeft);
        push_field!(focus_down, PrefixChordAction::FocusDown);
        push_field!(focus_up, PrefixChordAction::FocusUp);
        push_field!(focus_right, PrefixChordAction::FocusRight);
        push_field!(resize_left, PrefixChordAction::ResizeLeft);
        push_field!(resize_down, PrefixChordAction::ResizeDown);
        push_field!(resize_up, PrefixChordAction::ResizeUp);
        push_field!(resize_right, PrefixChordAction::ResizeRight);
        push_field!(toggle_zoom, PrefixChordAction::ToggleZoom);
        push_field!(toggle_sync_typing, PrefixChordAction::ToggleSyncTyping);
        push_field!(toggle_pin, PrefixChordAction::TogglePin);
        push_field!(save_favorite, PrefixChordAction::SaveFavorite);
        push_field!(archive_tab, PrefixChordAction::ArchiveTab);
        push_field!(archive_drawer, PrefixChordAction::ArchiveDrawer);
        push_field!(window_switcher, PrefixChordAction::WindowSwitcher);
        push_field!(move_tab_to_window, PrefixChordAction::MoveTabToWindow);
        push_field!(create_window, PrefixChordAction::CreateWindow);
        push_field!(rename_window, PrefixChordAction::RenameWindow);
        push_field!(delete_window, PrefixChordAction::DeleteWindow);
        push_field!(next_window, PrefixChordAction::NextWindow);
        push_field!(prev_window, PrefixChordAction::PrevWindow);
        push_field!(rename_tab, PrefixChordAction::RenameTab);
        push_field!(next_tab, PrefixChordAction::NextTab);
        push_field!(prev_tab, PrefixChordAction::PrevTab);
        push_field!(focus_first_tab, PrefixChordAction::FocusFirstTab);
        push_field!(focus_last_tab_index, PrefixChordAction::FocusLastTabIndex);
        push_field!(scrollback_mode, PrefixChordAction::ScrollbackMode);
        push_field!(scrollback_page_up, PrefixChordAction::ScrollbackPageUp);
        push_field!(detach, PrefixChordAction::Detach);
        push_field!(send_prefix, PrefixChordAction::SendPrefix);
        push_field!(next_layout, PrefixChordAction::NextLayout);
        push_field!(join_pane, PrefixChordAction::JoinPane);
        push_field!(send_pane, PrefixChordAction::SendPane);
        push_field!(break_pane, PrefixChordAction::BreakPane);
        push_field!(path_picker, PrefixChordAction::PathPicker);
        push_field!(copy_cwd, PrefixChordAction::CopyCwd);
        push_field!(focus_last_split, PrefixChordAction::FocusLastSplit);

        Self { custom, defaults }
    }

    pub fn resolve(&self, ev: &KeyEvent) -> Option<PrefixChordAction> {
        if let Some((_, act)) = self.custom.iter().find(|(k, _)| k.matches(ev)) {
            return Some(*act);
        }
        self.defaults
            .iter()
            .find(|(k, _)| k.matches(ev))
            .map(|(_, act)| *act)
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedKeys {
    pub prefix: Vec<KeyCombo>,
    pub quick_switcher: Vec<KeyCombo>,
    pub command_palette: Vec<KeyCombo>,
    pub search: Vec<KeyCombo>,
    pub global_search: Vec<KeyCombo>,
    pub new_tab: Vec<KeyCombo>,
    pub prev_tab: Vec<KeyCombo>,
    pub next_tab: Vec<KeyCombo>,
    pub prev_window: Vec<KeyCombo>,
    pub next_window: Vec<KeyCombo>,
    pub last_window: Vec<KeyCombo>,
    pub settings: Vec<KeyCombo>,
    pub prefix_chords: ResolvedPrefixChords,
}

impl Default for ResolvedKeys {
    fn default() -> Self {
        Self::from_config(&Config::default())
    }
}

impl ResolvedKeys {
    pub fn from_config(config: &Config) -> Self {
        Self {
            prefix: parse_key_combo_list(
                &config.keys.prefix,
                &[KeyCombo::new(KeyModifiers::CONTROL, KeyCode::Char(' '))],
            ),
            quick_switcher: parse_key_combo_list(
                &config.keys.quick_switcher,
                &[
                    KeyCombo::new(KeyModifiers::SUPER, KeyCode::Char('p')),
                    KeyCombo::new(KeyModifiers::CONTROL, KeyCode::Tab),
                ],
            ),
            command_palette: parse_key_combo_list(
                &config.keys.command_palette,
                &[KeyCombo::new(
                    KeyModifiers::SUPER | KeyModifiers::SHIFT,
                    KeyCode::Char('p'),
                )],
            ),
            search: parse_key_combo_list(
                &config.keys.search,
                &[KeyCombo::new(KeyModifiers::SUPER, KeyCode::Char('f'))],
            ),
            global_search: parse_key_combo_list(
                &config.keys.global_search,
                &[KeyCombo::new(
                    KeyModifiers::SUPER | KeyModifiers::SHIFT,
                    KeyCode::Char('f'),
                )],
            ),
            new_tab: parse_key_combo_list(
                &config.keys.new_tab,
                &[KeyCombo::new(KeyModifiers::SUPER, KeyCode::Char('t'))],
            ),
            prev_tab: parse_key_combo_list(
                &config.keys.prev_tab,
                &[KeyCombo::new(KeyModifiers::SHIFT, KeyCode::Left)],
            ),
            next_tab: parse_key_combo_list(
                &config.keys.next_tab,
                &[KeyCombo::new(KeyModifiers::SHIFT, KeyCode::Right)],
            ),
            prev_window: parse_key_combo_list(
                &config.keys.prev_window,
                &[KeyCombo::new(
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT,
                    KeyCode::Left,
                )],
            ),
            next_window: parse_key_combo_list(
                &config.keys.next_window,
                &[KeyCombo::new(
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT,
                    KeyCode::Right,
                )],
            ),
            last_window: parse_key_combo_list(
                &config.keys.last_window,
                &[KeyCombo::new(KeyModifiers::ALT, KeyCode::Tab)],
            ),
            settings: parse_key_combo_list(
                &config.keys.settings,
                &[KeyCombo::new(KeyModifiers::SUPER, KeyCode::Char(','))],
            ),
            prefix_chords: ResolvedPrefixChords::from_config(&config.keys.prefix_chords),
        }
    }
}

pub struct InputController {
    pub prefix_active: bool,
    pub prefix_repeat_until: Option<Instant>,
    pub overlay: OverlayState,
    pub split_searches: HashMap<SplitId, SplitSearchState>,
    pub mouse: MouseDragState,
    pub keys: ResolvedKeys,
    pub config: Config,
    quick_switcher_cycle_mods: Option<KeyModifiers>,
    quick_switcher_poll_at: Option<Instant>,
    paste_confirm_visible_lines: usize,
    last_hover_split: Option<SplitId>,
}

impl Default for InputController {
    fn default() -> Self {
        let config = Config::default();
        let keys = ResolvedKeys::from_config(&config);
        Self {
            prefix_active: false,
            prefix_repeat_until: None,
            overlay: OverlayState::None,
            split_searches: HashMap::new(),
            mouse: MouseDragState::default(),
            keys,
            config,
            quick_switcher_cycle_mods: None,
            quick_switcher_poll_at: None,
            paste_confirm_visible_lines: 8,
            last_hover_split: None,
        }
    }
}

fn query_os_modifiers() -> Option<KeyModifiers> {
    let raw = ccore::terminal_io::query_os_modifier_state()?;
    let mut mods = KeyModifiers::empty();
    if raw.shift {
        mods |= KeyModifiers::SHIFT;
    }
    if raw.control {
        mods |= KeyModifiers::CONTROL;
    }
    if raw.alt {
        mods |= KeyModifiers::ALT;
    }
    if raw.super_key {
        mods |= KeyModifiers::SUPER;
    }
    Some(mods)
}

impl InputController {
    pub fn apply_config(&mut self, config: &Config) {
        self.config = config.clone();
        self.keys = ResolvedKeys::from_config(config);
    }

    pub fn is_repeat_active(&self) -> bool {
        self.prefix_repeat_until
            .is_some_and(|deadline| Instant::now() < deadline)
    }

    pub fn next_prefix_repeat_at(&self) -> Option<Instant> {
        self.prefix_repeat_until
    }

    pub fn poll_prefix_repeat_at(&mut self, now: Instant) -> bool {
        if let Some(deadline) = self.prefix_repeat_until {
            if now >= deadline {
                self.prefix_repeat_until = None;
                return true;
            }
        }
        false
    }

    fn clear_quick_switcher_hold_state(&mut self) {
        self.quick_switcher_cycle_mods = None;
        self.quick_switcher_poll_at = None;
    }

    pub fn next_quick_switcher_poll_at(&self) -> Option<Instant> {
        self.quick_switcher_poll_at
    }

    pub fn poll_quick_switcher_hold_release_at(
        &mut self,
        snap: Option<&UiSnapshot>,
        now: Instant,
    ) -> InputOutcome {
        self.poll_quick_switcher_hold_release_with(
            snap,
            now,
            query_os_modifiers(),
        )
    }

    pub fn poll_quick_switcher_hold_release_with(
        &mut self,
        snap: Option<&UiSnapshot>,
        now: Instant,
        os_mods: Option<KeyModifiers>,
    ) -> InputOutcome {
        if !matches!(
            self.overlay,
            OverlayState::RecentTabSwitcher {
                hold_cycling: true,
                ..
            }
        ) {
            self.quick_switcher_poll_at = None;
            return InputOutcome::None;
        }
        if let (Some(cm), Some(held)) = (self.quick_switcher_cycle_mods, os_mods) {
            if !held.contains(cm) {
                return self.commit_recent_tab_switcher(snap);
            }
            self.quick_switcher_poll_at = Some(now + Duration::from_millis(16));
            return InputOutcome::None;
        }
        self.quick_switcher_poll_at = None;
        InputOutcome::None
    }

    pub fn on_focus_lost(&mut self) {
        self.stop_drag_scroll();
        self.clear_quick_switcher_hold_state();
        if let OverlayState::RecentTabSwitcher {
            ref mut hold_cycling,
            ..
        } = self.overlay
        {
            *hold_cycling = false;
        }
    }

    fn commit_recent_tab_switcher(&mut self, snap: Option<&UiSnapshot>) -> InputOutcome {
        self.clear_quick_switcher_hold_state();
        if let OverlayState::RecentTabSwitcher { selected, .. } =
            std::mem::replace(&mut self.overlay, OverlayState::None)
        {
            if let Some(s) = snap {
                let tabs = recent_tab_list(s);
                if !tabs.is_empty() {
                    let idx = selected.min(tabs.len() - 1);
                    return InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(
                        tabs[idx].id.clone(),
                    )));
                }
            }
            return InputOutcome::Redraw;
        }
        InputOutcome::None
    }

    fn initial_recent_tab_index(snap: Option<&UiSnapshot>, forward: bool) -> usize {
        let len = snap.map_or(0, |s| recent_tab_list(s).len());
        if len <= 1 {
            0
        } else if forward {
            1
        } else {
            len - 1
        }
    }

    fn open_recent_tab_switcher_from_shortcut(
        &mut self,
        matched_combo: &KeyCombo,
        forward: bool,
        snap: Option<&UiSnapshot>,
        now: Instant,
        os_mods: Option<KeyModifiers>,
    ) -> InputOutcome {
        self.prefix_active = false;
        self.prefix_repeat_until = None;
        let cycle_mods = matched_combo.modifiers & !KeyModifiers::SHIFT;
        let immediate_hold = matched_combo.code == KeyCode::Tab && !cycle_mods.is_empty();
        let selected = if immediate_hold {
            Self::initial_recent_tab_index(snap, forward)
        } else {
            let len = snap.map_or(0, |s| recent_tab_list(s).len());
            if forward || len == 0 { 0 } else { len - 1 }
        };
        self.set_overlay(OverlayState::RecentTabSwitcher {
            selected,
            hold_cycling: immediate_hold,
        });
        if !cycle_mods.is_empty() {
            self.quick_switcher_cycle_mods = Some(cycle_mods);
            if immediate_hold {
                if let Some(held) = os_mods {
                    if held.contains(cycle_mods) {
                        self.quick_switcher_poll_at = Some(now + Duration::from_millis(16));
                    } else {
                        return self.commit_recent_tab_switcher(snap);
                    }
                }
            }
        }
        InputOutcome::Redraw
    }

    pub(crate) fn set_overlay(&mut self, overlay: OverlayState) {
        self.clear_quick_switcher_hold_state();
        if overlay.is_open() {
            self.mouse.clear();
            self.prefix_repeat_until = None;
        }
        self.overlay = overlay;
    }

    pub fn set_paste_confirm_visible_lines(&mut self, rows: usize) {
        let vis = rows.max(1);
        self.paste_confirm_visible_lines = vis;
        if let OverlayState::PasteConfirm {
            ref text,
            ref mut scroll,
            ..
        } = self.overlay
        {
            let max_scroll = paste_confirm_line_count(text).saturating_sub(vis);
            if *scroll > max_scroll {
                *scroll = max_scroll;
            }
        }
    }

    pub fn sync_with_snapshot(&mut self, snap: &UiSnapshot) -> Option<ClientMsg> {
        if let Some(ref mut sel) = self.mouse.selecting {
            if let Some(sp) = snap.splits.iter().find(|sp| sp.id == sel.split_id) {
                sel.rect = sp.rect;
            } else {
                self.mouse.selecting = None;
            }
        }
        self.split_searches
            .retain(|sid, _| snap.splits.iter().any(|sp| &sp.id == sid));
        if self.last_hover_split.as_ref() == Some(&snap.focused_split) {
            self.last_hover_split = None;
        }
        if let OverlayState::VisibleScreenSearch { ref tab_id, .. } = self.overlay {
            if snap.tabs.is_empty() || snap.active_tab != *tab_id {
                let prev = std::mem::replace(&mut self.overlay, OverlayState::None);
                if let OverlayState::VisibleScreenSearch {
                    return_to_scrollback: Some(sb),
                    ..
                } = prev
                {
                    return Some(ClientMsg::Scrollback {
                        split_id: sb.split_id,
                        action: ScrollbackAction::Exit,
                    });
                }
            }
        }
        if let OverlayState::PasteConfirm { ref split_id, .. } = self.overlay {
            if snap.splits.iter().all(|sp| &sp.id != split_id) {
                self.overlay = OverlayState::None;
            }
        }
        if let OverlayState::Scrollback(ref mut sb) = self.overlay {
            if sb.awaiting_focus {
                if snap.focused_split == sb.split_id {
                    sb.awaiting_focus = false;
                } else if snap.tabs.is_empty() || !snap.splits.iter().any(|sp| sp.id == sb.split_id)
                {
                    let sid = sb.split_id.clone();
                    self.overlay = OverlayState::None;
                    return Some(ClientMsg::Scrollback {
                        split_id: sid,
                        action: ScrollbackAction::Exit,
                    });
                }
            } else if snap.tabs.is_empty() || snap.focused_split != sb.split_id {
                let sid = sb.split_id.clone();
                self.overlay = OverlayState::None;
                return Some(ClientMsg::Scrollback {
                    split_id: sid,
                    action: ScrollbackAction::Exit,
                });
            }
        }
        None
    }

    pub fn on_terminal_width_changed(&mut self) {
        if let OverlayState::Scrollback(ref mut sb) = self.overlay {
            sb.selection = None;
        }
    }

    pub fn handle_search_results(
        &mut self,
        split_id: SplitId,
        matches: Vec<SearchHit>,
        error: Option<String>,
        grid: Option<&SplitGrid>,
    ) -> InputOutcome {
        if let OverlayState::Scrollback(ref mut sb) = self.overlay {
            if sb.split_id == split_id {
                sb.search_error = error;
                if sb.search_origin.is_none() {
                    sb.search_origin = grid.map(|g| {
                        (
                            g.cursor.row as i32 - g.display_offset as i32,
                            g.cursor.col,
                        )
                    });
                }
                sb.search_matches = matches;
                if sb.search_matches.is_empty() {
                    sb.search_selected = None;
                    return InputOutcome::Redraw;
                }
                let origin = sb.search_origin.unwrap_or((0, 0));
                let idx = match sb.search_dir {
                    Some(ScrollbackSearchDir::Forward) => sb
                        .search_matches
                        .iter()
                        .position(|m| (m.line_offset, m.start_col) >= origin)
                        .unwrap_or(0),
                    Some(ScrollbackSearchDir::Backward) | None => sb
                        .search_matches
                        .iter()
                        .rposition(|m| (m.line_offset, m.start_col) <= origin)
                        .unwrap_or(sb.search_matches.len() - 1),
                };
                sb.search_selected = Some(idx);
                let hit = &sb.search_matches[idx];
                return InputOutcome::Send(ClientMsg::Scrollback {
                    split_id,
                    action: ScrollbackAction::GotoPoint {
                        line_offset: hit.line_offset,
                        col: hit.start_col,
                    },
                });
            }
        }
        if let Some(ss) = self.split_searches.get_mut(&split_id) {
            ss.selected = matches.len().saturating_sub(1);
            ss.matches = matches;
            ss.error = error;
            return InputOutcome::Redraw;
        }
        InputOutcome::None
    }

    pub fn handle_visible_splits_search_results(
        &mut self,
        query: String,
        mode: SearchMode,
        results: Vec<(SplitId, Vec<SearchHit>)>,
        error: Option<String>,
        snap: Option<&UiSnapshot>,
    ) -> InputOutcome {
        if let OverlayState::VisibleScreenSearch {
            query: ref cur_query,
            mode: ref cur_mode,
            results: ref mut cur_results,
            ref mut selected,
            error: ref mut cur_error,
            ..
        } = self.overlay
        {
            if cur_query.as_str() == query && *cur_mode == mode {
                let total = visible_search_total_matches(&results);
                let preferred = snap.and_then(|s| {
                    let mut base = 0usize;
                    for (sid, hits) in &results {
                        if sid == &s.focused_split && !hits.is_empty() {
                            return Some(base + hits.len() - 1);
                        }
                        base += hits.len();
                    }
                    None
                });
                *selected = preferred.unwrap_or_else(|| total.saturating_sub(1));
                *cur_results = results;
                *cur_error = error;
                return InputOutcome::Redraw;
            }
        }
        InputOutcome::None
    }

    pub fn handle_global_search_results(
        &mut self,
        query: String,
        hits: Vec<GlobalSearchHit>,
    ) -> InputOutcome {
        if let OverlayState::GlobalSearch {
            query: ref cur_query,
            hits: ref mut cur_hits,
            ref mut selected,
            ref mut loading,
        } = self.overlay
        {
            if cur_query.as_str() == query {
                *cur_hits = hits;
                *selected = 0;
                *loading = false;
                return InputOutcome::Redraw;
            }
        }
        InputOutcome::None
    }

    pub fn handle_extracted_items(
        &mut self,
        split_id: SplitId,
        items: Vec<ExtractedItem>,
    ) -> InputOutcome {
        if let OverlayState::PathPicker {
            split_id: ref cur_sid,
            items: ref mut cur_items,
            ref mut selected,
            ref mut loading,
            ..
        } = self.overlay
        {
            if cur_sid == &split_id {
                *cur_items = items;
                *selected = 0;
                *loading = false;
                return InputOutcome::Redraw;
            }
        }
        InputOutcome::None
    }

    pub fn handle_paste(&mut self, text: String, snap: Option<&UiSnapshot>) -> InputOutcome {
        if self.overlay.is_open() {
            let clean: String = text
                .chars()
                .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
                .filter(|c| !c.is_control())
                .collect();
            if clean.is_empty() {
                return InputOutcome::None;
            }
            match &mut self.overlay {
                OverlayState::TextPrompt { input, .. } => {
                    input.insert_str(&clean);
                    return InputOutcome::Redraw;
                }
                OverlayState::SshPicker { query, selected }
                | OverlayState::FavoriteManager { query, selected }
                | OverlayState::CommandPalette { query, selected }
                | OverlayState::ArchiveDrawer { query, selected }
                | OverlayState::WindowSwitcher { query, selected }
                | OverlayState::MoveTabPicker { query, selected }
                | OverlayState::PanePicker { query, selected, .. }
                | OverlayState::PathPicker { query, selected, .. }
                | OverlayState::KeyBindings { query, selected } => {
                    query.insert_str(&clean);
                    *selected = 0;
                    return InputOutcome::Redraw;
                }
            OverlayState::VisibleScreenSearch {
                    query,
                    mode,
                    selected,
                    error,
                    ..
                } => {
                    query.insert_str(&clean);
                    *selected = 0;
                    *error = None;
                    return InputOutcome::Send(ClientMsg::SearchVisibleSplits {
                        query: query.text.clone(),
                        mode: *mode,
                    });
                }
                OverlayState::GlobalSearch {
                    query,
                    hits,
                    selected,
                    loading,
                } => {
                    query.insert_str(&clean);
                    *selected = 0;
                    hits.clear();
                    *loading = !query.is_empty();
                    return InputOutcome::Send(ClientMsg::GlobalSearch {
                        query: query.text.clone(),
                    });
                }
                OverlayState::Scrollback(sb) => {
                    if sb.search_input_active {
                        sb.search_query.insert_str(&clean);
                        sb.search_selected = None;
                        sb.search_error = None;
                        return InputOutcome::Send(ClientMsg::SearchScrollback {
                            split_id: sb.split_id.clone(),
                            query: sb.search_query.text.clone(),
                            mode: sb.search_mode,
                        });
                    }
                    return InputOutcome::None;
                }
                OverlayState::None
                | OverlayState::RecentTabSwitcher { .. }
                | OverlayState::Settings { .. }
                | OverlayState::PinnedCloseConfirm
                | OverlayState::PasteConfirm { .. }
                | OverlayState::DeleteWindowConfirm { .. }
                | OverlayState::SetupKeysConfirm { .. } => {
                    return InputOutcome::None;
                }
            }
        }
        if let Some(s) = snap {
            if !s.focused_split.as_str().is_empty() {
                if let Some(ss) = self.split_searches.get_mut(&s.focused_split) {
                    let clean: String = text
                        .chars()
                        .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
                        .filter(|c| !c.is_control())
                        .collect();
                    if clean.is_empty() {
                        return InputOutcome::None;
                    }
                    ss.query.insert_str(&clean);
                    ss.selected = 0;
                    ss.error = None;
                    return InputOutcome::Send(ClientMsg::SearchScrollback {
                        split_id: s.focused_split.clone(),
                        query: ss.query.text.clone(),
                        mode: ss.mode,
                    });
                }
                self.mouse.selecting = None;
                if self.config.confirm_paste_newlines && paste_contains_newline(&text) {
                    self.set_overlay(OverlayState::PasteConfirm {
                        split_id: s.focused_split.clone(),
                        text,
                        scroll: 0,
                    });
                    return InputOutcome::Redraw;
                }
                return InputOutcome::Send(ClientMsg::Paste {
                    split_id: s.focused_split.clone(),
                    text,
                });
            }
        }
        InputOutcome::None
    }

    pub fn handle_key(&mut self, key: KeyEvent, snap: Option<&UiSnapshot>) -> InputOutcome {
        self.handle_key_at(key, snap, Instant::now())
    }

    pub fn handle_key_at(
        &mut self,
        key: KeyEvent,
        snap: Option<&UiSnapshot>,
        now: Instant,
    ) -> InputOutcome {
        self.handle_key_at_with_os_mods(
            key,
            snap,
            now,
            query_os_modifiers(),
        )
    }

    pub fn handle_key_at_with_os_mods(
        &mut self,
        key: KeyEvent,
        snap: Option<&UiSnapshot>,
        now: Instant,
        os_mods: Option<KeyModifiers>,
    ) -> InputOutcome {
        if key.kind == KeyEventKind::Release {
            if matches!(
                self.overlay,
                OverlayState::RecentTabSwitcher {
                    hold_cycling: true,
                    ..
                }
            ) && self.is_quick_switcher_hold_release(&key)
            {
                return self.commit_recent_tab_switcher(snap);
            }
            return InputOutcome::None;
        }
        if matches!(key.code, KeyCode::Modifier(_)) {
            // crossterm 0.28 can report Kitty modifier release events without `:3` as Press;
            // commit when modifier Press (not Repeat) arrives during active hold cycling.
            if key.kind == KeyEventKind::Press
                && matches!(
                    self.overlay,
                    OverlayState::RecentTabSwitcher {
                        hold_cycling: true,
                        ..
                    }
                )
                && self.is_quick_switcher_modifier_key(&key)
            {
                return self.commit_recent_tab_switcher(snap);
            }
            return InputOutcome::None;
        }
        self.mouse.selecting = None;
        self.last_hover_split = None;
        let key = augment_editing_key_with_os_mods(key, os_mods);

        // 1. If an overlay is open, route keys to it.
        if self.overlay.is_open() {
            self.prefix_repeat_until = None;
            return self.handle_overlay_key_at(key, snap, now, os_mods);
        }

        // 1a. If the focused split has an open per-split search box, route keys to it.
        if let Some(focused_sid) = snap
            .filter(|s| self.split_searches.contains_key(&s.focused_split))
            .map(|s| s.focused_split.clone())
        {
            self.prefix_active = false;
            self.prefix_repeat_until = None;
            return self.handle_split_search_key(focused_sid, key, snap);
        }

        // 1b. Active repeatable prefix window (when not waiting on a fresh prefix press).
        if !self.prefix_active {
            if let Some(deadline) = self.prefix_repeat_until {
                if now >= deadline {
                    self.prefix_repeat_until = None;
                } else if key.code == KeyCode::Esc && key.modifiers.is_empty() {
                    self.prefix_repeat_until = None;
                    return InputOutcome::Redraw;
                } else if let Some(action) = self
                    .keys
                    .prefix_chords
                    .resolve(&key)
                    .filter(|a| a.is_repeatable())
                {
                    return self.execute_prefix_action(action, key, snap, now);
                } else {
                    self.prefix_repeat_until = None;
                }
            }
        }

        // 2. Direct configured shortcuts (CSI u / Super / custom combos).
        if matches_any(&self.keys.settings, &key) {
            self.prefix_active = false;
            self.prefix_repeat_until = None;
            self.set_overlay(OverlayState::Settings { selected: 0 });
            return InputOutcome::Redraw;
        }
        if matches_any(&self.keys.command_palette, &key) {
            self.prefix_active = false;
            self.prefix_repeat_until = None;
            self.set_overlay(OverlayState::CommandPalette {
                query: TextInput::default(),
                selected: 0,
            });
            return InputOutcome::Redraw;
        }
        let matched_open = self
            .keys
            .quick_switcher
            .iter()
            .find(|k| k.matches(&key))
            .map(|k| (k.clone(), true))
            .or_else(|| {
                self.keys
                    .quick_switcher
                    .iter()
                    .find(|k| combo_matches_backward(k, &key, false))
                    .map(|k| (k.clone(), false))
            });
        if let Some((matched_combo, forward)) = matched_open {
            return self.open_recent_tab_switcher_from_shortcut(
                &matched_combo,
                forward,
                snap,
                now,
                os_mods,
            );
        }
        if matches_any(&self.keys.global_search, &key) {
            self.prefix_active = false;
            self.prefix_repeat_until = None;
            self.set_overlay(OverlayState::GlobalSearch {
                query: TextInput::default(),
                hits: Vec::new(),
                selected: 0,
                loading: false,
            });
            return InputOutcome::Redraw;
        }
        if matches_any(&self.keys.search, &key) {
            self.prefix_active = false;
            self.prefix_repeat_until = None;
            if let Some(sid) = snap
                .filter(|s| !s.tabs.is_empty() && !s.focused_split.as_str().is_empty())
                .map(|s| s.focused_split.clone())
            {
                self.split_searches
                    .insert(sid, SplitSearchState::new(SearchMode::Plain));
                return InputOutcome::Redraw;
            }
        }
        if matches_any(&self.keys.prev_window, &key) {
            self.prefix_active = false;
            self.prefix_repeat_until = None;
            return focus_relative_window(snap, -1);
        }
        if matches_any(&self.keys.next_window, &key) {
            self.prefix_active = false;
            self.prefix_repeat_until = None;
            return focus_relative_window(snap, 1);
        }
        if matches_any(&self.keys.prev_tab, &key) {
            self.prefix_active = false;
            self.prefix_repeat_until = None;
            return focus_relative_tab(snap, -1);
        }
        if matches_any(&self.keys.next_tab, &key) {
            self.prefix_active = false;
            self.prefix_repeat_until = None;
            return focus_relative_tab(snap, 1);
        }
        if matches_any(&self.keys.last_window, &key) {
            self.prefix_active = false;
            self.prefix_repeat_until = None;
            return InputOutcome::Send(ClientMsg::Action(CommandAction::SwitchLastWindow));
        }

        // 3. Universal prefix chord (default Ctrl+Space) — checked before `new_tab`
        // so custom `prefix = "cmd+t"` is never shadowed.
        if matches_any(&self.keys.prefix, &key) {
            self.prefix_repeat_until = None;
            if self.prefix_active {
                self.prefix_active = false;
                if let Some(sid) = snap
                    .filter(|s| !s.focused_split.as_str().is_empty())
                    .map(|s| s.focused_split.clone())
                {
                    let bytes = encode_key_event(key).unwrap_or_else(|| vec![0x00]);
                    return InputOutcome::Send(ClientMsg::InputBytes {
                        split_id: sid,
                        bytes,
                    });
                }
                return InputOutcome::Redraw;
            } else {
                self.prefix_active = true;
                return InputOutcome::Redraw;
            }
        }

        if self.prefix_active {
            self.prefix_active = false;
            return self.handle_prefix_chord_at(key, snap, now);
        }

        // Configured new tab shortcut (default Cmd+T, after configured keys & prefix).
        if matches_any(&self.keys.new_tab, &key) {
            return InputOutcome::Send(ClientMsg::Action(CommandAction::NewTab {
                title: None,
                cmd: None,
            }));
        }

        // 3b. Opt-in Vim-tmux-navigator (Ctrl+h/j/k/l and Ctrl+\ pass through to Vim/Neovim).
        if self.config.vim_navigator && effective_key_modifiers(&key) == KeyModifiers::CONTROL {
            let nav_action = match key.code {
                KeyCode::Char('h' | 'H') => Some(CommandAction::FocusDirection(Direction::Left)),
                KeyCode::Char('j' | 'J') => Some(CommandAction::FocusDirection(Direction::Down)),
                KeyCode::Char('k' | 'K') => Some(CommandAction::FocusDirection(Direction::Up)),
                KeyCode::Char('l' | 'L') => Some(CommandAction::FocusDirection(Direction::Right)),
                KeyCode::Char('\\') => Some(CommandAction::FocusLastSplit),
                _ => None,
            };
            if let Some(action) = nav_action {
                if let Some(s) = snap {
                    let multi_split = s.splits.len() > 1;
                    let focused_is_vim = s
                        .splits
                        .iter()
                        .find(|sp| sp.focused)
                        .is_some_and(|sp| is_vim_process(&sp.process_name));
                    if multi_split && !focused_is_vim {
                        return InputOutcome::Send(ClientMsg::Action(action));
                    }
                }
            }
        }

        // 4. Post-reboot SSH reconnect prompt (`Enter` triggers reconnect).
        if key.code == KeyCode::Enter && key.modifiers.is_empty() {
            if let Some(s) = snap {
                if let Some(focused) = s.splits.iter().find(|sp| sp.focused) {
                    if focused.pending_reconnect_cmd.is_some() {
                        return InputOutcome::Send(ClientMsg::Action(
                            CommandAction::TriggerReconnect(focused.id.clone()),
                        ));
                    }
                }
            }
        }

        // 5. Forward normal keys to focused split PTY.
        let Some(sid) = snap
            .filter(|s| !s.focused_split.as_str().is_empty())
            .map(|s| s.focused_split.clone())
        else {
            return InputOutcome::None;
        };
        if let Some(bytes) = encode_key_event(key) {
            return InputOutcome::Send(ClientMsg::InputBytes {
                split_id: sid,
                bytes,
            });
        }
        InputOutcome::None
    }

    fn is_quick_switcher_modifier_key(&self, key: &KeyEvent) -> bool {
        if let Some(cm) = self.quick_switcher_cycle_mods {
            return matches_cycle_modifier_key(key.code, cm);
        }
        self.keys.quick_switcher.iter().any(|combo| {
            let cm = combo.modifiers & !KeyModifiers::SHIFT;
            !cm.is_empty() && matches_cycle_modifier_key(key.code, cm)
        })
    }

    fn is_quick_switcher_hold_release(&self, key: &KeyEvent) -> bool {
        let cycle_mods = self.quick_switcher_cycle_mods.or_else(|| {
            self.keys
                .quick_switcher
                .iter()
                .map(|c| c.modifiers & !KeyModifiers::SHIFT)
                .find(|m| !m.is_empty())
        });
        let Some(cm) = cycle_mods else {
            return false;
        };
        if self.is_quick_switcher_modifier_key(key) {
            return true;
        }
        self.keys.quick_switcher.iter().any(|combo| {
            let code_matches = match (combo.code, key.code) {
                (KeyCode::Char(a), KeyCode::Char(b)) => a.eq_ignore_ascii_case(&b),
                (KeyCode::Tab, KeyCode::BackTab) => true,
                (a, b) => a == b,
            };
            code_matches && !effective_key_modifiers(key).intersects(cm)
        })
    }

    fn handle_prefix_chord_at(
        &mut self,
        key: KeyEvent,
        snap: Option<&UiSnapshot>,
        now: Instant,
    ) -> InputOutcome {
        if let Some(action) = self.keys.prefix_chords.resolve(&key) {
            return self.execute_prefix_action(action, key, snap, now);
        }
        if matches!(key.code, KeyCode::Char('1'..='9'))
            && effective_key_modifiers(&key) == KeyModifiers::NONE
        {
            if let KeyCode::Char(c) = key.code {
                let idx = (c as usize) - ('1' as usize);
                if let Some(tab) = snap.and_then(|s| s.tabs.get(idx)) {
                    return InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(
                        tab.id.clone(),
                    )));
                }
            }
        }
        InputOutcome::Redraw
    }

    fn execute_prefix_action(
        &mut self,
        action: PrefixChordAction,
        key: KeyEvent,
        snap: Option<&UiSnapshot>,
        now: Instant,
    ) -> InputOutcome {
        if action.is_repeatable() && self.config.repeat_timeout_ms > 0 {
            self.prefix_repeat_until =
                Some(now + Duration::from_millis(self.config.repeat_timeout_ms));
        } else {
            self.prefix_repeat_until = None;
        }

        match action {
            PrefixChordAction::LastTab => {
                InputOutcome::Send(ClientMsg::Action(CommandAction::FocusLastTab))
            }
            PrefixChordAction::RecentTabSwitcher => {
                let selected = Self::initial_recent_tab_index(snap, true);
                self.set_overlay(OverlayState::RecentTabSwitcher {
                    selected,
                    hold_cycling: false,
                });
                InputOutcome::Redraw
            }
            PrefixChordAction::CommandPalette => {
                self.set_overlay(OverlayState::CommandPalette {
                    query: TextInput::default(),
                    selected: 0,
                });
                InputOutcome::Redraw
            }
            PrefixChordAction::KeyBindings => self.open_trigger(OverlayTrigger::KeyBindings, snap),
            PrefixChordAction::Search => self.open_trigger(OverlayTrigger::ScrollbackSearch, snap),
            PrefixChordAction::NewTab => {
                InputOutcome::Send(ClientMsg::Action(CommandAction::NewTab {
                    title: None,
                    cmd: None,
                }))
            }
            PrefixChordAction::CloseSplitOrTab => self.trigger_close_with_guard(snap),
            PrefixChordAction::SplitHorizontal => {
                InputOutcome::Send(ClientMsg::Action(CommandAction::Split(Axis::Horizontal)))
            }
            PrefixChordAction::SplitVertical => {
                InputOutcome::Send(ClientMsg::Action(CommandAction::Split(Axis::Vertical)))
            }
            PrefixChordAction::FocusLeft => InputOutcome::Send(ClientMsg::Action(
                CommandAction::FocusDirection(Direction::Left),
            )),
            PrefixChordAction::FocusDown => InputOutcome::Send(ClientMsg::Action(
                CommandAction::FocusDirection(Direction::Down),
            )),
            PrefixChordAction::FocusUp => InputOutcome::Send(ClientMsg::Action(
                CommandAction::FocusDirection(Direction::Up),
            )),
            PrefixChordAction::FocusRight => InputOutcome::Send(ClientMsg::Action(
                CommandAction::FocusDirection(Direction::Right),
            )),
            PrefixChordAction::ResizeLeft => InputOutcome::Send(ClientMsg::Action(
                CommandAction::ResizeSplit {
                    dir: Direction::Left,
                    delta: 0.05,
                },
            )),
            PrefixChordAction::ResizeDown => InputOutcome::Send(ClientMsg::Action(
                CommandAction::ResizeSplit {
                    dir: Direction::Down,
                    delta: 0.05,
                },
            )),
            PrefixChordAction::ResizeUp => InputOutcome::Send(ClientMsg::Action(
                CommandAction::ResizeSplit {
                    dir: Direction::Up,
                    delta: 0.05,
                },
            )),
            PrefixChordAction::ResizeRight => InputOutcome::Send(ClientMsg::Action(
                CommandAction::ResizeSplit {
                    dir: Direction::Right,
                    delta: 0.05,
                },
            )),
            PrefixChordAction::ToggleZoom => {
                InputOutcome::Send(ClientMsg::Action(CommandAction::ToggleZoom))
            }
            PrefixChordAction::ToggleSyncTyping => {
                InputOutcome::Send(ClientMsg::Action(CommandAction::ToggleSyncTyping))
            }
            PrefixChordAction::TogglePin => {
                InputOutcome::Send(ClientMsg::Action(CommandAction::TogglePin(None)))
            }
            PrefixChordAction::SaveFavorite => {
                self.open_trigger(OverlayTrigger::SaveCurrentFavorite, snap)
            }
            PrefixChordAction::ArchiveTab => {
                InputOutcome::Send(ClientMsg::Action(CommandAction::ArchiveTab(None)))
            }
            PrefixChordAction::ArchiveDrawer => {
                self.open_trigger(OverlayTrigger::ArchiveDrawer, snap)
            }
            PrefixChordAction::WindowSwitcher => {
                self.open_trigger(OverlayTrigger::WindowSwitcher, snap)
            }
            PrefixChordAction::MoveTabToWindow => {
                self.open_trigger(OverlayTrigger::MoveTabToWindow, snap)
            }
            PrefixChordAction::CreateWindow => {
                self.open_trigger(OverlayTrigger::CreateWindow, snap)
            }
            PrefixChordAction::RenameWindow => {
                self.open_trigger(OverlayTrigger::RenameCurrentWindow, snap)
            }
            PrefixChordAction::DeleteWindow => self.trigger_delete_current_window(snap),
            PrefixChordAction::NextWindow => focus_relative_window(snap, 1),
            PrefixChordAction::PrevWindow => focus_relative_window(snap, -1),
            PrefixChordAction::RenameTab => {
                self.open_trigger(OverlayTrigger::RenameCurrentTab, snap)
            }
            PrefixChordAction::NextTab => focus_relative_tab(snap, 1),
            PrefixChordAction::PrevTab => focus_relative_tab(snap, -1),
            PrefixChordAction::FocusFirstTab => {
                if let Some(tab) = snap.and_then(|s| s.tabs.first()) {
                    return InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(
                        tab.id.clone(),
                    )));
                }
                InputOutcome::Redraw
            }
            PrefixChordAction::FocusLastTabIndex => {
                if let Some(tab) = snap.and_then(|s| s.tabs.last()) {
                    return InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(
                        tab.id.clone(),
                    )));
                }
                InputOutcome::Redraw
            }
            PrefixChordAction::ScrollbackMode => self.enter_scrollback_mode(snap, false),
            PrefixChordAction::ScrollbackPageUp => self.enter_scrollback_mode(snap, true),
            PrefixChordAction::Detach => InputOutcome::Detach,
            PrefixChordAction::SendPrefix => {
                if let Some(sid) = snap
                    .filter(|s| !s.focused_split.as_str().is_empty())
                    .map(|s| s.focused_split.clone())
                {
                    let bytes = encode_key_event(key).unwrap_or_else(|| vec![0x00]);
                    return InputOutcome::Send(ClientMsg::InputBytes {
                        split_id: sid,
                        bytes,
                    });
                }
                InputOutcome::Redraw
            }
            PrefixChordAction::NextLayout => {
                InputOutcome::Send(ClientMsg::Action(CommandAction::NextLayout))
            }
            PrefixChordAction::JoinPane => self.open_trigger(OverlayTrigger::JoinPane, snap),
            PrefixChordAction::SendPane => self.open_trigger(OverlayTrigger::SendPane, snap),
            PrefixChordAction::BreakPane => {
                InputOutcome::Send(ClientMsg::Action(CommandAction::BreakPane))
            }
            PrefixChordAction::PathPicker => self.open_trigger(OverlayTrigger::PathPicker, snap),
            PrefixChordAction::CopyCwd => self.copy_focused_cwd(snap),
            PrefixChordAction::FocusLastSplit => {
                InputOutcome::Send(ClientMsg::Action(CommandAction::FocusLastSplit))
            }
        }
    }

    fn copy_focused_cwd(&self, snap: Option<&UiSnapshot>) -> InputOutcome {
        if let Some(cwd) = snap
            .and_then(|s| s.splits.iter().find(|sp| sp.focused))
            .map(|sp| sp.cwd.clone())
            .filter(|c| !c.is_empty())
        {
            InputOutcome::CopyClipboard(cwd)
        } else {
            InputOutcome::Redraw
        }
    }

    fn apply_settings_step(&mut self, row: usize, delta: isize) -> InputOutcome {
        let mut next = self.config.clone();
        match row {
            0 => {
                let themes = Theme::AVAILABLE_NAMES;
                let cur = themes.iter().position(|t| *t == next.theme).unwrap_or(0) as isize;
                let next_idx = (cur + delta).rem_euclid(themes.len() as isize) as usize;
                next.theme = themes[next_idx].to_string();
            }
            1 => {
                let positions = [
                    TabBarPosition::Bottom,
                    TabBarPosition::Top,
                    TabBarPosition::Left,
                    TabBarPosition::Right,
                ];
                let cur = positions
                    .iter()
                    .position(|p| *p == next.tab_bar_position)
                    .unwrap_or(0) as isize;
                let next_idx = (cur + delta).rem_euclid(positions.len() as isize) as usize;
                next.tab_bar_position = positions[next_idx];
            }
            2 => {
                let cur = next.tab_bar_width as isize;
                next.tab_bar_width = (cur + delta * 2).clamp(8, 48) as u16;
            }
            3 => {
                let cur = next.padding.left.max(next.padding.right) as isize;
                let val = if delta > 0 {
                    if cur >= 6 {
                        0
                    } else {
                        (cur + delta) as u16
                    }
                } else if cur == 0 {
                    6
                } else {
                    (cur + delta).max(0) as u16
                };
                next.padding.left = val;
                next.padding.right = val;
            }
            4 => {
                let cur = next.padding.bottom as isize;
                let val = if delta > 0 {
                    if cur >= 4 {
                        0
                    } else {
                        (cur + delta) as u16
                    }
                } else if cur == 0 {
                    4
                } else {
                    (cur + delta).max(0) as u16
                };
                next.padding.bottom = val;
            }
            5 => {
                let modes = [NerdFontsMode::Auto, NerdFontsMode::True, NerdFontsMode::False];
                let cur = modes
                    .iter()
                    .position(|m| *m == next.nerd_fonts)
                    .unwrap_or(0) as isize;
                let next_idx = (cur + delta).rem_euclid(modes.len() as isize) as usize;
                next.nerd_fonts = modes[next_idx];
            }
            6 => {
                next.dim_inactive_splits = !next.dim_inactive_splits;
            }
            7 => {
                next.archive.enabled = !next.archive.enabled;
            }
            8 => {
                next.persistence.restore_on_reboot = !next.persistence.restore_on_reboot;
            }
            9 => {
                next.ssh.enabled = !next.ssh.enabled;
            }
            10 => {
                next.vim_navigator = !next.vim_navigator;
            }
            11 => {
                next.set_titles = !next.set_titles;
            }
            12 => {
                next.use_pane_title = !next.use_pane_title;
            }
            13 => {
                next.confirm_paste_newlines = !next.confirm_paste_newlines;
            }
            14 => {
                next.focus_follows_mouse = !next.focus_follows_mouse;
            }
            _ => return InputOutcome::Redraw,
        }
        self.apply_config(&next);
        InputOutcome::Send(ClientMsg::Action(CommandAction::UpdateConfig(Box::new(
            next,
        ))))
    }

    fn trigger_delete_window(
        &mut self,
        window_id: WindowId,
        window_name: String,
        snap: &UiSnapshot,
    ) -> InputOutcome {
        if snap.windows.len() <= 1 {
            return InputOutcome::Send(ClientMsg::Action(CommandAction::DeleteWindow {
                window: Some(window_id.as_str().to_string()),
                force: false,
            }));
        }
        self.set_overlay(OverlayState::DeleteWindowConfirm {
            window_id,
            window_name,
        });
        InputOutcome::Redraw
    }

    fn trigger_delete_current_window(&mut self, snap: Option<&UiSnapshot>) -> InputOutcome {
        let Some(s) = snap else {
            return InputOutcome::Redraw;
        };
        if let Some(win) = s.windows.iter().find(|w| w.is_current) {
            return self.trigger_delete_window(win.id.clone(), win.name.clone(), s);
        }
        InputOutcome::Redraw
    }

    fn trigger_close_with_guard(&mut self, snap: Option<&UiSnapshot>) -> InputOutcome {
        if let Some(s) = snap {
            let is_single_split = s.splits.len() <= 1;
            let active_pinned = s.tabs.iter().any(|t| t.is_active && t.pinned);
            if is_single_split && active_pinned {
                self.set_overlay(OverlayState::PinnedCloseConfirm);
                return InputOutcome::Redraw;
            }
        }
        InputOutcome::Send(ClientMsg::Action(CommandAction::CloseSplitOrTab {
            force: false,
        }))
    }

    fn enter_scrollback_mode(
        &mut self,
        snap: Option<&UiSnapshot>,
        scroll_page_up: bool,
    ) -> InputOutcome {
        if let Some(sid) = snap
            .filter(|s| !s.tabs.is_empty() && !s.focused_split.as_str().is_empty())
            .map(|s| s.focused_split.clone())
        {
            self.set_overlay(OverlayState::Scrollback(Box::new(ScrollbackState::new(
                sid.clone(),
            ))));
            return InputOutcome::Send(ClientMsg::Scrollback {
                split_id: sid,
                action: ScrollbackAction::Enter { scroll_page_up },
            });
        }
        InputOutcome::Redraw
    }

    fn handle_overlay_key_at(
        &mut self,
        key: KeyEvent,
        snap: Option<&UiSnapshot>,
        now: Instant,
        os_mods: Option<KeyModifiers>,
    ) -> InputOutcome {
        if matches!(self.overlay, OverlayState::Scrollback(_)) {
            return self.handle_scrollback_key(key, snap);
        }

        let is_plain_text_mod =
            !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);

        if key.code == KeyCode::Esc
            || (key.modifiers == KeyModifiers::CONTROL
                && matches!(key.code, KeyCode::Char('c' | 'C')))
        {
            self.clear_quick_switcher_hold_state();
            let prev = std::mem::replace(&mut self.overlay, OverlayState::None);
            if let OverlayState::VisibleScreenSearch {
                return_to_scrollback: Some(sb),
                ..
            } = prev
            {
                if snap.is_some_and(|s| !s.tabs.is_empty() && s.focused_split == sb.split_id) {
                    self.overlay = OverlayState::Scrollback(sb);
                    return InputOutcome::Redraw;
                }
                return InputOutcome::Send(ClientMsg::Scrollback {
                    split_id: sb.split_id,
                    action: ScrollbackAction::Exit,
                });
            }
            return InputOutcome::Redraw;
        }

        let overlay = std::mem::replace(&mut self.overlay, OverlayState::None);
        match overlay {
            OverlayState::None => InputOutcome::None,
            OverlayState::PinnedCloseConfirm => match key.code {
                KeyCode::Enter | KeyCode::Char('y' | 'Y') if is_plain_text_mod => InputOutcome::Send(
                    ClientMsg::Action(CommandAction::CloseSplitOrTab { force: true }),
                ),
                KeyCode::Char('n' | 'N') if is_plain_text_mod => InputOutcome::Redraw,
                _ => {
                    self.overlay = OverlayState::PinnedCloseConfirm;
                    InputOutcome::None
                }
            },
            OverlayState::PasteConfirm {
                split_id,
                text,
                mut scroll,
            } => {
                let vis = self.paste_confirm_visible_lines.max(1);
                let max_scroll = paste_confirm_line_count(&text).saturating_sub(vis);
                let page = vis.saturating_sub(1).max(1);
                let half = (vis / 2).max(1);
                match key.code {
                    KeyCode::Enter | KeyCode::Char('y' | 'Y') if is_plain_text_mod => {
                        InputOutcome::Send(ClientMsg::Paste { split_id, text })
                    }
                    KeyCode::Char('n' | 'N') if is_plain_text_mod => InputOutcome::Redraw,
                    KeyCode::Down => {
                        scroll = scroll.saturating_add(1).min(max_scroll);
                        self.overlay = OverlayState::PasteConfirm {
                            split_id,
                            text,
                            scroll,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::Char('j') if is_plain_text_mod => {
                        scroll = scroll.saturating_add(1).min(max_scroll);
                        self.overlay = OverlayState::PasteConfirm {
                            split_id,
                            text,
                            scroll,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::Up => {
                        scroll = scroll.saturating_sub(1).min(max_scroll);
                        self.overlay = OverlayState::PasteConfirm {
                            split_id,
                            text,
                            scroll,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::Char('k') if is_plain_text_mod => {
                        scroll = scroll.saturating_sub(1).min(max_scroll);
                        self.overlay = OverlayState::PasteConfirm {
                            split_id,
                            text,
                            scroll,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::PageDown => {
                        scroll = scroll.saturating_add(page).min(max_scroll);
                        self.overlay = OverlayState::PasteConfirm {
                            split_id,
                            text,
                            scroll,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::Char(' ') if is_plain_text_mod => {
                        scroll = scroll.saturating_add(page).min(max_scroll);
                        self.overlay = OverlayState::PasteConfirm {
                            split_id,
                            text,
                            scroll,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::Char('f' | 'F') if key.modifiers == KeyModifiers::CONTROL => {
                        scroll = scroll.saturating_add(page).min(max_scroll);
                        self.overlay = OverlayState::PasteConfirm {
                            split_id,
                            text,
                            scroll,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::PageUp => {
                        scroll = scroll.saturating_sub(page).min(max_scroll);
                        self.overlay = OverlayState::PasteConfirm {
                            split_id,
                            text,
                            scroll,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::Char('b' | 'B') if key.modifiers == KeyModifiers::CONTROL => {
                        scroll = scroll.saturating_sub(page).min(max_scroll);
                        self.overlay = OverlayState::PasteConfirm {
                            split_id,
                            text,
                            scroll,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::Char('d' | 'D') if key.modifiers == KeyModifiers::CONTROL => {
                        scroll = scroll.saturating_add(half).min(max_scroll);
                        self.overlay = OverlayState::PasteConfirm {
                            split_id,
                            text,
                            scroll,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::Char('u' | 'U') if key.modifiers == KeyModifiers::CONTROL => {
                        scroll = scroll.saturating_sub(half).min(max_scroll);
                        self.overlay = OverlayState::PasteConfirm {
                            split_id,
                            text,
                            scroll,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::Home => {
                        self.overlay = OverlayState::PasteConfirm {
                            split_id,
                            text,
                            scroll: 0,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::Char('g') if is_plain_text_mod => {
                        self.overlay = OverlayState::PasteConfirm {
                            split_id,
                            text,
                            scroll: 0,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::End => {
                        self.overlay = OverlayState::PasteConfirm {
                            split_id,
                            text,
                            scroll: max_scroll,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::Char('G') if is_plain_text_mod => {
                        self.overlay = OverlayState::PasteConfirm {
                            split_id,
                            text,
                            scroll: max_scroll,
                        };
                        InputOutcome::Redraw
                    }
                    _ => {
                        self.overlay = OverlayState::PasteConfirm {
                            split_id,
                            text,
                            scroll: scroll.min(max_scroll),
                        };
                        InputOutcome::None
                    }
                }
            }
            OverlayState::DeleteWindowConfirm {
                window_id,
                window_name,
            } => match key.code {
                KeyCode::Enter | KeyCode::Char('y' | 'Y') if is_plain_text_mod => InputOutcome::Send(
                    ClientMsg::Action(CommandAction::DeleteWindow {
                        window: Some(window_id.as_str().to_string()),
                        force: true,
                    }),
                ),
                KeyCode::Char('n' | 'N') if is_plain_text_mod => InputOutcome::Redraw,
                _ => {
                    self.overlay = OverlayState::DeleteWindowConfirm {
                        window_id,
                        window_name,
                    };
                    InputOutcome::None
                }
            },
            OverlayState::SetupKeysConfirm {
                terminal,
                config_path,
                missing,
                file_exists,
            } => match key.code {
                KeyCode::Enter | KeyCode::Char('y' | 'Y') if is_plain_text_mod => {
                    InputOutcome::ApplySetupKeys {
                        terminal,
                        config_path,
                    }
                }
                KeyCode::Char('n' | 'N') if is_plain_text_mod => InputOutcome::Redraw,
                KeyCode::Char('s' | 'S') if is_plain_text_mod => {
                    InputOutcome::SkipSetupKeysVersion { terminal }
                }
                _ => {
                    self.overlay = OverlayState::SetupKeysConfirm {
                        terminal,
                        config_path,
                        missing,
                        file_exists,
                    };
                    InputOutcome::None
                }
            },
            OverlayState::TextPrompt { kind, mut input } => match key.code {
                KeyCode::Enter => {
                    let trimmed = input.as_str().trim();
                    match kind {
                        PromptKind::RenameTab(tid) => {
                            InputOutcome::Send(ClientMsg::Action(CommandAction::RenameTab {
                                tab_id: tid,
                                title: Some(input.text),
                            }))
                        }
                        PromptKind::SaveFavorite(tid) => {
                            if trimmed.is_empty() {
                                self.overlay = OverlayState::TextPrompt {
                                    kind: PromptKind::SaveFavorite(tid),
                                    input,
                                };
                                InputOutcome::Redraw
                            } else {
                                InputOutcome::Send(ClientMsg::Action(CommandAction::SaveFavorite {
                                    tab_id: Some(tid),
                                    name: trimmed.to_string(),
                                }))
                            }
                        }
                        PromptKind::RenameFavorite { id, current_name } => {
                            if trimmed.is_empty() {
                                self.overlay = OverlayState::TextPrompt {
                                    kind: PromptKind::RenameFavorite { id, current_name },
                                    input,
                                };
                                InputOutcome::Redraw
                            } else {
                                InputOutcome::Send(ClientMsg::Action(
                                    CommandAction::RenameFavorite {
                                        favorite_id: id,
                                        new_name: trimmed.to_string(),
                                    },
                                ))
                            }
                        }
                        PromptKind::CreateWindow => {
                            if trimmed.is_empty() {
                                self.overlay = OverlayState::TextPrompt {
                                    kind: PromptKind::CreateWindow,
                                    input,
                                };
                                InputOutcome::Redraw
                            } else {
                                InputOutcome::Send(ClientMsg::Action(
                                    CommandAction::CreateWindow {
                                        name: trimmed.to_string(),
                                    },
                                ))
                            }
                        }
                        PromptKind::RenameWindow { id, current_name } => {
                            if trimmed.is_empty() {
                                self.overlay = OverlayState::TextPrompt {
                                    kind: PromptKind::RenameWindow { id, current_name },
                                    input,
                                };
                                InputOutcome::Redraw
                            } else {
                                InputOutcome::Send(ClientMsg::Action(
                                    CommandAction::RenameWindow {
                                        window: Some(id.as_str().to_string()),
                                        new_name: trimmed.to_string(),
                                    },
                                ))
                            }
                        }
                    }
                }
                _ => {
                    let outcome = match input.handle_key(key, true) {
                        TextInputOutcome::Edited | TextInputOutcome::Moved => InputOutcome::Redraw,
                        TextInputOutcome::Unhandled => InputOutcome::None,
                    };
                    self.overlay = OverlayState::TextPrompt { kind, input };
                    outcome
                }
            },
            OverlayState::RecentTabSwitcher {
                mut selected,
                mut hold_cycling,
            } => {
                let Some(s) = snap else {
                    return InputOutcome::Redraw;
                };
                let tabs = recent_tab_list(s);
                selected = selected.min(tabs.len().saturating_sub(1));
                let eff_mods = effective_key_modifiers(&key);
                let matched_forward = self.keys.quick_switcher.iter().find(|k| k.matches(&key));
                let matched_backward = self
                    .keys
                    .quick_switcher
                    .iter()
                    .find(|k| combo_matches_backward(k, &key, hold_cycling));

                if matched_forward.is_some() || matched_backward.is_some() {
                    let forward = matched_forward.is_some();
                    if let Some(cm) = matched_forward
                        .or(matched_backward)
                        .map(|c| c.modifiers & !KeyModifiers::SHIFT)
                        .filter(|m| !m.is_empty())
                    {
                        self.quick_switcher_cycle_mods = Some(cm);
                        hold_cycling = true;
                    }
                    if !tabs.is_empty() {
                        selected = if forward {
                            (selected + 1) % tabs.len()
                        } else if selected == 0 {
                            tabs.len() - 1
                        } else {
                            selected - 1
                        };
                    }
                    if hold_cycling {
                        if let (Some(cm), Some(held)) = (self.quick_switcher_cycle_mods, os_mods) {
                            if held.contains(cm) {
                                self.quick_switcher_poll_at = Some(now + Duration::from_millis(16));
                            } else {
                                self.overlay = OverlayState::RecentTabSwitcher {
                                    selected,
                                    hold_cycling,
                                };
                                return self.commit_recent_tab_switcher(snap);
                            }
                        }
                    }
                    self.overlay = OverlayState::RecentTabSwitcher {
                        selected,
                        hold_cycling,
                    };
                    return InputOutcome::Redraw;
                }

                let plain_or_shift = !eff_mods.intersects(
                    KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                );
                match key.code {
                    KeyCode::Tab | KeyCode::Char('p') if plain_or_shift => {
                        if !tabs.is_empty() {
                            selected = (selected + 1) % tabs.len();
                        }
                        self.overlay = OverlayState::RecentTabSwitcher {
                            selected,
                            hold_cycling,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::BackTab | KeyCode::Char('P') if plain_or_shift => {
                        if !tabs.is_empty() {
                            selected = if selected == 0 {
                                tabs.len() - 1
                            } else {
                                selected - 1
                            };
                        }
                        self.overlay = OverlayState::RecentTabSwitcher {
                            selected,
                            hold_cycling,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::Down => {
                        if !tabs.is_empty() {
                            selected = (selected + 1).min(tabs.len() - 1);
                        }
                        self.overlay = OverlayState::RecentTabSwitcher {
                            selected,
                            hold_cycling,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::Char('j') if eff_mods == KeyModifiers::NONE => {
                        if !tabs.is_empty() {
                            selected = (selected + 1).min(tabs.len() - 1);
                        }
                        self.overlay = OverlayState::RecentTabSwitcher {
                            selected,
                            hold_cycling,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::Up => {
                        selected = selected.saturating_sub(1);
                        self.overlay = OverlayState::RecentTabSwitcher {
                            selected,
                            hold_cycling,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::Char('k') if eff_mods == KeyModifiers::NONE => {
                        selected = selected.saturating_sub(1);
                        self.overlay = OverlayState::RecentTabSwitcher {
                            selected,
                            hold_cycling,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::Char(c @ '1'..='9') if eff_mods == KeyModifiers::NONE => {
                        let idx = (c as usize) - ('1' as usize);
                        if let Some(tab) = tabs.get(idx) {
                            self.clear_quick_switcher_hold_state();
                            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(
                                tab.id.clone(),
                            )))
                        } else {
                            self.overlay = OverlayState::RecentTabSwitcher {
                                selected,
                                hold_cycling,
                            };
                            InputOutcome::None
                        }
                    }
                    KeyCode::Enter => {
                        self.clear_quick_switcher_hold_state();
                        if let Some(tab) = tabs.get(selected) {
                            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(
                                tab.id.clone(),
                            )))
                        } else {
                            InputOutcome::Redraw
                        }
                    }
                    _ => {
                        self.overlay = OverlayState::RecentTabSwitcher {
                            selected,
                            hold_cycling,
                        };
                        InputOutcome::None
                    }
                }
            }
            OverlayState::SshPicker {
                mut query,
                mut selected,
            } => {
                let Some(s) = snap else {
                    return InputOutcome::Redraw;
                };
                let hosts = filter_ssh_hosts(s, query.as_str());
                selected = selected.min(hosts.len().saturating_sub(1));
                match key.code {
                    KeyCode::Down => {
                        if !hosts.is_empty() {
                            selected = (selected + 1).min(hosts.len() - 1);
                        }
                        self.overlay = OverlayState::SshPicker { query, selected };
                        InputOutcome::Redraw
                    }
                    KeyCode::Up => {
                        selected = selected.saturating_sub(1);
                        self.overlay = OverlayState::SshPicker { query, selected };
                        InputOutcome::Redraw
                    }
                    KeyCode::Enter => {
                        if let Some(host) = hosts.get(selected) {
                            InputOutcome::Send(ClientMsg::Action(CommandAction::LaunchSsh {
                                alias: (*host).to_string(),
                            }))
                        } else {
                            InputOutcome::Redraw
                        }
                    }
                    _ => match query.handle_key(key, true) {
                        TextInputOutcome::Edited => {
                            self.overlay = OverlayState::SshPicker { query, selected: 0 };
                            InputOutcome::Redraw
                        }
                        TextInputOutcome::Moved => {
                            self.overlay = OverlayState::SshPicker { query, selected };
                            InputOutcome::Redraw
                        }
                        TextInputOutcome::Unhandled => {
                            self.overlay = OverlayState::SshPicker { query, selected };
                            InputOutcome::None
                        }
                    },
                }
            }
            OverlayState::FavoriteManager {
                mut query,
                mut selected,
            } => {
                let Some(s) = snap else {
                    return InputOutcome::Redraw;
                };
                let favs = filter_favorites(s, query.as_str());
                selected = selected.min(favs.len().saturating_sub(1));
                match key.code {
                    KeyCode::Down => {
                        if !favs.is_empty() {
                            selected = (selected + 1).min(favs.len() - 1);
                        }
                        self.overlay = OverlayState::FavoriteManager { query, selected };
                        InputOutcome::Redraw
                    }
                    KeyCode::Up => {
                        selected = selected.saturating_sub(1);
                        self.overlay = OverlayState::FavoriteManager { query, selected };
                        InputOutcome::Redraw
                    }
                    KeyCode::Enter => {
                        if let Some(fav) = favs.get(selected) {
                            InputOutcome::Send(ClientMsg::Action(CommandAction::SpawnFavorite(
                                fav.id.clone(),
                            )))
                        } else {
                            InputOutcome::Redraw
                        }
                    }
                    KeyCode::Char('n' | 'N') if key.modifiers == KeyModifiers::CONTROL => {
                        if !s.active_tab.as_str().is_empty() {
                            self.set_overlay(OverlayState::TextPrompt {
                                kind: PromptKind::SaveFavorite(s.active_tab.clone()),
                                input: TextInput::new(query.text),
                            });
                        } else {
                            self.overlay = OverlayState::FavoriteManager { query, selected };
                        }
                        InputOutcome::Redraw
                    }
                    KeyCode::Char('r' | 'R') if key.modifiers == KeyModifiers::CONTROL => {
                        if let Some(fav) = favs.get(selected) {
                            let id = fav.id.clone();
                            let name = fav.name.clone();
                            self.set_overlay(OverlayState::TextPrompt {
                                kind: PromptKind::RenameFavorite {
                                    id,
                                    current_name: name.clone(),
                                },
                                input: TextInput::new(name),
                            });
                        } else {
                            self.overlay = OverlayState::FavoriteManager { query, selected };
                        }
                        InputOutcome::Redraw
                    }
                    KeyCode::Delete | KeyCode::Char('d' | 'D')
                        if (key.code == KeyCode::Delete && key.modifiers.is_empty())
                            || key.modifiers == KeyModifiers::CONTROL =>
                    {
                        if let Some(fav) = favs.get(selected) {
                            let fid = fav.id.clone();
                            self.overlay = OverlayState::FavoriteManager {
                                query,
                                selected: selected.saturating_sub(1),
                            };
                            InputOutcome::Send(ClientMsg::Action(CommandAction::DeleteFavorite(
                                fid,
                            )))
                        } else {
                            self.overlay = OverlayState::FavoriteManager { query, selected };
                            InputOutcome::Redraw
                        }
                    }
                    _ => match query.handle_key(key, false) {
                        TextInputOutcome::Edited => {
                            self.overlay = OverlayState::FavoriteManager { query, selected: 0 };
                            InputOutcome::Redraw
                        }
                        TextInputOutcome::Moved => {
                            self.overlay = OverlayState::FavoriteManager { query, selected };
                            InputOutcome::Redraw
                        }
                        TextInputOutcome::Unhandled => {
                            self.overlay = OverlayState::FavoriteManager { query, selected };
                            InputOutcome::None
                        }
                    },
                }
            }
            OverlayState::Settings { mut selected } => {
                selected = selected.min(SETTINGS_ROW_COUNT.saturating_sub(1));
                match key.code {
                    KeyCode::Up | KeyCode::Char('k') if is_plain_text_mod => {
                        selected = selected.saturating_sub(1);
                        self.overlay = OverlayState::Settings { selected };
                        InputOutcome::Redraw
                    }
                    KeyCode::Down | KeyCode::Char('j') if is_plain_text_mod => {
                        selected = (selected + 1).min(SETTINGS_ROW_COUNT.saturating_sub(1));
                        self.overlay = OverlayState::Settings { selected };
                        InputOutcome::Redraw
                    }
                    KeyCode::Char('o' | 'O') if is_plain_text_mod => {
                        InputOutcome::Send(ClientMsg::Action(CommandAction::OpenConfigFile))
                    }
                    KeyCode::Left | KeyCode::Char('h') if is_plain_text_mod => {
                        self.overlay = OverlayState::Settings { selected };
                        if selected == SETTINGS_ROW_COUNT - 1 {
                            InputOutcome::Redraw
                        } else {
                            self.apply_settings_step(selected, -1)
                        }
                    }
                    KeyCode::Right | KeyCode::Char('l') if is_plain_text_mod => {
                        self.overlay = OverlayState::Settings { selected };
                        if selected == SETTINGS_ROW_COUNT - 1 {
                            InputOutcome::Redraw
                        } else {
                            self.apply_settings_step(selected, 1)
                        }
                    }
                    KeyCode::Enter | KeyCode::Char(' ') => {
                        if selected == SETTINGS_ROW_COUNT - 1 {
                            InputOutcome::Send(ClientMsg::Action(CommandAction::OpenConfigFile))
                        } else {
                            self.overlay = OverlayState::Settings { selected };
                            self.apply_settings_step(selected, 1)
                        }
                    }
                    _ => {
                        self.overlay = OverlayState::Settings { selected };
                        InputOutcome::None
                    }
                }
            }
            OverlayState::CommandPalette {
                mut query,
                mut selected,
            } => {
                let entries = filter_palette_entries(query.as_str());
                selected = selected.min(entries.len().saturating_sub(1));
                match key.code {
                    KeyCode::Down => {
                        if !entries.is_empty() {
                            selected = (selected + 1).min(entries.len() - 1);
                        }
                        self.overlay = OverlayState::CommandPalette { query, selected };
                        InputOutcome::Redraw
                    }
                    KeyCode::Up => {
                        selected = selected.saturating_sub(1);
                        self.overlay = OverlayState::CommandPalette { query, selected };
                        InputOutcome::Redraw
                    }
                    KeyCode::Enter => {
                        if let Some(entry) = entries.get(selected) {
                            match &entry.action {
                                PaletteAction::Command(cmd) => {
                                    InputOutcome::Send(ClientMsg::Action(cmd.clone()))
                                }
                                PaletteAction::FocusRelativeTab(delta) => {
                                    focus_relative_tab(snap, *delta)
                                }
                                PaletteAction::FocusRelativeWindow(delta) => {
                                    focus_relative_window(snap, *delta)
                                }
                                PaletteAction::CloseWithGuard => {
                                    self.trigger_close_with_guard(snap)
                                }
                                PaletteAction::CopyCwd => self.copy_focused_cwd(snap),
                                PaletteAction::Detach => InputOutcome::Detach,
                                PaletteAction::Shutdown => InputOutcome::Shutdown,
                                PaletteAction::OpenOverlay(trigger) => {
                                    self.open_trigger(*trigger, snap)
                                }
                            }
                        } else {
                            InputOutcome::Redraw
                        }
                    }
                    _ => match query.handle_key(key, true) {
                        TextInputOutcome::Edited => {
                            self.overlay = OverlayState::CommandPalette { query, selected: 0 };
                            InputOutcome::Redraw
                        }
                        TextInputOutcome::Moved => {
                            self.overlay = OverlayState::CommandPalette { query, selected };
                            InputOutcome::Redraw
                        }
                        TextInputOutcome::Unhandled => {
                            self.overlay = OverlayState::CommandPalette { query, selected };
                            InputOutcome::None
                        }
                    },
                }
            }
            OverlayState::ArchiveDrawer {
                mut query,
                mut selected,
            } => {
                let Some(s) = snap else {
                    return InputOutcome::Redraw;
                };
                let items = filter_archived_tabs(s, query.as_str());
                selected = selected.min(items.len().saturating_sub(1));
                match key.code {
                    KeyCode::Down => {
                        if !items.is_empty() {
                            selected = (selected + 1).min(items.len() - 1);
                        }
                        self.overlay = OverlayState::ArchiveDrawer { query, selected };
                        InputOutcome::Redraw
                    }
                    KeyCode::Up => {
                        selected = selected.saturating_sub(1);
                        self.overlay = OverlayState::ArchiveDrawer { query, selected };
                        InputOutcome::Redraw
                    }
                    KeyCode::Enter => {
                        if let Some((arch, _)) = items.get(selected) {
                            InputOutcome::Send(ClientMsg::Action(CommandAction::RestoreTab(
                                arch.id.clone(),
                            )))
                        } else {
                            InputOutcome::Redraw
                        }
                    }
                    KeyCode::Delete if key.modifiers.is_empty() => {
                        if let Some((arch, _)) = items.get(selected) {
                            self.overlay = OverlayState::ArchiveDrawer {
                                query,
                                selected: selected.saturating_sub(1),
                            };
                            InputOutcome::Send(ClientMsg::Action(CommandAction::DeleteArchivedTab(
                                arch.id.clone(),
                            )))
                        } else {
                            self.overlay = OverlayState::ArchiveDrawer { query, selected };
                            InputOutcome::Redraw
                        }
                    }
                    KeyCode::Char('d' | 'D') if key.modifiers == KeyModifiers::CONTROL => {
                        if let Some((arch, _)) = items.get(selected) {
                            self.overlay = OverlayState::ArchiveDrawer {
                                query,
                                selected: selected.saturating_sub(1),
                            };
                            InputOutcome::Send(ClientMsg::Action(CommandAction::DeleteArchivedTab(
                                arch.id.clone(),
                            )))
                        } else {
                            self.overlay = OverlayState::ArchiveDrawer { query, selected };
                            InputOutcome::Redraw
                        }
                    }
                    _ => match query.handle_key(key, false) {
                        TextInputOutcome::Edited => {
                            self.overlay = OverlayState::ArchiveDrawer { query, selected: 0 };
                            InputOutcome::Redraw
                        }
                        TextInputOutcome::Moved => {
                            self.overlay = OverlayState::ArchiveDrawer { query, selected };
                            InputOutcome::Redraw
                        }
                        TextInputOutcome::Unhandled => {
                            self.overlay = OverlayState::ArchiveDrawer { query, selected };
                            InputOutcome::None
                        }
                    },
                }
            }
            OverlayState::WindowSwitcher {
                mut query,
                mut selected,
            } => {
                let Some(s) = snap else {
                    return InputOutcome::Redraw;
                };
                let entries = filter_window_switcher(s, query.as_str());
                selected = selected.min(entries.len().saturating_sub(1));
                match key.code {
                    KeyCode::Down => {
                        if !entries.is_empty() {
                            selected = (selected + 1).min(entries.len() - 1);
                        }
                        self.overlay = OverlayState::WindowSwitcher { query, selected };
                        InputOutcome::Redraw
                    }
                    KeyCode::Up => {
                        selected = selected.saturating_sub(1);
                        self.overlay = OverlayState::WindowSwitcher { query, selected };
                        InputOutcome::Redraw
                    }
                    KeyCode::Enter => {
                        let trimmed = query.as_str().trim();
                        match entries.get(selected) {
                            Some(WindowSwitcherEntry::Window(w)) => {
                                InputOutcome::Send(ClientMsg::Action(
                                    CommandAction::SwitchOrCreateWindow(w.name.clone()),
                                ))
                            }
                            Some(WindowSwitcherEntry::Tab { tab, .. }) => {
                                InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(
                                    tab.id.clone(),
                                )))
                            }
                            None => {
                                if !trimmed.is_empty() {
                                    InputOutcome::Send(ClientMsg::Action(
                                        CommandAction::SwitchOrCreateWindow(trimmed.to_string()),
                                    ))
                                } else {
                                    InputOutcome::Redraw
                                }
                            }
                        }
                    }
                    KeyCode::Char('n' | 'N') if key.modifiers == KeyModifiers::CONTROL => {
                        self.set_overlay(OverlayState::TextPrompt {
                            kind: PromptKind::CreateWindow,
                            input: TextInput::new(query.text),
                        });
                        InputOutcome::Redraw
                    }
                    KeyCode::Char('r' | 'R') if key.modifiers == KeyModifiers::CONTROL => {
                        match entries.get(selected) {
                            Some(WindowSwitcherEntry::Window(w)) => {
                                let wid = w.id.clone();
                                let wname = w.name.clone();
                                self.set_overlay(OverlayState::TextPrompt {
                                    kind: PromptKind::RenameWindow {
                                        id: wid,
                                        current_name: wname.clone(),
                                    },
                                    input: TextInput::new(wname),
                                });
                            }
                            Some(WindowSwitcherEntry::Tab { tab, .. }) => {
                                self.set_overlay(OverlayState::TextPrompt {
                                    kind: PromptKind::RenameTab(tab.id.clone()),
                                    input: TextInput::new(tab.title.clone()),
                                });
                            }
                            None => {
                                self.overlay = OverlayState::WindowSwitcher { query, selected };
                            }
                        }
                        InputOutcome::Redraw
                    }
                    KeyCode::Delete | KeyCode::Char('d' | 'D')
                        if (key.code == KeyCode::Delete && key.modifiers.is_empty())
                            || key.modifiers == KeyModifiers::CONTROL =>
                    {
                        if let Some(WindowSwitcherEntry::Window(w)) = entries.get(selected) {
                            let wid = w.id.clone();
                            let wname = w.name.clone();
                            self.trigger_delete_window(wid, wname, s)
                        } else {
                            self.overlay = OverlayState::WindowSwitcher { query, selected };
                            InputOutcome::Redraw
                        }
                    }
                    _ => match query.handle_key(key, false) {
                        TextInputOutcome::Edited => {
                            self.overlay = OverlayState::WindowSwitcher { query, selected: 0 };
                            InputOutcome::Redraw
                        }
                        TextInputOutcome::Moved => {
                            self.overlay = OverlayState::WindowSwitcher { query, selected };
                            InputOutcome::Redraw
                        }
                        TextInputOutcome::Unhandled => {
                            self.overlay = OverlayState::WindowSwitcher { query, selected };
                            InputOutcome::None
                        }
                    },
                }
            }
            OverlayState::MoveTabPicker {
                mut query,
                mut selected,
            } => {
                let Some(s) = snap else {
                    return InputOutcome::Redraw;
                };
                let filtered = filter_move_tab_windows(s, query.as_str());
                selected = selected.min(filtered.len().saturating_sub(1));
                match key.code {
                    KeyCode::Down => {
                        if !filtered.is_empty() {
                            selected = (selected + 1).min(filtered.len() - 1);
                        }
                        self.overlay = OverlayState::MoveTabPicker { query, selected };
                        InputOutcome::Redraw
                    }
                    KeyCode::Up => {
                        selected = selected.saturating_sub(1);
                        self.overlay = OverlayState::MoveTabPicker { query, selected };
                        InputOutcome::Redraw
                    }
                    KeyCode::Enter => {
                        let follow = key.modifiers.contains(KeyModifiers::SHIFT);
                        let trimmed = query.as_str().trim();
                        let target = if !trimmed.is_empty()
                            && s.windows.iter().all(|w| w.name != trimmed)
                        {
                            Some(trimmed.to_string())
                        } else {
                            filtered.get(selected).map(|w| w.name.clone())
                        };
                        if let Some(target_window) = target {
                            InputOutcome::Send(ClientMsg::Action(CommandAction::MoveTabToWindow {
                                tab_id: None,
                                target_window,
                                follow,
                            }))
                        } else {
                            self.overlay = OverlayState::MoveTabPicker { query, selected };
                            InputOutcome::Redraw
                        }
                    }
                    _ => match query.handle_key(key, false) {
                        TextInputOutcome::Edited => {
                            self.overlay = OverlayState::MoveTabPicker { query, selected: 0 };
                            InputOutcome::Redraw
                        }
                        TextInputOutcome::Moved => {
                            self.overlay = OverlayState::MoveTabPicker { query, selected };
                            InputOutcome::Redraw
                        }
                        TextInputOutcome::Unhandled => {
                            self.overlay = OverlayState::MoveTabPicker { query, selected };
                            InputOutcome::None
                        }
                    },
                }
            }
            OverlayState::PanePicker {
                mode,
                mut query,
                mut selected,
                mut axis,
            } => {
                let Some(s) = snap else {
                    return InputOutcome::Redraw;
                };
                let tabs = filter_pane_picker_tabs(s, query.as_str());
                selected = selected.min(tabs.len().saturating_sub(1));
                match key.code {
                    KeyCode::Down => {
                        if !tabs.is_empty() {
                            selected = (selected + 1).min(tabs.len() - 1);
                        }
                        self.overlay = OverlayState::PanePicker {
                            mode,
                            query,
                            selected,
                            axis,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::Up => {
                        selected = selected.saturating_sub(1);
                        self.overlay = OverlayState::PanePicker {
                            mode,
                            query,
                            selected,
                            axis,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::Tab => {
                        axis = match axis {
                            Axis::Horizontal => Axis::Vertical,
                            Axis::Vertical => Axis::Horizontal,
                        };
                        self.overlay = OverlayState::PanePicker {
                            mode,
                            query,
                            selected,
                            axis,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::Enter => {
                        if let Some(tab) = tabs.get(selected) {
                            let tid = tab.id.clone();
                            match mode {
                                PaneTransferMode::Join => {
                                    InputOutcome::Send(ClientMsg::Action(CommandAction::JoinPane {
                                        source_tab: tid,
                                        source_split: None,
                                        axis,
                                    }))
                                }
                                PaneTransferMode::Send => {
                                    InputOutcome::Send(ClientMsg::Action(CommandAction::SendPane {
                                        target_tab: tid,
                                        axis,
                                    }))
                                }
                            }
                        } else {
                            InputOutcome::Redraw
                        }
                    }
                    _ => match query.handle_key(key, true) {
                        TextInputOutcome::Edited => {
                            self.overlay = OverlayState::PanePicker {
                                mode,
                                query,
                                selected: 0,
                                axis,
                            };
                            InputOutcome::Redraw
                        }
                        TextInputOutcome::Moved => {
                            self.overlay = OverlayState::PanePicker {
                                mode,
                                query,
                                selected,
                                axis,
                            };
                            InputOutcome::Redraw
                        }
                        TextInputOutcome::Unhandled => {
                            self.overlay = OverlayState::PanePicker {
                                mode,
                                query,
                                selected,
                                axis,
                            };
                            InputOutcome::None
                        }
                    },
                }
            }
            OverlayState::PathPicker {
                split_id,
                mut query,
                items,
                mut selected,
                loading,
            } => {
                let filtered = filter_extracted_items(&items, query.as_str());
                selected = selected.min(filtered.len().saturating_sub(1));
                match key.code {
                    KeyCode::Down => {
                        if !filtered.is_empty() {
                            selected = (selected + 1).min(filtered.len() - 1);
                        }
                        self.overlay = OverlayState::PathPicker {
                            split_id,
                            query,
                            items,
                            selected,
                            loading,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::Up => {
                        selected = selected.saturating_sub(1);
                        self.overlay = OverlayState::PathPicker {
                            split_id,
                            query,
                            items,
                            selected,
                            loading,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::PageDown => {
                        if !filtered.is_empty() {
                            selected = (selected + 8).min(filtered.len() - 1);
                        }
                        self.overlay = OverlayState::PathPicker {
                            split_id,
                            query,
                            items,
                            selected,
                            loading,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::PageUp => {
                        selected = selected.saturating_sub(8);
                        self.overlay = OverlayState::PathPicker {
                            split_id,
                            query,
                            items,
                            selected,
                            loading,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::Enter => {
                        if let Some(item) = filtered.get(selected) {
                            match item.kind {
                                ExtractedItemKind::Url => InputOutcome::OpenUrl(item.target.clone()),
                                ExtractedItemKind::FilePath => {
                                    InputOutcome::Send(ClientMsg::Action(
                                        CommandAction::OpenPathInEditor {
                                            path: item.target.clone(),
                                            line: item.line,
                                        },
                                    ))
                                }
                            }
                        } else {
                            InputOutcome::Redraw
                        }
                    }
                    KeyCode::Char('y' | 'Y') if key.modifiers == KeyModifiers::CONTROL => {
                        if let Some(item) = filtered.get(selected) {
                            InputOutcome::CopyClipboard(item.display.clone())
                        } else {
                            InputOutcome::Redraw
                        }
                    }
                    KeyCode::Tab => {
                        if let Some(item) = filtered.get(selected) {
                            InputOutcome::Send(ClientMsg::Paste {
                                split_id,
                                text: item.display.clone(),
                            })
                        } else {
                            InputOutcome::Redraw
                        }
                    }
                    _ => match query.handle_key(key, true) {
                        TextInputOutcome::Edited => {
                            self.overlay = OverlayState::PathPicker {
                                split_id,
                                query,
                                items,
                                selected: 0,
                                loading,
                            };
                            InputOutcome::Redraw
                        }
                        TextInputOutcome::Moved => {
                            self.overlay = OverlayState::PathPicker {
                                split_id,
                                query,
                                items,
                                selected,
                                loading,
                            };
                            InputOutcome::Redraw
                        }
                        TextInputOutcome::Unhandled => {
                            self.overlay = OverlayState::PathPicker {
                                split_id,
                                query,
                                items,
                                selected,
                                loading,
                            };
                            InputOutcome::None
                        }
                    },
                }
            }
            OverlayState::KeyBindings {
                mut query,
                mut selected,
            } => {
                let items = filter_key_bindings(&self.config, query.as_str());
                selected = selected.min(items.len().saturating_sub(1));
                match key.code {
                    KeyCode::Down => {
                        if !items.is_empty() {
                            selected = (selected + 1).min(items.len() - 1);
                        }
                        self.overlay = OverlayState::KeyBindings { query, selected };
                        InputOutcome::Redraw
                    }
                    KeyCode::Up => {
                        selected = selected.saturating_sub(1);
                        self.overlay = OverlayState::KeyBindings { query, selected };
                        InputOutcome::Redraw
                    }
                    KeyCode::PageDown => {
                        if !items.is_empty() {
                            selected = (selected + 8).min(items.len() - 1);
                        }
                        self.overlay = OverlayState::KeyBindings { query, selected };
                        InputOutcome::Redraw
                    }
                    KeyCode::PageUp => {
                        selected = selected.saturating_sub(8);
                        self.overlay = OverlayState::KeyBindings { query, selected };
                        InputOutcome::Redraw
                    }
                    _ => match query.handle_key(key, true) {
                        TextInputOutcome::Edited => {
                            self.overlay = OverlayState::KeyBindings { query, selected: 0 };
                            InputOutcome::Redraw
                        }
                        TextInputOutcome::Moved => {
                            self.overlay = OverlayState::KeyBindings { query, selected };
                            InputOutcome::Redraw
                        }
                        TextInputOutcome::Unhandled => {
                            self.overlay = OverlayState::KeyBindings { query, selected };
                            InputOutcome::None
                        }
                    },
                }
            }
            OverlayState::GlobalSearch {
                mut query,
                mut hits,
                mut selected,
                mut loading,
            } => {
                selected = selected.min(hits.len().saturating_sub(1));
                match key.code {
                    KeyCode::Down => {
                        if !hits.is_empty() {
                            selected = (selected + 1).min(hits.len() - 1);
                        }
                        self.overlay = OverlayState::GlobalSearch {
                            query,
                            hits,
                            selected,
                            loading,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::Char('n' | 'N') if key.modifiers == KeyModifiers::CONTROL => {
                        if !hits.is_empty() {
                            selected = (selected + 1).min(hits.len() - 1);
                        }
                        self.overlay = OverlayState::GlobalSearch {
                            query,
                            hits,
                            selected,
                            loading,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::Up => {
                        selected = selected.saturating_sub(1);
                        self.overlay = OverlayState::GlobalSearch {
                            query,
                            hits,
                            selected,
                            loading,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::Char('p' | 'P') if key.modifiers == KeyModifiers::CONTROL => {
                        selected = selected.saturating_sub(1);
                        self.overlay = OverlayState::GlobalSearch {
                            query,
                            hits,
                            selected,
                            loading,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::PageDown => {
                        if !hits.is_empty() {
                            selected = (selected + 8).min(hits.len() - 1);
                        }
                        self.overlay = OverlayState::GlobalSearch {
                            query,
                            hits,
                            selected,
                            loading,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::PageUp => {
                        selected = selected.saturating_sub(8);
                        self.overlay = OverlayState::GlobalSearch {
                            query,
                            hits,
                            selected,
                            loading,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::Enter => {
                        if let Some(hit) = hits.get(selected) {
                            let same_tab = hit.is_current_window
                                && snap.is_some_and(|s| s.active_tab == hit.tab_id);
                            if same_tab {
                                InputOutcome::Send(ClientMsg::Action(CommandAction::FocusSplit(
                                    hit.split_id.clone(),
                                )))
                            } else {
                                InputOutcome::SendMany(vec![
                                    ClientMsg::Action(CommandAction::FocusTab(hit.tab_id.clone())),
                                    ClientMsg::Action(CommandAction::FocusSplit(
                                        hit.split_id.clone(),
                                    )),
                                ])
                            }
                        } else {
                            self.overlay = OverlayState::GlobalSearch {
                                query,
                                hits,
                                selected,
                                loading,
                            };
                            InputOutcome::Redraw
                        }
                    }
                    _ => match query.handle_key(key, true) {
                        TextInputOutcome::Edited => {
                            if query.is_empty() {
                                hits.clear();
                                loading = false;
                                self.overlay = OverlayState::GlobalSearch {
                                    query,
                                    hits,
                                    selected: 0,
                                    loading,
                                };
                                InputOutcome::Redraw
                            } else {
                                let q = query.text.clone();
                                loading = true;
                                self.overlay = OverlayState::GlobalSearch {
                                    query,
                                    hits,
                                    selected: 0,
                                    loading,
                                };
                                InputOutcome::Send(ClientMsg::GlobalSearch { query: q })
                            }
                        }
                        TextInputOutcome::Moved => {
                            self.overlay = OverlayState::GlobalSearch {
                                query,
                                hits,
                                selected,
                                loading,
                            };
                            InputOutcome::Redraw
                        }
                        TextInputOutcome::Unhandled => {
                            self.overlay = OverlayState::GlobalSearch {
                                query,
                                hits,
                                selected,
                                loading,
                            };
                            InputOutcome::None
                        }
                    },
                }
            }
            OverlayState::VisibleScreenSearch {
                tab_id,
                mut query,
                mut mode,
                results,
                mut selected,
                error,
                return_to_scrollback,
            } => {
                // Pressing Cmd+F again closes tab-level on-screen search without copying its query
                // into any split's search box.
                if matches_any(&self.keys.search, &key) {
                    if let Some(mut sb) = return_to_scrollback {
                        if snap.is_some_and(|s| !s.tabs.is_empty() && s.focused_split == sb.split_id)
                        {
                            sb.search_input_active = true;
                            self.overlay = OverlayState::Scrollback(sb);
                            return InputOutcome::Redraw;
                        }
                        if let Some(sid) = snap
                            .filter(|s| !s.tabs.is_empty() && !s.focused_split.as_str().is_empty())
                            .map(|s| s.focused_split.clone())
                        {
                            self.split_searches
                                .entry(sid)
                                .or_insert_with(|| SplitSearchState::new(SearchMode::Plain));
                        }
                        return InputOutcome::Send(ClientMsg::Scrollback {
                            split_id: sb.split_id,
                            action: ScrollbackAction::Exit,
                        });
                    }
                    if let Some(sid) = snap
                        .filter(|s| !s.tabs.is_empty() && !s.focused_split.as_str().is_empty())
                        .map(|s| s.focused_split.clone())
                    {
                        self.split_searches
                            .entry(sid)
                            .or_insert_with(|| SplitSearchState::new(SearchMode::Plain));
                    }
                    return InputOutcome::Redraw;
                }
                let total = visible_search_total_matches(&results);
                match key.code {
                    KeyCode::Char('r' | 'R')
                        if key.modifiers == KeyModifiers::CONTROL
                            || key.modifiers == KeyModifiers::ALT =>
                    {
                        mode = match mode {
                            SearchMode::Regex => SearchMode::Plain,
                            _ => SearchMode::Regex,
                        };
                        let q = query.text.clone();
                        self.overlay = OverlayState::VisibleScreenSearch {
                            tab_id,
                            query,
                            mode,
                            results,
                            selected: 0,
                            error: None,
                            return_to_scrollback,
                        };
                        InputOutcome::Send(ClientMsg::SearchVisibleSplits { query: q, mode })
                    }
                    KeyCode::Tab => {
                        mode = mode.next_cycle();
                        let q = query.text.clone();
                        self.overlay = OverlayState::VisibleScreenSearch {
                            tab_id,
                            query,
                            mode,
                            results,
                            selected: 0,
                            error: None,
                            return_to_scrollback,
                        };
                        InputOutcome::Send(ClientMsg::SearchVisibleSplits { query: q, mode })
                    }
                    KeyCode::Char('g' | 'G') if key.modifiers == KeyModifiers::CONTROL => {
                        mode = mode.next_cycle();
                        let q = query.text.clone();
                        self.overlay = OverlayState::VisibleScreenSearch {
                            tab_id,
                            query,
                            mode,
                            results,
                            selected: 0,
                            error: None,
                            return_to_scrollback,
                        };
                        InputOutcome::Send(ClientMsg::SearchVisibleSplits { query: q, mode })
                    }
                    KeyCode::Char('y' | 'Y') if key.modifiers == KeyModifiers::CONTROL => {
                        if total > 0 {
                            let idx = selected.min(total - 1);
                            let matched = resolve_visible_search_match(&results, idx)
                                .map(|(_, _, h)| h.matched_text.clone())
                                .unwrap_or_default();
                            self.overlay = OverlayState::VisibleScreenSearch {
                                tab_id,
                                query,
                                mode,
                                results,
                                selected: idx,
                                error,
                                return_to_scrollback,
                            };
                            if !matched.is_empty() {
                                return InputOutcome::CopyClipboard(matched);
                            }
                            return InputOutcome::Redraw;
                        }
                        self.overlay = OverlayState::VisibleScreenSearch {
                            tab_id,
                            query,
                            mode,
                            results,
                            selected,
                            error,
                            return_to_scrollback,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::Enter => {
                        if total > 0 {
                            selected = selected.min(total - 1);
                            if key.modifiers.contains(KeyModifiers::SHIFT) {
                                selected = (selected + 1) % total;
                            } else {
                                selected = if selected == 0 {
                                    total - 1
                                } else {
                                    selected - 1
                                };
                            }
                            let target_sid = resolve_visible_search_match(&results, selected)
                                .map(|(sid, _, _)| sid.clone());
                            self.overlay = OverlayState::VisibleScreenSearch {
                                tab_id,
                                query,
                                mode,
                                results,
                                selected,
                                error,
                                return_to_scrollback,
                            };
                            if let Some(sid) = target_sid {
                                if snap.is_some_and(|s| s.focused_split != sid) {
                                    return InputOutcome::Send(ClientMsg::Action(
                                        CommandAction::FocusSplit(sid),
                                    ));
                                }
                            }
                            return InputOutcome::Redraw;
                        }
                        self.overlay = OverlayState::VisibleScreenSearch {
                            tab_id,
                            query,
                            mode,
                            results,
                            selected,
                            error,
                            return_to_scrollback,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::Up => {
                        if total > 0 {
                            selected = selected.min(total - 1);
                            selected = if selected == 0 {
                                total - 1
                            } else {
                                selected - 1
                            };
                            let target_sid = resolve_visible_search_match(&results, selected)
                                .map(|(sid, _, _)| sid.clone());
                            self.overlay = OverlayState::VisibleScreenSearch {
                                tab_id,
                                query,
                                mode,
                                results,
                                selected,
                                error,
                                return_to_scrollback,
                            };
                            if let Some(sid) = target_sid {
                                if snap.is_some_and(|s| s.focused_split != sid) {
                                    return InputOutcome::Send(ClientMsg::Action(
                                        CommandAction::FocusSplit(sid),
                                    ));
                                }
                            }
                            return InputOutcome::Redraw;
                        }
                        self.overlay = OverlayState::VisibleScreenSearch {
                            tab_id,
                            query,
                            mode,
                            results,
                            selected,
                            error,
                            return_to_scrollback,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::Down => {
                        if total > 0 {
                            selected = selected.min(total - 1);
                            selected = (selected + 1) % total;
                            let target_sid = resolve_visible_search_match(&results, selected)
                                .map(|(sid, _, _)| sid.clone());
                            self.overlay = OverlayState::VisibleScreenSearch {
                                tab_id,
                                query,
                                mode,
                                results,
                                selected,
                                error,
                                return_to_scrollback,
                            };
                            if let Some(sid) = target_sid {
                                if snap.is_some_and(|s| s.focused_split != sid) {
                                    return InputOutcome::Send(ClientMsg::Action(
                                        CommandAction::FocusSplit(sid),
                                    ));
                                }
                            }
                            return InputOutcome::Redraw;
                        }
                        self.overlay = OverlayState::VisibleScreenSearch {
                            tab_id,
                            query,
                            mode,
                            results,
                            selected,
                            error,
                            return_to_scrollback,
                        };
                        InputOutcome::Redraw
                    }
                    _ => match query.handle_key(key, true) {
                        TextInputOutcome::Edited => {
                            let q = query.text.clone();
                            self.overlay = OverlayState::VisibleScreenSearch {
                                tab_id,
                                query,
                                mode,
                                results,
                                selected: 0,
                                error: None,
                                return_to_scrollback,
                            };
                            InputOutcome::Send(ClientMsg::SearchVisibleSplits { query: q, mode })
                        }
                        TextInputOutcome::Moved => {
                            self.overlay = OverlayState::VisibleScreenSearch {
                                tab_id,
                                query,
                                mode,
                                results,
                                selected,
                                error,
                                return_to_scrollback,
                            };
                            InputOutcome::Redraw
                        }
                        TextInputOutcome::Unhandled => {
                            self.overlay = OverlayState::VisibleScreenSearch {
                                tab_id,
                                query,
                                mode,
                                results,
                                selected,
                                error,
                                return_to_scrollback,
                            };
                            InputOutcome::None
                        }
                    },
                }
            }
            OverlayState::Scrollback(sb) => {
                self.overlay = OverlayState::Scrollback(sb);
                InputOutcome::None
            }
        }
    }

    fn handle_split_search_key(
        &mut self,
        split_id: SplitId,
        key: KeyEvent,
        snap: Option<&UiSnapshot>,
    ) -> InputOutcome {
        if key.code == KeyCode::Esc
            || (key.modifiers == KeyModifiers::CONTROL
                && matches!(key.code, KeyCode::Char('c' | 'C')))
        {
            self.split_searches.remove(&split_id);
            return InputOutcome::Redraw;
        }
        // Cmd+F twice opens a separate, fresh tab-level on-screen search bar across all visible
        // splits without reusing or overwriting this split's search box (only removing a transient
        // empty default box created by the first Cmd+F of a double-tap).
        if matches_any(&self.keys.search, &key) {
            if let Some(s) = snap.filter(|s| !s.tabs.is_empty()) {
                let is_empty_default = self.split_searches.get(&split_id).is_some_and(|ss| {
                    ss.query.is_empty() && ss.mode == SearchMode::Plain && ss.matches.is_empty()
                });
                if is_empty_default {
                    self.split_searches.remove(&split_id);
                }
                self.set_overlay(OverlayState::VisibleScreenSearch {
                    tab_id: s.active_tab.clone(),
                    query: TextInput::default(),
                    mode: SearchMode::Plain,
                    results: Vec::new(),
                    selected: 0,
                    error: None,
                    return_to_scrollback: None,
                });
                return InputOutcome::Redraw;
            }
        }
        if matches_any(&self.keys.global_search, &key) {
            self.set_overlay(OverlayState::GlobalSearch {
                query: TextInput::default(),
                hits: Vec::new(),
                selected: 0,
                loading: false,
            });
            return InputOutcome::Redraw;
        }

        let Some(ss) = self.split_searches.get_mut(&split_id) else {
            return InputOutcome::None;
        };
        match key.code {
            KeyCode::Char('r' | 'R')
                if key.modifiers == KeyModifiers::CONTROL || key.modifiers == KeyModifiers::ALT =>
            {
                ss.mode = match ss.mode {
                    SearchMode::Regex => SearchMode::Plain,
                    _ => SearchMode::Regex,
                };
                ss.selected = 0;
                ss.error = None;
                InputOutcome::Send(ClientMsg::SearchScrollback {
                    split_id,
                    query: ss.query.text.clone(),
                    mode: ss.mode,
                })
            }
            KeyCode::Tab => {
                ss.mode = ss.mode.next_cycle();
                ss.selected = 0;
                ss.error = None;
                InputOutcome::Send(ClientMsg::SearchScrollback {
                    split_id,
                    query: ss.query.text.clone(),
                    mode: ss.mode,
                })
            }
            KeyCode::Char('g' | 'G') if key.modifiers == KeyModifiers::CONTROL => {
                ss.mode = ss.mode.next_cycle();
                ss.selected = 0;
                ss.error = None;
                InputOutcome::Send(ClientMsg::SearchScrollback {
                    split_id,
                    query: ss.query.text.clone(),
                    mode: ss.mode,
                })
            }
            KeyCode::Char('y' | 'Y') if key.modifiers == KeyModifiers::CONTROL => {
                if !ss.matches.is_empty() {
                    let idx = ss.selected.min(ss.matches.len() - 1);
                    ss.selected = idx;
                    let matched = ss.matches[idx].matched_text.clone();
                    if !matched.is_empty() {
                        return InputOutcome::CopyClipboard(matched);
                    }
                }
                InputOutcome::Redraw
            }
            KeyCode::Enter => {
                if !ss.matches.is_empty() {
                    let len = ss.matches.len();
                    let cur = ss.selected.min(len - 1);
                    let next = if key.modifiers.contains(KeyModifiers::SHIFT) {
                        (cur + 1) % len
                    } else if cur == 0 {
                        len - 1
                    } else {
                        cur - 1
                    };
                    ss.selected = next;
                    let line_offset = ss.matches[next].line_offset;
                    return InputOutcome::Send(ClientMsg::Action(CommandAction::ScrollToLine {
                        split_id,
                        line_offset,
                    }));
                }
                InputOutcome::Redraw
            }
            KeyCode::Up => {
                if !ss.matches.is_empty() {
                    let len = ss.matches.len();
                    let cur = ss.selected.min(len - 1);
                    let next = if cur == 0 { len - 1 } else { cur - 1 };
                    ss.selected = next;
                    let line_offset = ss.matches[next].line_offset;
                    return InputOutcome::Send(ClientMsg::Action(CommandAction::ScrollToLine {
                        split_id,
                        line_offset,
                    }));
                }
                InputOutcome::Redraw
            }
            KeyCode::Down => {
                if !ss.matches.is_empty() {
                    let len = ss.matches.len();
                    let next = (ss.selected.min(len - 1) + 1) % len;
                    ss.selected = next;
                    let line_offset = ss.matches[next].line_offset;
                    return InputOutcome::Send(ClientMsg::Action(CommandAction::ScrollToLine {
                        split_id,
                        line_offset,
                    }));
                }
                InputOutcome::Redraw
            }
            _ => match ss.query.handle_key(key, true) {
                TextInputOutcome::Edited => {
                    ss.selected = 0;
                    ss.error = None;
                    InputOutcome::Send(ClientMsg::SearchScrollback {
                        split_id,
                        query: ss.query.text.clone(),
                        mode: ss.mode,
                    })
                }
                TextInputOutcome::Moved => InputOutcome::Redraw,
                TextInputOutcome::Unhandled => InputOutcome::None,
            },
        }
    }

    fn handle_scrollback_key(&mut self, key: KeyEvent, snap: Option<&UiSnapshot>) -> InputOutcome {
        let OverlayState::Scrollback(mut sb) =
            std::mem::replace(&mut self.overlay, OverlayState::None)
        else {
            return InputOutcome::None;
        };
        sb.exit_on_bottom_damage = false;
        let is_plain_text_mod = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);

        if sb.search_input_active {
            if key.code == KeyCode::Esc
                || (key.modifiers == KeyModifiers::CONTROL
                    && matches!(key.code, KeyCode::Char('c' | 'C')))
            {
                sb.search_input_active = false;
                sb.search_origin = None;
                self.overlay = OverlayState::Scrollback(sb);
                return InputOutcome::Redraw;
            }
            if matches_any(&self.keys.search, &key) {
                if let Some(s) = snap.filter(|s| !s.tabs.is_empty()) {
                    if sb.search_query.is_empty() && sb.search_mode == SearchMode::Plain {
                        sb.search_input_active = false;
                    }
                    self.set_overlay(OverlayState::VisibleScreenSearch {
                        tab_id: s.active_tab.clone(),
                        query: TextInput::default(),
                        mode: SearchMode::Plain,
                        results: Vec::new(),
                        selected: 0,
                        error: None,
                        return_to_scrollback: Some(sb),
                    });
                    return InputOutcome::Redraw;
                }
            }
            match key.code {
                KeyCode::Char('r' | 'R')
                    if key.modifiers == KeyModifiers::CONTROL
                        || key.modifiers == KeyModifiers::ALT =>
                {
                    sb.search_mode = match sb.search_mode {
                        SearchMode::Regex => SearchMode::Plain,
                        _ => SearchMode::Regex,
                    };
                    sb.search_selected = None;
                    sb.search_error = None;
                    let sid = sb.split_id.clone();
                    let q = sb.search_query.text.clone();
                    let mode = sb.search_mode;
                    self.overlay = OverlayState::Scrollback(sb);
                    return InputOutcome::Send(ClientMsg::SearchScrollback {
                        split_id: sid,
                        query: q,
                        mode,
                    });
                }
                KeyCode::Tab => {
                    sb.search_mode = sb.search_mode.next_cycle();
                    sb.search_selected = None;
                    sb.search_error = None;
                    let sid = sb.split_id.clone();
                    let q = sb.search_query.text.clone();
                    let mode = sb.search_mode;
                    self.overlay = OverlayState::Scrollback(sb);
                    return InputOutcome::Send(ClientMsg::SearchScrollback {
                        split_id: sid,
                        query: q,
                        mode,
                    });
                }
                KeyCode::Char('g' | 'G') if key.modifiers == KeyModifiers::CONTROL => {
                    sb.search_mode = sb.search_mode.next_cycle();
                    sb.search_selected = None;
                    sb.search_error = None;
                    let sid = sb.split_id.clone();
                    let q = sb.search_query.text.clone();
                    let mode = sb.search_mode;
                    self.overlay = OverlayState::Scrollback(sb);
                    return InputOutcome::Send(ClientMsg::SearchScrollback {
                        split_id: sid,
                        query: q,
                        mode,
                    });
                }
                KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => {
                    if !sb.search_matches.is_empty() {
                        let len = sb.search_matches.len();
                        let cur = sb.search_selected.unwrap_or(0).min(len - 1);
                        let sel = if sb.search_dir == Some(ScrollbackSearchDir::Forward) {
                            if cur == 0 {
                                len - 1
                            } else {
                                cur - 1
                            }
                        } else {
                            (cur + 1) % len
                        };
                        sb.search_selected = Some(sel);
                        let hit = sb.search_matches[sel].clone();
                        let sid = sb.split_id.clone();
                        self.overlay = OverlayState::Scrollback(sb);
                        return InputOutcome::Send(ClientMsg::Scrollback {
                            split_id: sid,
                            action: ScrollbackAction::GotoPoint {
                                line_offset: hit.line_offset,
                                col: hit.start_col,
                            },
                        });
                    }
                    self.overlay = OverlayState::Scrollback(sb);
                    return InputOutcome::Redraw;
                }
                KeyCode::Enter => {
                    sb.search_input_active = false;
                    sb.search_origin = None;
                    if !sb.search_matches.is_empty() {
                        let sel = sb
                            .search_selected
                            .unwrap_or(0)
                            .min(sb.search_matches.len() - 1);
                        sb.search_selected = Some(sel);
                        let hit = sb.search_matches[sel].clone();
                        let sid = sb.split_id.clone();
                        self.overlay = OverlayState::Scrollback(sb);
                        return InputOutcome::Send(ClientMsg::Scrollback {
                            split_id: sid,
                            action: ScrollbackAction::GotoPoint {
                                line_offset: hit.line_offset,
                                col: hit.start_col,
                            },
                        });
                    }
                    self.overlay = OverlayState::Scrollback(sb);
                    return InputOutcome::Redraw;
                }
                KeyCode::Up => {
                    if !sb.search_matches.is_empty() {
                        let cur = sb
                            .search_selected
                            .unwrap_or(0)
                            .min(sb.search_matches.len() - 1);
                        let sel = if cur == 0 {
                            sb.search_matches.len() - 1
                        } else {
                            cur - 1
                        };
                        sb.search_selected = Some(sel);
                        let hit = sb.search_matches[sel].clone();
                        let sid = sb.split_id.clone();
                        self.overlay = OverlayState::Scrollback(sb);
                        return InputOutcome::Send(ClientMsg::Scrollback {
                            split_id: sid,
                            action: ScrollbackAction::GotoPoint {
                                line_offset: hit.line_offset,
                                col: hit.start_col,
                            },
                        });
                    }
                    self.overlay = OverlayState::Scrollback(sb);
                    return InputOutcome::Redraw;
                }
                KeyCode::Down => {
                    if !sb.search_matches.is_empty() {
                        let cur = sb
                            .search_selected
                            .unwrap_or(0)
                            .min(sb.search_matches.len() - 1);
                        let sel = (cur + 1) % sb.search_matches.len();
                        sb.search_selected = Some(sel);
                        let hit = sb.search_matches[sel].clone();
                        let sid = sb.split_id.clone();
                        self.overlay = OverlayState::Scrollback(sb);
                        return InputOutcome::Send(ClientMsg::Scrollback {
                            split_id: sid,
                            action: ScrollbackAction::GotoPoint {
                                line_offset: hit.line_offset,
                                col: hit.start_col,
                            },
                        });
                    }
                    self.overlay = OverlayState::Scrollback(sb);
                    return InputOutcome::Redraw;
                }
                _ => match sb.search_query.handle_key(key, true) {
                    TextInputOutcome::Edited => {
                        sb.search_selected = None;
                        sb.search_error = None;
                        let sid = sb.split_id.clone();
                        let q = sb.search_query.text.clone();
                        let mode = sb.search_mode;
                        self.overlay = OverlayState::Scrollback(sb);
                        return InputOutcome::Send(ClientMsg::SearchScrollback {
                            split_id: sid,
                            query: q,
                            mode,
                        });
                    }
                    TextInputOutcome::Moved => {
                        self.overlay = OverlayState::Scrollback(sb);
                        return InputOutcome::Redraw;
                    }
                    TextInputOutcome::Unhandled => {
                        self.overlay = OverlayState::Scrollback(sb);
                        return InputOutcome::None;
                    }
                },
            }
        }

        if let Some(kind) = sb.pending_find.take() {
            sb.pending_yank = false;
            if key.modifiers == KeyModifiers::CONTROL
                && matches!(key.code, KeyCode::Char('c' | 'C'))
            {
                return InputOutcome::Send(ClientMsg::Scrollback {
                    split_id: sb.split_id,
                    action: ScrollbackAction::Exit,
                });
            }
            if key.code == KeyCode::Esc {
                sb.count_buf.clear();
                self.overlay = OverlayState::Scrollback(sb);
                return InputOutcome::Redraw;
            }
            if let KeyCode::Char(c) = key.code {
                if is_plain_text_mod {
                    let ch = typed_char(c, key.modifiers);
                    let count = take_count(&mut sb.count_buf);
                    sb.last_find = Some((kind, ch));
                    let sid = sb.split_id.clone();
                    self.overlay = OverlayState::Scrollback(sb);
                    return InputOutcome::Send(ClientMsg::Scrollback {
                        split_id: sid,
                        action: ScrollbackAction::FindChar { kind, ch, count },
                    });
                }
            }
            sb.count_buf.clear();
            self.overlay = OverlayState::Scrollback(sb);
            return InputOutcome::Redraw;
        }

        if matches_any(&self.keys.search, &key) {
            sb.count_buf.clear();
            sb.pending_yank = false;
            sb.exit_at_bottom = false;
            sb.search_input_active = true;
            sb.search_dir = Some(ScrollbackSearchDir::Backward);
            sb.search_mode = SearchMode::Plain;
            sb.search_error = None;
            sb.search_query.clear();
            sb.search_matches.clear();
            sb.search_selected = None;
            sb.search_origin = None;
            self.overlay = OverlayState::Scrollback(sb);
            return InputOutcome::Redraw;
        }

        if key.modifiers == KeyModifiers::CONTROL && matches!(key.code, KeyCode::Char('c' | 'C')) {
            return InputOutcome::Send(ClientMsg::Scrollback {
                split_id: sb.split_id,
                action: ScrollbackAction::Exit,
            });
        }

        if key.code == KeyCode::Esc {
            if !sb.count_buf.is_empty() || sb.pending_yank {
                sb.count_buf.clear();
                sb.pending_yank = false;
                self.overlay = OverlayState::Scrollback(sb);
                return InputOutcome::Redraw;
            }
            if sb.selection.take().is_some() {
                let sid = sb.split_id.clone();
                self.overlay = OverlayState::Scrollback(sb);
                return InputOutcome::Send(ClientMsg::Scrollback {
                    split_id: sid,
                    action: ScrollbackAction::ClearSelection,
                });
            }
            return InputOutcome::Send(ClientMsg::Scrollback {
                split_id: sb.split_id,
                action: ScrollbackAction::Exit,
            });
        }

        let was_pending_yank = std::mem::replace(&mut sb.pending_yank, false);

        if key.modifiers == KeyModifiers::CONTROL {
            let sid = sb.split_id.clone();
            let action = match key.code {
                KeyCode::Char('b' | 'B') => {
                    let count = take_count(&mut sb.count_buf) as i32;
                    Some(ScrollbackAction::ScrollPages(count))
                }
                KeyCode::Char('f' | 'F') => {
                    let count = take_count(&mut sb.count_buf) as i32;
                    Some(ScrollbackAction::ScrollPages(-count))
                }
                KeyCode::Char('u' | 'U') => {
                    let count = take_count(&mut sb.count_buf) as i32;
                    Some(ScrollbackAction::ScrollHalfPages(count))
                }
                KeyCode::Char('d' | 'D') => {
                    let count = take_count(&mut sb.count_buf) as i32;
                    Some(ScrollbackAction::ScrollHalfPages(-count))
                }
                KeyCode::Char('y' | 'Y') => {
                    let count = take_count(&mut sb.count_buf) as i32;
                    Some(ScrollbackAction::ScrollViewportLines(count))
                }
                KeyCode::Char('e' | 'E') => {
                    let count = take_count(&mut sb.count_buf) as i32;
                    Some(ScrollbackAction::ScrollViewportLines(-count))
                }
                KeyCode::Char('v' | 'V') => {
                    sb.count_buf.clear();
                    sb.selection = match sb.selection {
                        Some(ScrollbackSelectionKind::Block) => None,
                        _ => Some(ScrollbackSelectionKind::Block),
                    };
                    Some(ScrollbackAction::ToggleSelection(
                        ScrollbackSelectionKind::Block,
                    ))
                }
                KeyCode::Home => {
                    sb.count_buf.clear();
                    Some(ScrollbackAction::GotoHistoryTop)
                }
                KeyCode::End => {
                    sb.count_buf.clear();
                    Some(ScrollbackAction::GotoHistoryBottom)
                }
                _ => None,
            };
            self.overlay = OverlayState::Scrollback(sb);
            return match action {
                Some(act) => InputOutcome::Send(ClientMsg::Scrollback {
                    split_id: sid,
                    action: act,
                }),
                None => InputOutcome::None,
            };
        }

        if is_plain_text_mod {
            match key.code {
                KeyCode::PageUp => {
                    let count = take_count(&mut sb.count_buf) as i32;
                    let sid = sb.split_id.clone();
                    self.overlay = OverlayState::Scrollback(sb);
                    return InputOutcome::Send(ClientMsg::Scrollback {
                        split_id: sid,
                        action: ScrollbackAction::ScrollPages(count),
                    });
                }
                KeyCode::PageDown => {
                    let count = take_count(&mut sb.count_buf) as i32;
                    let sid = sb.split_id.clone();
                    self.overlay = OverlayState::Scrollback(sb);
                    return InputOutcome::Send(ClientMsg::Scrollback {
                        split_id: sid,
                        action: ScrollbackAction::ScrollPages(-count),
                    });
                }
                KeyCode::Up => {
                    let count = take_count(&mut sb.count_buf);
                    let sid = sb.split_id.clone();
                    self.overlay = OverlayState::Scrollback(sb);
                    return InputOutcome::Send(ClientMsg::Scrollback {
                        split_id: sid,
                        action: ScrollbackAction::Motion {
                            motion: ScrollbackMotion::Up,
                            count,
                        },
                    });
                }
                KeyCode::Down => {
                    let count = take_count(&mut sb.count_buf);
                    let sid = sb.split_id.clone();
                    self.overlay = OverlayState::Scrollback(sb);
                    return InputOutcome::Send(ClientMsg::Scrollback {
                        split_id: sid,
                        action: ScrollbackAction::Motion {
                            motion: ScrollbackMotion::Down,
                            count,
                        },
                    });
                }
                KeyCode::Left | KeyCode::Backspace => {
                    let count = take_count(&mut sb.count_buf);
                    let sid = sb.split_id.clone();
                    self.overlay = OverlayState::Scrollback(sb);
                    return InputOutcome::Send(ClientMsg::Scrollback {
                        split_id: sid,
                        action: ScrollbackAction::Motion {
                            motion: ScrollbackMotion::Left,
                            count,
                        },
                    });
                }
                KeyCode::Right => {
                    let count = take_count(&mut sb.count_buf);
                    let sid = sb.split_id.clone();
                    self.overlay = OverlayState::Scrollback(sb);
                    return InputOutcome::Send(ClientMsg::Scrollback {
                        split_id: sid,
                        action: ScrollbackAction::Motion {
                            motion: ScrollbackMotion::Right,
                            count,
                        },
                    });
                }
                KeyCode::Home => {
                    sb.count_buf.clear();
                    let sid = sb.split_id.clone();
                    self.overlay = OverlayState::Scrollback(sb);
                    return InputOutcome::Send(ClientMsg::Scrollback {
                        split_id: sid,
                        action: ScrollbackAction::Motion {
                            motion: ScrollbackMotion::LineStart,
                            count: 1,
                        },
                    });
                }
                KeyCode::End => {
                    sb.count_buf.clear();
                    let sid = sb.split_id.clone();
                    self.overlay = OverlayState::Scrollback(sb);
                    return InputOutcome::Send(ClientMsg::Scrollback {
                        split_id: sid,
                        action: ScrollbackAction::Motion {
                            motion: ScrollbackMotion::LineEnd,
                            count: 1,
                        },
                    });
                }
                KeyCode::Enter => {
                    let action = if sb.selection.is_some() {
                        ScrollbackAction::YankSelection
                    } else {
                        ScrollbackAction::Exit
                    };
                    return InputOutcome::Send(ClientMsg::Scrollback {
                        split_id: sb.split_id,
                        action,
                    });
                }
                KeyCode::Char(raw_c) => {
                    let c = typed_char(raw_c, key.modifiers);
                    if matches!(c, '1'..='9') || (c == '0' && !sb.count_buf.is_empty()) {
                        if sb.count_buf.len() < 5 {
                            sb.count_buf.push(c);
                        }
                        self.overlay = OverlayState::Scrollback(sb);
                        return InputOutcome::Redraw;
                    }
                    let sid = sb.split_id.clone();
                    match c {
                        'q' => {
                            return InputOutcome::Send(ClientMsg::Scrollback {
                                split_id: sid,
                                action: ScrollbackAction::Exit,
                            });
                        }
                        '0' => {
                            self.overlay = OverlayState::Scrollback(sb);
                            return InputOutcome::Send(ClientMsg::Scrollback {
                                split_id: sid,
                                action: ScrollbackAction::Motion {
                                    motion: ScrollbackMotion::LineStart,
                                    count: 1,
                                },
                            });
                        }
                        '^' | '_' => {
                            sb.count_buf.clear();
                            self.overlay = OverlayState::Scrollback(sb);
                            return InputOutcome::Send(ClientMsg::Scrollback {
                                split_id: sid,
                                action: ScrollbackAction::Motion {
                                    motion: ScrollbackMotion::FirstNonBlank,
                                    count: 1,
                                },
                            });
                        }
                        '$' => {
                            sb.count_buf.clear();
                            self.overlay = OverlayState::Scrollback(sb);
                            return InputOutcome::Send(ClientMsg::Scrollback {
                                split_id: sid,
                                action: ScrollbackAction::Motion {
                                    motion: ScrollbackMotion::LineEnd,
                                    count: 1,
                                },
                            });
                        }
                        'h' | 'j' | 'k' | 'l' | 'w' | 'b' | 'e' | 'W' | 'B' | 'E' | '{' | '}' => {
                            let count = take_count(&mut sb.count_buf);
                            let motion = match c {
                                'h' => ScrollbackMotion::Left,
                                'j' => ScrollbackMotion::Down,
                                'k' => ScrollbackMotion::Up,
                                'l' => ScrollbackMotion::Right,
                                'w' => ScrollbackMotion::WordForward,
                                'b' => ScrollbackMotion::WordBackward,
                                'e' => ScrollbackMotion::WordEnd,
                                'W' => ScrollbackMotion::BigWordForward,
                                'B' => ScrollbackMotion::BigWordBackward,
                                'E' => ScrollbackMotion::BigWordEnd,
                                '{' => ScrollbackMotion::ParagraphUp,
                                '}' => ScrollbackMotion::ParagraphDown,
                                _ => unreachable!(),
                            };
                            self.overlay = OverlayState::Scrollback(sb);
                            return InputOutcome::Send(ClientMsg::Scrollback {
                                split_id: sid,
                                action: ScrollbackAction::Motion { motion, count },
                            });
                        }
                        '%' | 'H' | 'M' | 'L' => {
                            sb.count_buf.clear();
                            let motion = match c {
                                '%' => ScrollbackMotion::MatchingBracket,
                                'H' => ScrollbackMotion::ScreenTop,
                                'M' => ScrollbackMotion::ScreenMiddle,
                                'L' => ScrollbackMotion::ScreenBottom,
                                _ => unreachable!(),
                            };
                            self.overlay = OverlayState::Scrollback(sb);
                            return InputOutcome::Send(ClientMsg::Scrollback {
                                split_id: sid,
                                action: ScrollbackAction::Motion { motion, count: 1 },
                            });
                        }
                        'g' => {
                            let action = match take_explicit_count(&mut sb.count_buf) {
                                Some(n) => ScrollbackAction::GotoHistoryLine(n),
                                None => ScrollbackAction::GotoHistoryTop,
                            };
                            self.overlay = OverlayState::Scrollback(sb);
                            return InputOutcome::Send(ClientMsg::Scrollback {
                                split_id: sid,
                                action,
                            });
                        }
                        'G' => {
                            let action = match take_explicit_count(&mut sb.count_buf) {
                                Some(n) => ScrollbackAction::GotoHistoryLine(n),
                                None => ScrollbackAction::GotoHistoryBottom,
                            };
                            self.overlay = OverlayState::Scrollback(sb);
                            return InputOutcome::Send(ClientMsg::Scrollback {
                                split_id: sid,
                                action,
                            });
                        }
                        'f' | 'F' | 't' | 'T' => {
                            sb.pending_find = Some(match c {
                                'f' => CharFindKind::Forward,
                                'F' => CharFindKind::Backward,
                                't' => CharFindKind::TillForward,
                                'T' => CharFindKind::TillBackward,
                                _ => unreachable!(),
                            });
                            self.overlay = OverlayState::Scrollback(sb);
                            return InputOutcome::Redraw;
                        }
                        ';' | ',' => {
                            if let Some((orig_kind, ch)) = sb.last_find {
                                let kind = if c == ';' {
                                    orig_kind
                                } else {
                                    reverse_find_kind(orig_kind)
                                };
                                let count = take_count(&mut sb.count_buf);
                                self.overlay = OverlayState::Scrollback(sb);
                                return InputOutcome::Send(ClientMsg::Scrollback {
                                    split_id: sid,
                                    action: ScrollbackAction::FindChar { kind, ch, count },
                                });
                            }
                            sb.count_buf.clear();
                            self.overlay = OverlayState::Scrollback(sb);
                            return InputOutcome::Redraw;
                        }
                        '/' | '?' => {
                            sb.count_buf.clear();
                            sb.search_input_active = true;
                            sb.search_dir = Some(if c == '/' {
                                ScrollbackSearchDir::Forward
                            } else {
                                ScrollbackSearchDir::Backward
                            });
                            sb.search_query.clear();
                            sb.search_matches.clear();
                            sb.search_selected = None;
                            sb.search_origin = None;
                            self.overlay = OverlayState::Scrollback(sb);
                            return InputOutcome::Redraw;
                        }
                        'n' | 'N' => {
                            let count = take_count(&mut sb.count_buf) as usize;
                            if !sb.search_matches.is_empty() {
                                let len = sb.search_matches.len();
                                let cur = sb.search_selected.unwrap_or(0).min(len - 1);
                                let forward_step =
                                    (sb.search_dir != Some(ScrollbackSearchDir::Backward))
                                        ^ (c == 'N');
                                let step = count % len;
                                let next = if forward_step {
                                    (cur + step) % len
                                } else {
                                    (cur + len - step) % len
                                };
                                sb.search_selected = Some(next);
                                let hit = sb.search_matches[next].clone();
                                self.overlay = OverlayState::Scrollback(sb);
                                return InputOutcome::Send(ClientMsg::Scrollback {
                                    split_id: sid,
                                    action: ScrollbackAction::GotoPoint {
                                        line_offset: hit.line_offset,
                                        col: hit.start_col,
                                    },
                                });
                            }
                            self.overlay = OverlayState::Scrollback(sb);
                            return InputOutcome::Redraw;
                        }
                        'v' | ' ' => {
                            sb.count_buf.clear();
                            sb.exit_at_bottom = false;
                            sb.selection = match sb.selection {
                                Some(ScrollbackSelectionKind::Char) => None,
                                _ => Some(ScrollbackSelectionKind::Char),
                            };
                            self.overlay = OverlayState::Scrollback(sb);
                            return InputOutcome::Send(ClientMsg::Scrollback {
                                split_id: sid,
                                action: ScrollbackAction::ToggleSelection(
                                    ScrollbackSelectionKind::Char,
                                ),
                            });
                        }
                        'V' => {
                            sb.count_buf.clear();
                            sb.exit_at_bottom = false;
                            sb.selection = match sb.selection {
                                Some(ScrollbackSelectionKind::Line) => None,
                                _ => Some(ScrollbackSelectionKind::Line),
                            };
                            self.overlay = OverlayState::Scrollback(sb);
                            return InputOutcome::Send(ClientMsg::Scrollback {
                                split_id: sid,
                                action: ScrollbackAction::ToggleSelection(
                                    ScrollbackSelectionKind::Line,
                                ),
                            });
                        }
                        'o' => {
                            sb.count_buf.clear();
                            let has_sel = sb.selection.is_some();
                            self.overlay = OverlayState::Scrollback(sb);
                            if has_sel {
                                return InputOutcome::Send(ClientMsg::Scrollback {
                                    split_id: sid,
                                    action: ScrollbackAction::SwapSelectionAnchor,
                                });
                            }
                            return InputOutcome::Redraw;
                        }
                        'y' => {
                            sb.count_buf.clear();
                            if sb.selection.is_some() {
                                return InputOutcome::Send(ClientMsg::Scrollback {
                                    split_id: sid,
                                    action: ScrollbackAction::YankSelection,
                                });
                            }
                            if was_pending_yank {
                                return InputOutcome::Send(ClientMsg::Scrollback {
                                    split_id: sid,
                                    action: ScrollbackAction::YankLine,
                                });
                            }
                            sb.pending_yank = true;
                            self.overlay = OverlayState::Scrollback(sb);
                            return InputOutcome::Redraw;
                        }
                        'Y' => {
                            sb.count_buf.clear();
                            let action = if sb.selection.is_some() {
                                ScrollbackAction::YankSelection
                            } else {
                                ScrollbackAction::YankLine
                            };
                            return InputOutcome::Send(ClientMsg::Scrollback {
                                split_id: sid,
                                action,
                            });
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }

        self.overlay = OverlayState::Scrollback(sb);
        InputOutcome::None
    }

    fn open_trigger(&mut self, trigger: OverlayTrigger, snap: Option<&UiSnapshot>) -> InputOutcome {
        match trigger {
            OverlayTrigger::RecentTabSwitcher => {
                let selected = Self::initial_recent_tab_index(snap, true);
                self.set_overlay(OverlayState::RecentTabSwitcher {
                    selected,
                    hold_cycling: false,
                });
                InputOutcome::Redraw
            }
            OverlayTrigger::SshPicker => {
                self.set_overlay(OverlayState::SshPicker {
                    query: TextInput::default(),
                    selected: 0,
                });
                InputOutcome::Redraw
            }
            OverlayTrigger::FavoriteManager => {
                self.set_overlay(OverlayState::FavoriteManager {
                    query: TextInput::default(),
                    selected: 0,
                });
                InputOutcome::Redraw
            }
            OverlayTrigger::Settings => {
                self.set_overlay(OverlayState::Settings { selected: 0 });
                InputOutcome::Redraw
            }
            OverlayTrigger::ArchiveDrawer => {
                self.set_overlay(OverlayState::ArchiveDrawer {
                    query: TextInput::default(),
                    selected: 0,
                });
                InputOutcome::Redraw
            }
            OverlayTrigger::ScrollbackSearch => {
                if let Some(s) = snap.filter(|s| !s.tabs.is_empty() && !s.focused_split.as_str().is_empty()) {
                    self.overlay = OverlayState::None;
                    self.split_searches
                        .insert(s.focused_split.clone(), SplitSearchState::new(SearchMode::Plain));
                }
                InputOutcome::Redraw
            }
            OverlayTrigger::ScrollbackSearchRegex => {
                if let Some(s) = snap.filter(|s| !s.tabs.is_empty() && !s.focused_split.as_str().is_empty()) {
                    self.overlay = OverlayState::None;
                    self.split_searches
                        .insert(s.focused_split.clone(), SplitSearchState::new(SearchMode::Regex));
                }
                InputOutcome::Redraw
            }
            OverlayTrigger::ScrollbackSearchPreset(preset) => {
                if let Some(s) = snap.filter(|s| !s.tabs.is_empty() && !s.focused_split.as_str().is_empty()) {
                    let sid = s.focused_split.clone();
                    let mode = SearchMode::Preset(preset);
                    self.overlay = OverlayState::None;
                    self.split_searches
                        .insert(sid.clone(), SplitSearchState::new(mode));
                    return InputOutcome::Send(ClientMsg::SearchScrollback {
                        split_id: sid,
                        query: String::new(),
                        mode,
                    });
                }
                InputOutcome::Redraw
            }
            OverlayTrigger::VisibleScreenSearch => {
                if let Some(s) = snap.filter(|s| !s.tabs.is_empty()) {
                    self.set_overlay(OverlayState::VisibleScreenSearch {
                        tab_id: s.active_tab.clone(),
                        query: TextInput::default(),
                        mode: SearchMode::Plain,
                        results: Vec::new(),
                        selected: 0,
                        error: None,
                        return_to_scrollback: None,
                    });
                }
                InputOutcome::Redraw
            }
            OverlayTrigger::GlobalSearch => {
                self.set_overlay(OverlayState::GlobalSearch {
                    query: TextInput::default(),
                    hits: Vec::new(),
                    selected: 0,
                    loading: false,
                });
                InputOutcome::Redraw
            }
            OverlayTrigger::JoinPane => {
                self.set_overlay(OverlayState::PanePicker {
                    mode: PaneTransferMode::Join,
                    query: TextInput::default(),
                    selected: 0,
                    axis: Axis::Horizontal,
                });
                InputOutcome::Redraw
            }
            OverlayTrigger::SendPane => {
                self.set_overlay(OverlayState::PanePicker {
                    mode: PaneTransferMode::Send,
                    query: TextInput::default(),
                    selected: 0,
                    axis: Axis::Horizontal,
                });
                InputOutcome::Redraw
            }
            OverlayTrigger::PathPicker => {
                if let Some(s) = snap.filter(|s| !s.tabs.is_empty() && !s.focused_split.as_str().is_empty()) {
                    let sid = s.focused_split.clone();
                    self.set_overlay(OverlayState::PathPicker {
                        split_id: sid.clone(),
                        query: TextInput::default(),
                        items: Vec::new(),
                        selected: 0,
                        loading: true,
                    });
                    return InputOutcome::Send(ClientMsg::ExtractPaneItems { split_id: sid });
                }
                InputOutcome::Redraw
            }
            OverlayTrigger::ScrollbackMode => self.enter_scrollback_mode(snap, false),
            OverlayTrigger::WindowSwitcher => {
                self.set_overlay(OverlayState::WindowSwitcher {
                    query: TextInput::default(),
                    selected: snap.map_or(0, initial_window_switcher_index),
                });
                InputOutcome::Redraw
            }
            OverlayTrigger::MoveTabToWindow => {
                if let Some(s) = snap.filter(|s| !s.tabs.is_empty() && !s.active_tab.as_str().is_empty()) {
                    let _ = s;
                    self.set_overlay(OverlayState::MoveTabPicker {
                        query: TextInput::default(),
                        selected: 0,
                    });
                }
                InputOutcome::Redraw
            }
            OverlayTrigger::CreateWindow => {
                self.set_overlay(OverlayState::TextPrompt {
                    kind: PromptKind::CreateWindow,
                    input: TextInput::default(),
                });
                InputOutcome::Redraw
            }
            OverlayTrigger::RenameCurrentWindow => {
                if let Some(win) = snap.and_then(|s| s.windows.iter().find(|w| w.is_current)) {
                    self.set_overlay(OverlayState::TextPrompt {
                        kind: PromptKind::RenameWindow {
                            id: win.id.clone(),
                            current_name: win.name.clone(),
                        },
                        input: TextInput::new(win.name.clone()),
                    });
                }
                InputOutcome::Redraw
            }
            OverlayTrigger::DeleteCurrentWindow => self.trigger_delete_current_window(snap),
            OverlayTrigger::RenameCurrentTab => {
                if let Some(s) = snap.filter(|s| !s.tabs.is_empty() && !s.active_tab.as_str().is_empty()) {
                    self.set_overlay(OverlayState::TextPrompt {
                        kind: PromptKind::RenameTab(s.active_tab.clone()),
                        input: TextInput::default(),
                    });
                }
                InputOutcome::Redraw
            }
            OverlayTrigger::SaveCurrentFavorite => {
                if let Some(s) = snap.filter(|s| !s.tabs.is_empty() && !s.active_tab.as_str().is_empty()) {
                    self.set_overlay(OverlayState::TextPrompt {
                        kind: PromptKind::SaveFavorite(s.active_tab.clone()),
                        input: TextInput::default(),
                    });
                }
                InputOutcome::Redraw
            }
            OverlayTrigger::KeyBindings => {
                self.set_overlay(OverlayState::KeyBindings {
                    query: TextInput::default(),
                    selected: 0,
                });
                InputOutcome::Redraw
            }
        }
    }

    pub fn handle_mouse(
        &mut self,
        ev: MouseEvent,
        snap: Option<&UiSnapshot>,
        hits: &HitRegions,
        grids: &HashMap<SplitId, SplitGrid>,
    ) -> InputOutcome {
        self.handle_mouse_at(ev, snap, hits, grids, Instant::now())
    }

    pub fn handle_mouse_at(
        &mut self,
        ev: MouseEvent,
        snap: Option<&UiSnapshot>,
        hits: &HitRegions,
        grids: &HashMap<SplitId, SplitGrid>,
        now: Instant,
    ) -> InputOutcome {
        if self.overlay.is_open() {
            if matches!(self.overlay, OverlayState::Scrollback(_)) {
                return self.handle_scrollback_mouse(ev, snap, hits, grids, now);
            }
            if matches!(self.overlay, OverlayState::VisibleScreenSearch { .. }) {
                return self.handle_visible_screen_search_mouse(ev, snap, hits, grids, now);
            }
            if let OverlayState::PasteConfirm {
                ref text,
                ref mut scroll,
                ..
            } = self.overlay
            {
                let vis = if hits.paste_confirm_visible_lines > 0 {
                    hits.paste_confirm_visible_lines
                } else {
                    self.paste_confirm_visible_lines.max(1)
                };
                let max_scroll = paste_confirm_line_count(text).saturating_sub(vis);
                return match ev.kind {
                    MouseEventKind::ScrollUp => {
                        *scroll = scroll.saturating_sub(3).min(max_scroll);
                        InputOutcome::Redraw
                    }
                    MouseEventKind::ScrollDown => {
                        *scroll = scroll.saturating_add(3).min(max_scroll);
                        InputOutcome::Redraw
                    }
                    _ => InputOutcome::None,
                };
            }
            if let OverlayState::GlobalSearch {
                ref hits,
                ref mut selected,
                ..
            } = self.overlay
            {
                return match ev.kind {
                    MouseEventKind::ScrollUp => {
                        *selected = selected.saturating_sub(1);
                        InputOutcome::Redraw
                    }
                    MouseEventKind::ScrollDown => {
                        if !hits.is_empty() {
                            *selected = (*selected + 1).min(hits.len() - 1);
                        }
                        InputOutcome::Redraw
                    }
                    _ => InputOutcome::None,
                };
            }
            if matches!(self.overlay, OverlayState::Settings { .. }) {
                if let MouseEventKind::Down(MouseButton::Left) = ev.kind {
                    if hits
                        .settings_config_btn_rect
                        .is_some_and(|r| r.contains(ev.column, ev.row))
                    {
                        self.overlay = OverlayState::None;
                        return InputOutcome::Send(ClientMsg::Action(
                            CommandAction::OpenConfigFile,
                        ));
                    }
                    if let Some((idx, _)) = hits
                        .settings_row_rects
                        .iter()
                        .enumerate()
                        .find(|(_, r)| r.contains(ev.column, ev.row))
                    {
                        if idx == SETTINGS_ROW_COUNT - 1 {
                            self.overlay = OverlayState::None;
                            return InputOutcome::Send(ClientMsg::Action(
                                CommandAction::OpenConfigFile,
                            ));
                        }
                        self.overlay = OverlayState::Settings { selected: idx };
                        return self.apply_settings_step(idx, 1);
                    }
                }
                return InputOutcome::None;
            }
            self.mouse.clear();
            return InputOutcome::None;
        }
        let Some(s) = snap else {
            return InputOutcome::None;
        };

        match ev.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.mouse.mouse_capture = None;
                self.mouse.selecting = None;
                if hits.tab_bar_rect.contains(ev.column, ev.row) {
                    self.mouse.last_click = None;
                    if hits
                        .archive_badge_rect
                        .is_some_and(|r| r.contains(ev.column, ev.row))
                    {
                        self.set_overlay(OverlayState::ArchiveDrawer {
                            query: TextInput::default(),
                            selected: 0,
                        });
                        return InputOutcome::Redraw;
                    }
                    if hits
                        .favorite_badge_rect
                        .is_some_and(|r| r.contains(ev.column, ev.row))
                    {
                        self.set_overlay(OverlayState::FavoriteManager {
                            query: TextInput::default(),
                            selected: 0,
                        });
                        return InputOutcome::Redraw;
                    }
                    for (idx, (tid, rect)) in hits.tab_rects.iter().enumerate() {
                        if rect.contains(ev.column, ev.row) {
                            self.mouse.dragging_tab = Some(TabDragState {
                                tab_id: tid.clone(),
                                target_index: Some(idx),
                                moved: false,
                            });
                            return InputOutcome::Send(ClientMsg::Action(
                                CommandAction::FocusTab(tid.clone()),
                            ));
                        }
                    }
                    return InputOutcome::None;
                }

                // Check split border hit first.
                if let Some(border) = s.borders.iter().find(|b| b.contains(ev.column, ev.row)) {
                    self.mouse.last_click = None;
                    self.mouse.dragging_border = Some(border.clone());
                    return InputOutcome::None;
                }

                // Clicking an open per-split search pill focuses that split without starting text selection.
                if let Some((pill_sid, _)) = hits
                    .search_pill_rects
                    .iter()
                    .find(|(_, r)| r.contains(ev.column, ev.row))
                {
                    self.mouse.last_click = None;
                    if pill_sid != &s.focused_split {
                        return InputOutcome::Send(ClientMsg::Action(CommandAction::FocusSplit(
                            pill_sid.clone(),
                        )));
                    }
                    return InputOutcome::None;
                }
                if hits.search_pill_rects.is_empty()
                    && hits
                        .search_pill_rect
                        .is_some_and(|r| r.contains(ev.column, ev.row))
                    && !self.split_searches.is_empty()
                {
                    self.mouse.last_click = None;
                    return InputOutcome::None;
                }

                // Forward to mouse-aware inner app unless Shift is held or the clicked split has an open search box.
                if !ev.modifiers.contains(KeyModifiers::SHIFT) {
                    if let Some(split) = s.splits.iter().find(|sp| sp.rect.contains(ev.column, ev.row))
                    {
                        if split.mouse_mode != MouseMode::None
                            && !self.split_searches.contains_key(&split.id)
                        {
                            self.mouse.last_click = None;
                            let lc = ev.column - split.rect.x;
                            let lr = ev.row - split.rect.y;
                            if let Some(bytes) =
                                encode_mouse_event(ev, lc, lr, split.mouse_mode)
                            {
                                self.mouse.mouse_capture =
                                    Some((split.id.clone(), split.rect, split.mouse_mode));
                                let input_msg = ClientMsg::InputBytes {
                                    split_id: split.id.clone(),
                                    bytes,
                                };
                                if !split.focused {
                                    return InputOutcome::SendMany(vec![
                                        ClientMsg::Action(CommandAction::FocusSplit(
                                            split.id.clone(),
                                        )),
                                        input_msg,
                                    ]);
                                }
                                return InputOutcome::Send(input_msg);
                            }
                        }
                    }
                }

                // Otherwise focus split & start text selection (1x char, 2x word, 3x line).
                self.start_split_selection(ev, s, grids, now, true)
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(ref border) = self.mouse.dragging_border {
                    let ratio = match border.axis {
                        Axis::Horizontal => {
                            let rel = ev.column.saturating_sub(border.parent_rect.x) as f32;
                            rel / (border.parent_rect.width.max(1) as f32)
                        }
                        Axis::Vertical => {
                            let rel = ev.row.saturating_sub(border.parent_rect.y) as f32;
                            rel / (border.parent_rect.height.max(1) as f32)
                        }
                    };
                    return InputOutcome::Send(ClientMsg::Action(
                        CommandAction::SetBranchRatio {
                            path: border.branch_path.clone(),
                            ratio,
                        },
                    ));
                }

                if let Some(ref mut drag) = self.mouse.dragging_tab {
                    drag.moved = true;
                    if hits.tab_bar_rect.contains(ev.column, ev.row) {
                        drag.target_index = hits
                            .tab_rects
                            .iter()
                            .position(|(_, rect)| rect.contains(ev.column, ev.row));
                    } else {
                        drag.target_index = None;
                    }
                    return InputOutcome::Redraw;
                }

                // Route drag to the split that captured the initial MouseDown.
                if let Some((ref sid, rect, mode)) = self.mouse.mouse_capture {
                    let lc = ev
                        .column
                        .clamp(rect.x, rect.right().saturating_sub(1))
                        - rect.x;
                    let lr = ev
                        .row
                        .clamp(rect.y, rect.bottom().saturating_sub(1))
                        - rect.y;
                    if let Some(bytes) = encode_mouse_event(ev, lc, lr, mode) {
                        return InputOutcome::Send(ClientMsg::InputBytes {
                            split_id: sid.clone(),
                            bytes,
                        });
                    }
                    return InputOutcome::None;
                }

                self.drag_split_selection(ev, grids, now)
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if self.mouse.dragging_border.take().is_some() {
                    return InputOutcome::None;
                }

                if let Some(drag) = self.mouse.dragging_tab.take() {
                    if hits.tab_bar_rect.contains(ev.column, ev.row) {
                        for (idx, (tid, rect)) in hits.tab_rects.iter().enumerate() {
                            if rect.contains(ev.column, ev.row) && tid != &drag.tab_id {
                                return InputOutcome::Send(ClientMsg::Action(
                                    CommandAction::ReorderTab {
                                        tab_id: drag.tab_id,
                                        target_index: idx,
                                    },
                                ));
                            }
                        }
                    }
                    return if drag.moved {
                        InputOutcome::Redraw
                    } else {
                        InputOutcome::None
                    };
                }

                if let Some(outcome) = self.finish_split_selection() {
                    return outcome;
                }

                if let Some((sid, rect, mode)) = self.mouse.mouse_capture.take() {
                    let lc = ev
                        .column
                        .clamp(rect.x, rect.right().saturating_sub(1))
                        - rect.x;
                    let lr = ev
                        .row
                        .clamp(rect.y, rect.bottom().saturating_sub(1))
                        - rect.y;
                    if let Some(bytes) = encode_mouse_event(ev, lc, lr, mode) {
                        return InputOutcome::Send(ClientMsg::InputBytes {
                            split_id: sid,
                            bytes,
                        });
                    }
                    return InputOutcome::None;
                }

                if !ev.modifiers.contains(KeyModifiers::SHIFT) {
                    if let Some(split) = s.splits.iter().find(|sp| sp.rect.contains(ev.column, ev.row))
                    {
                        if split.mouse_mode != MouseMode::None {
                            let lc = ev.column - split.rect.x;
                            let lr = ev.row - split.rect.y;
                            if let Some(bytes) = encode_mouse_event(ev, lc, lr, split.mouse_mode) {
                                return InputOutcome::Send(ClientMsg::InputBytes {
                                    split_id: split.id.clone(),
                                    bytes,
                                });
                            }
                        }
                    }
                }

                InputOutcome::None
            }
            MouseEventKind::Down(_) => {
                if !ev.modifiers.contains(KeyModifiers::SHIFT) {
                    if let Some(split) = s.splits.iter().find(|sp| sp.rect.contains(ev.column, ev.row))
                    {
                        if split.mouse_mode != MouseMode::None {
                            let lc = ev.column - split.rect.x;
                            let lr = ev.row - split.rect.y;
                            if let Some(bytes) = encode_mouse_event(ev, lc, lr, split.mouse_mode) {
                                self.mouse.mouse_capture =
                                    Some((split.id.clone(), split.rect, split.mouse_mode));
                                return InputOutcome::Send(ClientMsg::InputBytes {
                                    split_id: split.id.clone(),
                                    bytes,
                                });
                            }
                        }
                    }
                }
                InputOutcome::None
            }
            MouseEventKind::Drag(_) => {
                if let Some((ref sid, rect, mode)) = self.mouse.mouse_capture {
                    let lc = ev
                        .column
                        .clamp(rect.x, rect.right().saturating_sub(1))
                        - rect.x;
                    let lr = ev
                        .row
                        .clamp(rect.y, rect.bottom().saturating_sub(1))
                        - rect.y;
                    if let Some(bytes) = encode_mouse_event(ev, lc, lr, mode) {
                        return InputOutcome::Send(ClientMsg::InputBytes {
                            split_id: sid.clone(),
                            bytes,
                        });
                    }
                    return InputOutcome::None;
                }
                if !ev.modifiers.contains(KeyModifiers::SHIFT) {
                    if let Some(split) = s.splits.iter().find(|sp| sp.rect.contains(ev.column, ev.row))
                    {
                        if split.mouse_mode != MouseMode::None {
                            let lc = ev.column - split.rect.x;
                            let lr = ev.row - split.rect.y;
                            if let Some(bytes) = encode_mouse_event(ev, lc, lr, split.mouse_mode) {
                                return InputOutcome::Send(ClientMsg::InputBytes {
                                    split_id: split.id.clone(),
                                    bytes,
                                });
                            }
                        }
                    }
                }
                InputOutcome::None
            }
            MouseEventKind::Up(_) => {
                if let Some((sid, rect, mode)) = self.mouse.mouse_capture.take() {
                    let lc = ev
                        .column
                        .clamp(rect.x, rect.right().saturating_sub(1))
                        - rect.x;
                    let lr = ev
                        .row
                        .clamp(rect.y, rect.bottom().saturating_sub(1))
                        - rect.y;
                    if let Some(bytes) = encode_mouse_event(ev, lc, lr, mode) {
                        return InputOutcome::Send(ClientMsg::InputBytes {
                            split_id: sid,
                            bytes,
                        });
                    }
                    return InputOutcome::None;
                }
                if !ev.modifiers.contains(KeyModifiers::SHIFT) {
                    if let Some(split) = s.splits.iter().find(|sp| sp.rect.contains(ev.column, ev.row))
                    {
                        if split.mouse_mode != MouseMode::None {
                            let lc = ev.column - split.rect.x;
                            let lr = ev.row - split.rect.y;
                            if let Some(bytes) = encode_mouse_event(ev, lc, lr, split.mouse_mode) {
                                return InputOutcome::Send(ClientMsg::InputBytes {
                                    split_id: split.id.clone(),
                                    bytes,
                                });
                            }
                        }
                    }
                }
                InputOutcome::None
            }
            MouseEventKind::ScrollUp => {
                self.mouse.selecting = None;
                if let Some(split) = s.splits.iter().find(|sp| sp.rect.contains(ev.column, ev.row))
                {
                    if self.split_searches.contains_key(&split.id) {
                        return InputOutcome::Send(ClientMsg::ScrollViewport {
                            split_id: split.id.clone(),
                            delta: 3,
                        });
                    }
                    if split.mouse_mode != MouseMode::None && !ev.modifiers.contains(KeyModifiers::SHIFT) {
                        let lc = ev.column - split.rect.x;
                        let lr = ev.row - split.rect.y;
                        if let Some(bytes) = encode_mouse_event(ev, lc, lr, split.mouse_mode) {
                            return InputOutcome::Send(ClientMsg::InputBytes {
                                split_id: split.id.clone(),
                                bytes,
                            });
                        }
                    }
                    let target_id = split.id.clone();
                    let needs_focus = target_id != s.focused_split;
                    let mut sb = ScrollbackState::new(target_id.clone());
                    sb.exit_at_bottom = true;
                    sb.awaiting_focus = needs_focus;
                    self.set_overlay(OverlayState::Scrollback(Box::new(sb)));
                    let mut msgs = Vec::with_capacity(if needs_focus { 3 } else { 2 });
                    if needs_focus {
                        msgs.push(ClientMsg::Action(CommandAction::FocusSplit(target_id.clone())));
                    }
                    msgs.push(ClientMsg::Scrollback {
                        split_id: target_id.clone(),
                        action: ScrollbackAction::Enter {
                            scroll_page_up: false,
                        },
                    });
                    msgs.push(ClientMsg::Scrollback {
                        split_id: target_id,
                        action: ScrollbackAction::ScrollViewportLines(3),
                    });
                    return InputOutcome::SendMany(msgs);
                }
                InputOutcome::None
            }
            MouseEventKind::Moved => self.handle_hover_focus(ev, s, hits, false),
            MouseEventKind::ScrollDown => {
                self.mouse.selecting = None;
                if let Some(split) = s.splits.iter().find(|sp| sp.rect.contains(ev.column, ev.row))
                {
                    if self.split_searches.contains_key(&split.id) {
                        return InputOutcome::Send(ClientMsg::ScrollViewport {
                            split_id: split.id.clone(),
                            delta: -3,
                        });
                    }
                    if split.mouse_mode != MouseMode::None && !ev.modifiers.contains(KeyModifiers::SHIFT) {
                        let lc = ev.column - split.rect.x;
                        let lr = ev.row - split.rect.y;
                        if let Some(bytes) = encode_mouse_event(ev, lc, lr, split.mouse_mode) {
                            return InputOutcome::Send(ClientMsg::InputBytes {
                                split_id: split.id.clone(),
                                bytes,
                            });
                        }
                    }
                    return InputOutcome::Send(ClientMsg::ScrollViewport {
                        split_id: split.id.clone(),
                        delta: -3,
                    });
                }
                InputOutcome::None
            }
            _ => InputOutcome::None,
        }
    }

    fn start_split_selection(
        &mut self,
        ev: MouseEvent,
        s: &UiSnapshot,
        grids: &HashMap<SplitId, SplitGrid>,
        now: Instant,
        focus_unfocused: bool,
    ) -> InputOutcome {
        if let Some(split) = s.splits.iter().find(|sp| sp.rect.contains(ev.column, ev.row)) {
            let lx = ev.column - split.rect.x;
            let ly = ev.row - split.rect.y;
            let count = match self.mouse.last_click.as_ref() {
                Some(prev)
                    if prev.split_id == split.id
                        && prev.row == ly
                        && prev.col.abs_diff(lx) <= 1
                        && now.saturating_duration_since(prev.at) <= MULTI_CLICK_WINDOW =>
                {
                    (prev.count % 3) + 1
                }
                _ => 1,
            };
            self.mouse.last_click = Some(LastClick {
                at: now,
                split_id: split.id.clone(),
                col: lx,
                row: ly,
                count,
            });

            let grid = grids.get(&split.id);
            let anchor_line = grid_line_for_viewport_row(grid, ly);
            let (mode, anchor_start, anchor_end) = match count {
                2 => {
                    let (ws, we) = word_bounds_at(grid, split.rect, lx, ly);
                    (SelectionMode::Word, (ws, anchor_line), (we, anchor_line))
                }
                3 => {
                    let (ls, le) = line_bounds_at(grid, split.rect);
                    (SelectionMode::Line, (ls, anchor_line), (le, anchor_line))
                }
                _ => (SelectionMode::Char, (lx, anchor_line), (lx, anchor_line)),
            };

            self.mouse.selecting = Some(TextSelection {
                split_id: split.id.clone(),
                rect: split.rect,
                mode,
                anchor_start,
                anchor_end,
                start: anchor_start,
                end: anchor_end,
                active_drag: true,
                last_local_col: lx,
                last_local_row: ly,
                left_top_row: ly > 0,
                left_bottom_row: ly < split.rect.height.saturating_sub(1),
                edge_scrolled: false,
                edge_scroll: None,
                last_history_size: grid.map(|g| g.history_size),
            });

            if focus_unfocused && !split.focused {
                return InputOutcome::Send(ClientMsg::Action(CommandAction::FocusSplit(
                    split.id.clone(),
                )));
            }
            if mode != SelectionMode::Char {
                return InputOutcome::Redraw;
            }
        }
        InputOutcome::None
    }

    fn drag_split_selection(
        &mut self,
        ev: MouseEvent,
        grids: &HashMap<SplitId, SplitGrid>,
        now: Instant,
    ) -> InputOutcome {
        let mut scroll_cmd: Option<(SplitId, i32)> = None;
        let updated = if let Some(ref mut sel) = self.mouse.selecting {
            if !sel.active_drag {
                false
            } else {
                let lc = ev
                    .column
                    .clamp(sel.rect.x, sel.rect.right().saturating_sub(1))
                    - sel.rect.x;
                let lr = ev
                    .row
                    .clamp(sel.rect.y, sel.rect.bottom().saturating_sub(1))
                    - sel.rect.y;
                sel.last_local_col = lc;
                sel.last_local_row = lr;
                if ev.row > sel.rect.y {
                    sel.left_top_row = true;
                }
                if ev.row < sel.rect.bottom().saturating_sub(1) {
                    sel.left_bottom_row = true;
                }

                let grid = grids.get(&sel.split_id);
                update_selection_endpoints(sel, lc, lr, grid);

                if let Some((delta, immediate)) = desired_edge_scroll(sel, ev.row) {
                    if can_scroll_grid(grid, delta) {
                        match sel.edge_scroll {
                            Some(ref mut existing) if existing.delta.signum() == delta.signum() => {
                                existing.delta = delta;
                                if immediate && !sel.edge_scrolled {
                                    existing.next_tick = existing.next_tick.min(now);
                                }
                            }
                            _ => {
                                sel.edge_scroll = Some(EdgeScrollState {
                                    delta,
                                    next_tick: if immediate {
                                        now
                                    } else {
                                        now + EDGE_SCROLL_EDGE_ROW_DELAY
                                    },
                                });
                            }
                        }
                    } else {
                        sel.edge_scroll = None;
                    }
                } else {
                    sel.edge_scroll = None;
                }

                if let Some(ref mut es) = sel.edge_scroll {
                    if es.next_tick <= now {
                        es.next_tick = now + EDGE_SCROLL_INTERVAL;
                        sel.edge_scrolled = true;
                        scroll_cmd = Some((sel.split_id.clone(), es.delta));
                    }
                }
                true
            }
        } else {
            false
        };

        if let Some((split_id, delta)) = scroll_cmd {
            return InputOutcome::Send(self.build_drag_scroll_msg(&split_id, delta));
        }
        if updated {
            InputOutcome::Redraw
        } else {
            InputOutcome::None
        }
    }

    fn finish_split_selection(&mut self) -> Option<InputOutcome> {
        let sel = self.mouse.selecting.as_mut()?;
        if sel.active_drag {
            sel.active_drag = false;
            sel.edge_scroll = None;
            if sel.mode != SelectionMode::Char || sel.start != sel.end {
                let ((sc, sr), (ec, er)) = normalized_bounds(sel.start, sel.end);
                return Some(InputOutcome::SendMany(vec![ClientMsg::CopySelection {
                    split_id: sel.split_id.clone(),
                    start_col: sc,
                    start_row: sr,
                    end_col: ec,
                    end_row: er,
                }]));
            }
        }
        self.mouse.selecting = None;
        Some(InputOutcome::Redraw)
    }

    fn build_drag_scroll_msg(&self, split_id: &SplitId, delta: i32) -> ClientMsg {
        if matches!(self.overlay, OverlayState::Scrollback(_)) {
            ClientMsg::Scrollback {
                split_id: split_id.clone(),
                action: ScrollbackAction::ScrollViewportLines(delta),
            }
        } else {
            ClientMsg::ScrollViewport {
                split_id: split_id.clone(),
                delta,
            }
        }
    }

    pub fn next_drag_scroll_at(&self) -> Option<Instant> {
        self.mouse
            .selecting
            .as_ref()
            .filter(|s| s.active_drag)
            .and_then(|s| s.edge_scroll.map(|e| e.next_tick))
    }

    pub fn poll_drag_scroll(&mut self, grids: &HashMap<SplitId, SplitGrid>) -> InputOutcome {
        self.poll_drag_scroll_at(grids, Instant::now())
    }

    pub fn poll_drag_scroll_at(
        &mut self,
        grids: &HashMap<SplitId, SplitGrid>,
        now: Instant,
    ) -> InputOutcome {
        let mut scroll_cmd: Option<(SplitId, i32)> = None;
        if let Some(ref mut sel) = self.mouse.selecting {
            if !sel.active_drag {
                sel.edge_scroll = None;
                return InputOutcome::None;
            }
            if let Some(es) = sel.edge_scroll {
                if es.next_tick <= now {
                    let grid = grids.get(&sel.split_id);
                    if can_scroll_grid(grid, es.delta) {
                        sel.edge_scroll = Some(EdgeScrollState {
                            delta: es.delta,
                            next_tick: now + EDGE_SCROLL_INTERVAL,
                        });
                        sel.edge_scrolled = true;
                        scroll_cmd = Some((sel.split_id.clone(), es.delta));
                    } else {
                        sel.edge_scroll = None;
                    }
                }
            }
        }
        if let Some((split_id, delta)) = scroll_cmd {
            return InputOutcome::Send(self.build_drag_scroll_msg(&split_id, delta));
        }
        InputOutcome::None
    }

    pub fn on_grid_damage(
        &mut self,
        split_id: &SplitId,
        grid: Option<&SplitGrid>,
    ) -> Option<ClientMsg> {
        if let Some(ref mut sel) = self.mouse.selecting {
            if &sel.split_id == split_id {
                if let Some(g) = grid {
                    if let Some(prev_hist) = sel.last_history_size {
                        if g.history_size > prev_hist {
                            let delta = (g.history_size - prev_hist).min(i32::MAX as u32) as i32;
                            sel.anchor_start.1 -= delta;
                            sel.anchor_end.1 -= delta;
                            sel.start.1 -= delta;
                            sel.end.1 -= delta;
                        }
                    }
                    sel.last_history_size = Some(g.history_size);
                }
                if sel.active_drag {
                    update_selection_endpoints(sel, sel.last_local_col, sel.last_local_row, grid);
                    if sel
                        .edge_scroll
                        .is_some_and(|es| !can_scroll_grid(grid, es.delta))
                    {
                        sel.edge_scroll = None;
                    }
                }
            }
        }
        if let OverlayState::Scrollback(ref mut sb) = self.overlay {
            if &sb.split_id == split_id {
                if let Some(g) = grid {
                    if g.display_offset > 0 {
                        sb.saw_nonzero_offset = true;
                    } else if sb.exit_at_bottom && sb.exit_on_bottom_damage {
                        let sid = sb.split_id.clone();
                        self.overlay = OverlayState::None;
                        return Some(ClientMsg::Scrollback {
                            split_id: sid,
                            action: ScrollbackAction::Exit,
                        });
                    }
                }
            }
        }
        None
    }

    pub fn stop_drag_scroll(&mut self) {
        if let Some(ref mut sel) = self.mouse.selecting {
            sel.edge_scroll = None;
        }
    }

    fn handle_hover_focus(
        &mut self,
        ev: MouseEvent,
        s: &UiSnapshot,
        hits: &HitRegions,
        ignore_search_pill: bool,
    ) -> InputOutcome {
        if !self.config.focus_follows_mouse
            || self.mouse.dragging_border.is_some()
            || self.mouse.dragging_tab.is_some()
            || self.mouse.selecting.is_some()
            || self.mouse.mouse_capture.is_some()
            || hits.tab_bar_rect.contains(ev.column, ev.row)
            || (ignore_search_pill
                && hits
                    .search_pill_rect
                    .is_some_and(|r| r.contains(ev.column, ev.row)))
        {
            return InputOutcome::None;
        }
        if let Some(split) = s.splits.iter().find(|sp| sp.rect.contains(ev.column, ev.row)) {
            if split.id != s.focused_split {
                if self.last_hover_split.as_ref() != Some(&split.id) {
                    self.last_hover_split = Some(split.id.clone());
                    return InputOutcome::Send(ClientMsg::Action(CommandAction::FocusSplit(
                        split.id.clone(),
                    )));
                }
            } else {
                self.last_hover_split = None;
            }
        }
        InputOutcome::None
    }

    fn handle_visible_screen_search_mouse(
        &mut self,
        ev: MouseEvent,
        snap: Option<&UiSnapshot>,
        hits: &HitRegions,
        grids: &HashMap<SplitId, SplitGrid>,
        now: Instant,
    ) -> InputOutcome {
        let Some(s) = snap else {
            return InputOutcome::None;
        };
        if hits
            .search_pill_rect
            .is_some_and(|r| r.contains(ev.column, ev.row))
            && matches!(ev.kind, MouseEventKind::Down(_))
        {
            return InputOutcome::None;
        }
        match ev.kind {
            MouseEventKind::Moved => self.handle_hover_focus(ev, s, hits, true),
            MouseEventKind::Down(MouseButton::Left) => {
                if hits.tab_bar_rect.contains(ev.column, ev.row) {
                    self.mouse.clear();
                    for (tid, rect) in &hits.tab_rects {
                        if rect.contains(ev.column, ev.row) {
                            let prev = std::mem::replace(&mut self.overlay, OverlayState::None);
                            if let OverlayState::VisibleScreenSearch {
                                return_to_scrollback: Some(sb),
                                ..
                            } = prev
                            {
                                return InputOutcome::SendMany(vec![
                                    ClientMsg::Scrollback {
                                        split_id: sb.split_id,
                                        action: ScrollbackAction::Exit,
                                    },
                                    ClientMsg::Action(CommandAction::FocusTab(tid.clone())),
                                ]);
                            }
                            return InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(
                                tid.clone(),
                            )));
                        }
                    }
                    return InputOutcome::None;
                }
                self.start_split_selection(ev, s, grids, now, true)
            }
            MouseEventKind::Drag(MouseButton::Left) => self.drag_split_selection(ev, grids, now),
            MouseEventKind::Up(MouseButton::Left) => {
                self.finish_split_selection().unwrap_or(InputOutcome::None)
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                if let Some(split) = s.splits.iter().find(|sp| sp.rect.contains(ev.column, ev.row)) {
                    let delta = if matches!(ev.kind, MouseEventKind::ScrollUp) {
                        3
                    } else {
                        -3
                    };
                    let refresh = match &self.overlay {
                        OverlayState::VisibleScreenSearch { query, mode, .. }
                            if !query.is_empty() || matches!(mode, SearchMode::Preset(_)) =>
                        {
                            Some(ClientMsg::SearchVisibleSplits {
                                query: query.text.clone(),
                                mode: *mode,
                            })
                        }
                        _ => None,
                    };
                    let scroll_msg = ClientMsg::ScrollViewport {
                        split_id: split.id.clone(),
                        delta,
                    };
                    if let Some(search_msg) = refresh {
                        return InputOutcome::SendMany(vec![scroll_msg, search_msg]);
                    }
                    return InputOutcome::Send(scroll_msg);
                }
                InputOutcome::None
            }
            _ => InputOutcome::None,
        }
    }

    fn handle_scrollback_mouse(
        &mut self,
        ev: MouseEvent,
        snap: Option<&UiSnapshot>,
        hits: &HitRegions,
        grids: &HashMap<SplitId, SplitGrid>,
        now: Instant,
    ) -> InputOutcome {
        let Some(s) = snap else {
            return InputOutcome::None;
        };
        let sb_split_id = match &self.overlay {
            OverlayState::Scrollback(sb) => sb.split_id.clone(),
            _ => return InputOutcome::None,
        };
        if hits
            .search_pill_rect
            .is_some_and(|r| r.contains(ev.column, ev.row))
            && matches!(ev.kind, MouseEventKind::Down(_))
        {
            return InputOutcome::None;
        }
        match ev.kind {
            MouseEventKind::ScrollUp => {
                if let Some(split) = s.splits.iter().find(|sp| sp.rect.contains(ev.column, ev.row))
                {
                    if split.id == sb_split_id {
                        if let OverlayState::Scrollback(ref mut sb) = self.overlay {
                            sb.exit_on_bottom_damage = false;
                        }
                        return InputOutcome::Send(ClientMsg::Scrollback {
                            split_id: sb_split_id,
                            action: ScrollbackAction::ScrollViewportLines(3),
                        });
                    }
                    if split.mouse_mode == MouseMode::None
                        || ev.modifiers.contains(KeyModifiers::SHIFT)
                    {
                        let target_id = split.id.clone();
                        let mut sb = ScrollbackState::new(target_id.clone());
                        sb.exit_at_bottom = true;
                        sb.awaiting_focus = target_id != s.focused_split;
                        self.mouse.clear();
                        self.overlay = OverlayState::Scrollback(Box::new(sb));
                        let mut msgs = Vec::with_capacity(4);
                        msgs.push(ClientMsg::Scrollback {
                            split_id: sb_split_id,
                            action: ScrollbackAction::Exit,
                        });
                        if target_id != s.focused_split {
                            msgs.push(ClientMsg::Action(CommandAction::FocusSplit(
                                target_id.clone(),
                            )));
                        }
                        msgs.push(ClientMsg::Scrollback {
                            split_id: target_id.clone(),
                            action: ScrollbackAction::Enter {
                                scroll_page_up: false,
                            },
                        });
                        msgs.push(ClientMsg::Scrollback {
                            split_id: target_id,
                            action: ScrollbackAction::ScrollViewportLines(3),
                        });
                        return InputOutcome::SendMany(msgs);
                    }
                }
                InputOutcome::None
            }
            MouseEventKind::ScrollDown => {
                if s.splits
                    .iter()
                    .find(|sp| sp.id == sb_split_id)
                    .is_some_and(|sp| sp.rect.contains(ev.column, ev.row))
                {
                    let (exit_at_bottom, saw_nonzero) = match &self.overlay {
                        OverlayState::Scrollback(sb) => {
                            (sb.exit_at_bottom, sb.saw_nonzero_offset)
                        }
                        _ => (false, false),
                    };
                    if exit_at_bottom {
                        let should_exit_now = grids
                            .get(&sb_split_id)
                            .is_some_and(|g| g.history_size == 0 || (saw_nonzero && g.display_offset <= 3));
                        if should_exit_now {
                            self.mouse.clear();
                            self.overlay = OverlayState::None;
                            return InputOutcome::Send(ClientMsg::Scrollback {
                                split_id: sb_split_id,
                                action: ScrollbackAction::Exit,
                            });
                        }
                        if let OverlayState::Scrollback(ref mut sb) = self.overlay {
                            sb.exit_on_bottom_damage = true;
                        }
                    }
                    return InputOutcome::Send(ClientMsg::Scrollback {
                        split_id: sb_split_id,
                        action: ScrollbackAction::ScrollViewportLines(-3),
                    });
                }
                InputOutcome::None
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if hits.tab_bar_rect.contains(ev.column, ev.row) {
                    self.mouse.clear();
                    for (tid, rect) in &hits.tab_rects {
                        if rect.contains(ev.column, ev.row) {
                            self.overlay = OverlayState::None;
                            return InputOutcome::SendMany(vec![
                                ClientMsg::Scrollback {
                                    split_id: sb_split_id,
                                    action: ScrollbackAction::Exit,
                                },
                                ClientMsg::Action(CommandAction::FocusTab(tid.clone())),
                            ]);
                        }
                    }
                    return InputOutcome::None;
                }
                if let Some(split) = s.splits.iter().find(|sp| sp.rect.contains(ev.column, ev.row)) {
                    if split.id == sb_split_id {
                        let _ = self.start_split_selection(ev, s, grids, now, false);
                        let col = ev.column - split.rect.x;
                        let row = ev.row - split.rect.y;
                        return InputOutcome::Send(ClientMsg::Scrollback {
                            split_id: sb_split_id,
                            action: ScrollbackAction::GotoViewportPos { col, row },
                        });
                    }
                    self.mouse.clear();
                    self.overlay = OverlayState::None;
                    return InputOutcome::SendMany(vec![
                        ClientMsg::Scrollback {
                            split_id: sb_split_id,
                            action: ScrollbackAction::Exit,
                        },
                        ClientMsg::Action(CommandAction::FocusSplit(split.id.clone())),
                    ]);
                }
                InputOutcome::None
            }
            MouseEventKind::Drag(MouseButton::Left) => self.drag_split_selection(ev, grids, now),
            MouseEventKind::Up(MouseButton::Left) => {
                self.finish_split_selection().unwrap_or(InputOutcome::None)
            }
            _ => InputOutcome::None,
        }
    }
}

fn take_count(buf: &mut String) -> u32 {
    if buf.is_empty() {
        1
    } else {
        let val = buf.parse::<u32>().unwrap_or(1).clamp(1, 10_000);
        buf.clear();
        val
    }
}

fn take_explicit_count(buf: &mut String) -> Option<u32> {
    if buf.is_empty() {
        None
    } else {
        let val = buf.parse::<u32>().unwrap_or(1).clamp(1, 100_000);
        buf.clear();
        Some(val)
    }
}

fn reverse_find_kind(kind: CharFindKind) -> CharFindKind {
    match kind {
        CharFindKind::Forward => CharFindKind::Backward,
        CharFindKind::Backward => CharFindKind::Forward,
        CharFindKind::TillForward => CharFindKind::TillBackward,
        CharFindKind::TillBackward => CharFindKind::TillForward,
    }
}

fn focus_relative_tab(snap: Option<&UiSnapshot>, delta: isize) -> InputOutcome {
    let Some(s) = snap else {
        return InputOutcome::Redraw;
    };
    if s.tabs.len() <= 1 {
        return InputOutcome::Redraw;
    }
    let cur_idx = s.tabs.iter().position(|t| t.is_active).unwrap_or(0) as isize;
    let len = s.tabs.len() as isize;
    let next_idx = (cur_idx + delta).rem_euclid(len) as usize;
    InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(
        s.tabs[next_idx].id.clone(),
    )))
}

fn focus_relative_window(snap: Option<&UiSnapshot>, delta: isize) -> InputOutcome {
    let Some(s) = snap else {
        return InputOutcome::Redraw;
    };
    if s.windows.len() <= 1 {
        return InputOutcome::Redraw;
    }
    let cur_idx = s.windows.iter().position(|w| w.is_current).unwrap_or(0) as isize;
    let len = s.windows.len() as isize;
    let next_idx = (cur_idx + delta).rem_euclid(len) as usize;
    InputOutcome::Send(ClientMsg::Action(CommandAction::SwitchWindow(
        s.windows[next_idx].name.clone(),
    )))
}

fn effective_key_modifiers(ev: &KeyEvent) -> KeyModifiers {
    let mut mods = ev.modifiers;
    if let KeyCode::Char(c) = ev.code {
        if c.is_ascii_uppercase()
            && mods.intersects(
                KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::META,
            )
        {
            mods |= KeyModifiers::SHIFT;
        }
    }
    mods
}

fn matches_cycle_modifier_key(code: KeyCode, cycle_mods: KeyModifiers) -> bool {
    let KeyCode::Modifier(m) = code else {
        return false;
    };
    (cycle_mods.contains(KeyModifiers::SUPER)
        && matches!(
            m,
            ModifierKeyCode::LeftSuper
                | ModifierKeyCode::RightSuper
                | ModifierKeyCode::LeftMeta
                | ModifierKeyCode::RightMeta
                | ModifierKeyCode::LeftHyper
                | ModifierKeyCode::RightHyper
        ))
        || (cycle_mods.contains(KeyModifiers::ALT)
            && matches!(m, ModifierKeyCode::LeftAlt | ModifierKeyCode::RightAlt))
        || (cycle_mods.contains(KeyModifiers::CONTROL)
            && matches!(
                m,
                ModifierKeyCode::LeftControl | ModifierKeyCode::RightControl
            ))
}

fn typed_char(c: char, modifiers: KeyModifiers) -> char {
    if modifiers.contains(KeyModifiers::SHIFT) && c.is_ascii_lowercase() {
        c.to_ascii_uppercase()
    } else {
        c
    }
}

fn combo_matches_backward(
    combo: &KeyCombo,
    key: &KeyEvent,
    allow_unmod_shift_p: bool,
) -> bool {
    let eff_mods = effective_key_modifiers(key);
    let code_matches = match (combo.code, key.code) {
        (KeyCode::Char(a), KeyCode::Char(b)) => a.eq_ignore_ascii_case(&b),
        (KeyCode::Tab, KeyCode::BackTab) => true,
        (a, b) => a == b,
    };
    if !code_matches {
        return false;
    }
    let want_mods = combo.modifiers | KeyModifiers::SHIFT;
    eff_mods == want_mods
        || (combo.code == KeyCode::Tab && key.code == KeyCode::BackTab && eff_mods == combo.modifiers)
        || (allow_unmod_shift_p
            && eff_mods == KeyModifiers::SHIFT
            && matches!(key.code, KeyCode::Char('p' | 'P')))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CharClass {
    Space,
    Word,
    Punct,
}

fn classify_char(ch: char) -> CharClass {
    if ch.is_whitespace() || ch == '\0' {
        CharClass::Space
    } else if ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/' | '~') {
        CharClass::Word
    } else {
        CharClass::Punct
    }
}

fn grid_cell_at(grid: &SplitGrid, col: u16, row: u16) -> Option<&crate::renderer::GridCell> {
    if col >= grid.cols || row >= grid.rows {
        return None;
    }
    grid.cells
        .get(row as usize * grid.cols as usize + col as usize)
}

fn cell_is_spacer(grid: &SplitGrid, col: u16, row: u16) -> bool {
    grid_cell_at(grid, col, row).is_some_and(|c| c.flags & FLAG_WIDE_CHAR_SPACER != 0)
}

fn cell_class(grid: &SplitGrid, col: u16, row: u16) -> CharClass {
    let mut c = col;
    if c > 0 && cell_is_spacer(grid, c, row) {
        c -= 1;
    }
    let ch = grid_cell_at(grid, c, row).map(|cell| cell.ch).unwrap_or(' ');
    classify_char(ch)
}

fn word_bounds_at(grid: Option<&SplitGrid>, rect: Rect, col: u16, row: u16) -> (u16, u16) {
    let max_col = grid
        .map(|g| g.cols)
        .unwrap_or(rect.width)
        .saturating_sub(1);
    let Some(g) = grid.filter(|g| row < g.rows && g.cols > 0) else {
        let clamped = col.min(max_col);
        return (clamped, clamped);
    };
    let mut c = col.min(max_col);
    if c > 0 && cell_is_spacer(g, c, row) {
        c -= 1;
    }
    let target = cell_class(g, c, row);
    let mut start = c;
    while start > 0 && cell_class(g, start - 1, row) == target {
        start -= 1;
    }
    let mut end = c;
    while end < max_col && cell_class(g, end + 1, row) == target {
        end += 1;
    }
    (start, end)
}

fn line_bounds_at(grid: Option<&SplitGrid>, rect: Rect) -> (u16, u16) {
    let max_col = grid
        .map(|g| g.cols)
        .unwrap_or(rect.width)
        .saturating_sub(1);
    (0, max_col)
}

fn grid_line_for_viewport_row(grid: Option<&SplitGrid>, local_row: u16) -> i32 {
    let disp = grid
        .map(|g| g.display_offset.min(i32::MAX as u32) as i32)
        .unwrap_or(0);
    local_row as i32 - disp
}

fn can_scroll_grid(grid: Option<&SplitGrid>, delta: i32) -> bool {
    if delta > 0 {
        grid.is_some_and(|g| g.display_offset < g.history_size)
    } else if delta < 0 {
        grid.is_some_and(|g| g.display_offset > 0)
    } else {
        false
    }
}

fn desired_edge_scroll(sel: &TextSelection, ev_row: u16) -> Option<(i32, bool)> {
    if ev_row < sel.rect.y {
        let overshoot = (sel.rect.y - ev_row) as i32;
        return Some((overshoot.clamp(1, 3), true));
    }
    if sel.rect.height > 1 && ev_row == sel.rect.y && (sel.left_top_row || sel.edge_scrolled) {
        return Some((1, false));
    }
    if ev_row >= sel.rect.bottom() {
        let overshoot = (ev_row - sel.rect.bottom() + 1) as i32;
        return Some((-overshoot.clamp(1, 3), true));
    }
    if sel.rect.height > 1
        && ev_row == sel.rect.bottom().saturating_sub(1)
        && (sel.left_bottom_row || sel.edge_scrolled)
    {
        return Some((-1, false));
    }
    None
}

fn update_selection_endpoints(
    sel: &mut TextSelection,
    lc: u16,
    lr: u16,
    grid: Option<&SplitGrid>,
) {
    let line = grid_line_for_viewport_row(grid, lr);
    match sel.mode {
        SelectionMode::Char => {
            sel.start = sel.anchor_start;
            sel.end = (lc, line);
        }
        SelectionMode::Word => {
            let (ws, we) = word_bounds_at(grid, sel.rect, lc, lr);
            if (line, lc) < (sel.anchor_start.1, sel.anchor_start.0) {
                sel.start = (ws, line);
                sel.end = sel.anchor_end;
            } else if (line, lc) > (sel.anchor_end.1, sel.anchor_end.0) {
                sel.start = sel.anchor_start;
                sel.end = (we, line);
            } else {
                sel.start = sel.anchor_start;
                sel.end = sel.anchor_end;
            }
        }
        SelectionMode::Line => {
            let (ls, le) = line_bounds_at(grid, sel.rect);
            let min_r = sel.anchor_start.1.min(line);
            let max_r = sel.anchor_start.1.max(line);
            sel.start = (ls, min_r);
            sel.end = (le, max_r);
        }
    }
}

fn normalized_bounds(a: (u16, i32), b: (u16, i32)) -> ((u16, i32), (u16, i32)) {
    if (a.1, a.0) <= (b.1, b.0) {
        (a, b)
    } else {
        (b, a)
    }
}

pub fn encode_mouse_event(
    ev: MouseEvent,
    local_col: u16,
    local_row: u16,
    mode: MouseMode,
) -> Option<Vec<u8>> {
    if mode == MouseMode::None {
        return None;
    }
    let mod_bits = (if ev.modifiers.contains(KeyModifiers::SHIFT) {
        4u8
    } else {
        0
    }) | (if ev.modifiers.contains(KeyModifiers::ALT) {
        8u8
    } else {
        0
    }) | (if ev.modifiers.contains(KeyModifiers::CONTROL) {
        16u8
    } else {
        0
    });

    let btn_num = |btn: MouseButton| -> u8 {
        match btn {
            MouseButton::Left => 0,
            MouseButton::Middle => 1,
            MouseButton::Right => 2,
        }
    };

    let (cb, is_release) = match ev.kind {
        MouseEventKind::Down(b) => (btn_num(b) | mod_bits, false),
        MouseEventKind::Up(b) => (btn_num(b) | mod_bits, true),
        MouseEventKind::Drag(b) => (btn_num(b) | 32 | mod_bits, false),
        MouseEventKind::ScrollUp => (64 | mod_bits, false),
        MouseEventKind::ScrollDown => (65 | mod_bits, false),
        _ => return None,
    };

    let c1 = local_col.saturating_add(1);
    let r1 = local_row.saturating_add(1);

    match mode {
        MouseMode::None => None,
        MouseMode::Sgr => {
            let suffix = if is_release { 'm' } else { 'M' };
            Some(format!("\x1b[<{cb};{c1};{r1}{suffix}").into_bytes())
        }
        MouseMode::Normal => {
            let normal_cb = if is_release { 3 | mod_bits } else { cb };
            let cx = (c1.min(223) as u8).saturating_add(32);
            let cy = (r1.min(223) as u8).saturating_add(32);
            Some(vec![0x1b, b'[', b'M', normal_cb.saturating_add(32), cx, cy])
        }
    }
}

fn augment_editing_key_with_os_mods(mut key: KeyEvent, os_mods: Option<KeyModifiers>) -> KeyEvent {
    if key.kind == KeyEventKind::Release
        || !key.modifiers.is_empty()
        || !matches!(
            key.code,
            KeyCode::Backspace | KeyCode::Delete | KeyCode::Left | KeyCode::Right
        )
    {
        return key;
    }
    if let Some(mods) = os_mods {
        if !mods.intersects(KeyModifiers::CONTROL | KeyModifiers::SHIFT) {
            if mods.intersects(KeyModifiers::SUPER | KeyModifiers::META) {
                key.modifiers |= KeyModifiers::SUPER;
            } else if mods.contains(KeyModifiers::ALT) {
                key.modifiers |= KeyModifiers::ALT;
            }
        }
    }
    key
}

/// Converts a `crossterm::event::KeyEvent` into VT/xterm input bytes for a PTY.
pub fn encode_key_event(key: KeyEvent) -> Option<Vec<u8>> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let super_key = key
        .modifiers
        .intersects(KeyModifiers::SUPER | KeyModifiers::META);
    let mod_mask = (if shift { 1u8 } else { 0 })
        + (if alt { 2u8 } else { 0 })
        + (if ctrl { 4u8 } else { 0 });

    let mut out = Vec::new();
    match key.code {
        KeyCode::Backspace | KeyCode::Char('\x08') => {
            if super_key && !ctrl && !alt {
                out.push(0x15);
            } else {
                if alt {
                    out.push(0x1b);
                }
                if ctrl {
                    out.push(0x08);
                } else {
                    out.push(0x7f);
                }
            }
        }
        KeyCode::Char(c) => {
            if ctrl {
                let lc = c.to_ascii_lowercase();
                if lc.is_ascii_lowercase() {
                    let b = (lc as u8) - b'a' + 1;
                    if alt {
                        out.push(0x1b);
                    }
                    out.push(b);
                } else if c == ' ' || c == '@' {
                    if alt {
                        out.push(0x1b);
                    }
                    out.push(0x00);
                } else {
                    if alt {
                        out.push(0x1b);
                    }
                    match c {
                        '[' => out.push(0x1b),
                        '\\' => out.push(0x1c),
                        ']' => out.push(0x1d),
                        '^' => out.push(0x1e),
                        '_' => out.push(0x1f),
                        '?' => out.push(0x7f),
                        _ => {
                            let mut buf = [0u8; 4];
                            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                        }
                    }
                }
            } else {
                let emitted = if shift && c.is_ascii_lowercase() {
                    c.to_ascii_uppercase()
                } else {
                    c
                };
                if alt {
                    out.push(0x1b);
                }
                let mut buf = [0u8; 4];
                out.extend_from_slice(emitted.encode_utf8(&mut buf).as_bytes());
            }
        }
        KeyCode::Null => {
            if alt {
                out.push(0x1b);
            }
            out.push(0x00);
        }
        KeyCode::Enter => {
            if shift || ctrl {
                out.extend_from_slice(format!("\x1b[13;{}u", mod_mask + 1).as_bytes());
            } else {
                if alt {
                    out.push(0x1b);
                }
                out.push(b'\r');
            }
        }
        KeyCode::Tab => {
            if shift {
                out.extend_from_slice(b"\x1b[Z");
            } else {
                out.push(b'\t');
            }
        }
        KeyCode::BackTab => out.extend_from_slice(b"\x1b[Z"),
        KeyCode::Esc => out.push(0x1b),
        KeyCode::Up => {
            if super_key && !ctrl && !alt && !shift {
                out.extend_from_slice(b"\x1b[1;9A");
            } else {
                out.extend_from_slice(csi_letter(b'A', mod_mask).as_bytes());
            }
        }
        KeyCode::Down => {
            if super_key && !ctrl && !alt && !shift {
                out.extend_from_slice(b"\x1b[1;9B");
            } else {
                out.extend_from_slice(csi_letter(b'B', mod_mask).as_bytes());
            }
        }
        KeyCode::Right => {
            if super_key && !ctrl && !alt && !shift {
                out.push(0x05);
            } else if alt && !ctrl && !super_key && !shift {
                out.extend_from_slice(b"\x1bf");
            } else {
                out.extend_from_slice(csi_letter(b'C', mod_mask).as_bytes());
            }
        }
        KeyCode::Left => {
            if super_key && !ctrl && !alt && !shift {
                out.push(0x01);
            } else if alt && !ctrl && !super_key && !shift {
                out.extend_from_slice(b"\x1bb");
            } else {
                out.extend_from_slice(csi_letter(b'D', mod_mask).as_bytes());
            }
        }
        KeyCode::Home => out.extend_from_slice(csi_letter(b'H', mod_mask).as_bytes()),
        KeyCode::End => out.extend_from_slice(csi_letter(b'F', mod_mask).as_bytes()),
        KeyCode::Insert => out.extend_from_slice(csi_tilde(2, mod_mask).as_bytes()),
        KeyCode::Delete => {
            if super_key && !ctrl && !alt && !shift {
                out.push(0x0b);
            } else if alt && !ctrl && !super_key && !shift {
                out.extend_from_slice(b"\x1bd");
            } else {
                out.extend_from_slice(csi_tilde(3, mod_mask).as_bytes());
            }
        }
        KeyCode::PageUp => out.extend_from_slice(csi_tilde(5, mod_mask).as_bytes()),
        KeyCode::PageDown => out.extend_from_slice(csi_tilde(6, mod_mask).as_bytes()),
        KeyCode::F(n) => {
            let seq = match n {
                1 => csi_ss3_or_mod(b'P', mod_mask),
                2 => csi_ss3_or_mod(b'Q', mod_mask),
                3 => csi_ss3_or_mod(b'R', mod_mask),
                4 => csi_ss3_or_mod(b'S', mod_mask),
                5 => csi_tilde(15, mod_mask),
                6 => csi_tilde(17, mod_mask),
                7 => csi_tilde(18, mod_mask),
                8 => csi_tilde(19, mod_mask),
                9 => csi_tilde(20, mod_mask),
                10 => csi_tilde(21, mod_mask),
                11 => csi_tilde(23, mod_mask),
                12 => csi_tilde(24, mod_mask),
                _ => return None,
            };
            out.extend_from_slice(seq.as_bytes());
        }
        _ => return None,
    }
    Some(out)
}

fn csi_letter(final_byte: u8, mod_mask: u8) -> String {
    if mod_mask == 0 {
        format!("\x1b[{}", final_byte as char)
    } else {
        format!("\x1b[1;{}{}", mod_mask + 1, final_byte as char)
    }
}

fn csi_ss3_or_mod(final_byte: u8, mod_mask: u8) -> String {
    if mod_mask == 0 {
        format!("\x1bO{}", final_byte as char)
    } else {
        format!("\x1b[1;{}{}", mod_mask + 1, final_byte as char)
    }
}

fn csi_tilde(code: u8, mod_mask: u8) -> String {
    if mod_mask == 0 {
        format!("\x1b[{code}~")
    } else {
        format!("\x1b[{code};{}~", mod_mask + 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use termul_core::{FavoriteId, WindowId};
    use termul_proto::SplitLayoutInfo;

    fn sample_snapshot() -> UiSnapshot {
        UiSnapshot {
            window_id: WindowId::from("w1"),
            window_name: "main".into(),
            windows: vec![],
            active_tab: TabId::from("t1"),
            tabs: vec![],
            focused_split: SplitId::from("s1"),
            zoomed: false,
            sync_typing: false,
            splits: vec![SplitLayoutInfo {
                id: SplitId::from("s1"),
                rect: Rect::new(0, 1, 80, 23),
                focused: true,
                cwd: "/tmp".into(),
                process_name: "zsh".into(),
                ssh: None,
                pending_reconnect_cmd: None,
                mouse_mode: MouseMode::None,
                pane_title: None,
            }],
            borders: vec![],
            focused_ssh: None,
            archive_count: 0,
            archived_tabs: vec![],
            favorites: vec![],
            ssh_hosts: vec![],
            recent_tabs: vec![],
        }
    }

    #[test]
    fn ctrl_space_prefix_and_cmd_shortcuts() {
        let snap = sample_snapshot();
        let mut ctrl = InputController::default();

        // Ctrl+Space then \ splits horizontally
        let out = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        assert!(matches!(out, InputOutcome::Redraw));
        assert!(ctrl.prefix_active);

        let out2 = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('\\'), KeyModifiers::NONE),
            Some(&snap),
        );
        assert!(!ctrl.prefix_active);
        assert!(matches!(
            out2,
            InputOutcome::Send(ClientMsg::Action(CommandAction::Split(Axis::Horizontal)))
        ));

        // Cmd+P opens RecentTabSwitcher in non-hold mode
        let out3 = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::SUPER),
            Some(&snap),
        );
        assert!(matches!(out3, InputOutcome::Redraw));
        assert!(matches!(
            ctrl.overlay,
            OverlayState::RecentTabSwitcher {
                selected: 0,
                hold_cycling: false
            }
        ));
        ctrl.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), Some(&snap));

        // Ctrl+Tab opens RecentTabSwitcher immediately in hold-cycling mode
        let out4 = ctrl.handle_key(
            KeyEvent::new(KeyCode::Tab, KeyModifiers::CONTROL),
            Some(&snap),
        );
        assert!(matches!(out4, InputOutcome::Redraw));
        assert!(matches!(
            ctrl.overlay,
            OverlayState::RecentTabSwitcher {
                selected: 0,
                hold_cycling: true
            }
        ));
    }

    #[test]
    fn encodes_ctrl_and_arrows() {
        assert_eq!(
            encode_key_event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(vec![0x03])
        );
        assert_eq!(
            encode_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)),
            Some(b"\x1b[A".to_vec())
        );
    }

    #[test]
    fn prefix_0_to_9_and_brackets_switch_tabs() {
        use termul_proto::TabSummary;
        let mut snap = sample_snapshot();
        snap.tabs = vec![
            TabSummary {
                id: TabId::from("t1"),
                title: "one".into(),
                pinned: false,
                is_favorite: false,
                split_count: 1,
                is_active: true,
                preview: None,
            },
            TabSummary {
                id: TabId::from("t2"),
                title: "two".into(),
                pinned: false,
                is_favorite: false,
                split_count: 1,
                is_active: false,
                preview: None,
            },
            TabSummary {
                id: TabId::from("t3"),
                title: "three".into(),
                pinned: false,
                is_favorite: false,
                split_count: 1,
                is_active: false,
                preview: None,
            },
        ];

        let mut ctrl = InputController::default();

        // Ctrl+Space 2 -> FocusTab("t2")
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        let out2 = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE),
            Some(&snap),
        );
        assert!(matches!(
            out2,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(ref id))) if id == &TabId::from("t2")
        ));

        // Ctrl+Space 0 -> FocusTab("t3") (last tab)
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        let out0 = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('0'), KeyModifiers::NONE),
            Some(&snap),
        );
        assert!(matches!(
            out0,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(ref id))) if id == &TabId::from("t3")
        ));

        // Ctrl+Space [ enters scrollback mode at current viewport
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        let enter_sb = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('['), KeyModifiers::NONE),
            Some(&snap),
        );
        assert!(matches!(
            enter_sb,
            InputOutcome::Send(ClientMsg::Scrollback {
                action: ScrollbackAction::Enter {
                    scroll_page_up: false
                },
                ..
            })
        ));
        assert!(matches!(ctrl.overlay, OverlayState::Scrollback(_)));
        let exit_sb = ctrl.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            exit_sb,
            InputOutcome::Send(ClientMsg::Scrollback {
                action: ScrollbackAction::Exit,
                ..
            })
        ));
        assert!(!ctrl.overlay.is_open());

        // Ctrl+Space { wraps from t1 to t3
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        let prev = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('{'), KeyModifiers::NONE),
            Some(&snap),
        );
        assert!(matches!(
            prev,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(ref id))) if id == &TabId::from("t3")
        ));

        // Ctrl+Space } and Ctrl+Space ] advance from t1 to t2
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        let next_brace = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('}'), KeyModifiers::NONE),
            Some(&snap),
        );
        assert!(matches!(
            next_brace,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(ref id))) if id == &TabId::from("t2")
        ));

        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        let next = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(']'), KeyModifiers::NONE),
            Some(&snap),
        );
        assert!(matches!(
            next,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(ref id))) if id == &TabId::from("t2")
        ));
    }

    #[test]
    fn custom_keys_and_sgr_mouse_forwarding() {
        let mut cfg = Config::default();
        cfg.keys.prefix = "ctrl+a".into();
        cfg.keys.quick_switcher = "alt+p".into();

        let mut snap = sample_snapshot();
        snap.splits[0].mouse_mode = MouseMode::Sgr;

        let mut ctrl = InputController::default();
        ctrl.apply_config(&cfg);

        // Custom prefix Ctrl+A then c -> NewTab
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
            Some(&snap),
        );
        assert!(ctrl.prefix_active);
        let out = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE),
            Some(&snap),
        );
        assert!(matches!(
            out,
            InputOutcome::Send(ClientMsg::Action(CommandAction::NewTab { .. }))
        ));

        // Custom Alt+P -> RecentTabSwitcher
        let out2 = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::ALT),
            Some(&snap),
        );
        assert!(matches!(out2, InputOutcome::Redraw));
        assert!(matches!(ctrl.overlay, OverlayState::RecentTabSwitcher { .. }));
        ctrl.overlay = OverlayState::None;

        // Mouse click inside SGR split forwards \x1b[<0;6;3M (local col=5,row=2 -> 1-based 6;3)
        let hits = HitRegions::default();
        let mev = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 5,
            row: 3,
            modifiers: KeyModifiers::NONE,
        };
        let empty_grids = HashMap::new();
        let mout = ctrl.handle_mouse(mev, Some(&snap), &hits, &empty_grids);
        assert!(matches!(
            mout,
            InputOutcome::Send(ClientMsg::InputBytes { ref bytes, .. }) if bytes == b"\x1b[<0;6;3M"
        ));

        // Holding Shift bypasses inner mouse forwarding so termul selection works
        let mev_shift = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 5,
            row: 3,
            modifiers: KeyModifiers::SHIFT,
        };
        let mout_shift = ctrl.handle_mouse(mev_shift, Some(&snap), &hits, &empty_grids);
        assert!(matches!(mout_shift, InputOutcome::None));
        assert!(ctrl.mouse.selecting.is_some());
    }

    #[test]
    fn bare_modifier_key_does_not_cancel_prefix_chord() {
        use crossterm::event::ModifierKeyCode;
        let snap = sample_snapshot();
        let mut ctrl = InputController::default();

        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        assert!(ctrl.prefix_active);

        // Pressing bare Shift must be ignored and keep prefix active
        let mod_out = ctrl.handle_key(
            KeyEvent::new(KeyCode::Modifier(ModifierKeyCode::LeftShift), KeyModifiers::SHIFT),
            Some(&snap),
        );
        assert!(matches!(mod_out, InputOutcome::None));
        assert!(ctrl.prefix_active);

        // Followed by 'A' -> opens ArchiveDrawer
        let out = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT),
            Some(&snap),
        );
        assert!(matches!(out, InputOutcome::Redraw));
        assert!(matches!(ctrl.overlay, OverlayState::ArchiveDrawer { .. }));
    }

    #[test]
    fn archive_drawer_typing_d_filters_instead_of_deleting_and_ctrl_c_closes() {
        use termul_proto::ArchivedTabSummary;
        let mut snap = sample_snapshot();
        snap.archive_count = 1;
        snap.archived_tabs.push(ArchivedTabSummary {
            id: TabId::from("arch1"),
            window_id: WindowId::from("w1"),
            window_name: "main".into(),
            title: "dev-server".into(),
            warm: false,
            archived_at: 100,
            status_label: "cold".into(),
            ssh_alias: None,
            split_count: 1,
            preview: None,
        });

        let mut ctrl = InputController {
            overlay: OverlayState::ArchiveDrawer {
                query: TextInput::default(),
                selected: 5, // OOB should be clamped cleanly
            },
            ..Default::default()
        };

        // Typing 'd' filters instead of deleting
        let out_d = ctrl.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(out_d, InputOutcome::Redraw));
        assert!(matches!(
            ctrl.overlay,
            OverlayState::ArchiveDrawer { ref query, .. } if query.as_str() == "d"
        ));

        // Ctrl+D deletes the selected archived tab
        let out_del = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
            Some(&snap),
        );
        assert!(matches!(
            out_del,
            InputOutcome::Send(ClientMsg::Action(CommandAction::DeleteArchivedTab(ref id))) if id == &TabId::from("arch1")
        ));

        // Ctrl+C closes overlay instead of typing 'c'
        let out_cc = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            Some(&snap),
        );
        assert!(matches!(out_cc, InputOutcome::Redraw));
        assert!(!ctrl.overlay.is_open());
    }

    #[test]
    fn overlay_selected_clamps_on_shrink_empty_prompt_rejected_and_paste_works() {
        use termul_proto::TabSummary;
        let mut snap = sample_snapshot();
        snap.tabs = vec![TabSummary {
            id: TabId::from("t1"),
            title: "prod-stack".into(),
            pinned: false,
            is_favorite: false,
            split_count: 2,
            is_active: true,
            preview: None,
        }];

        let mut ctrl = InputController {
            overlay: OverlayState::RecentTabSwitcher {
                selected: 10, // OOB after snapshot shrink
                hold_cycling: false,
            },
            ..Default::default()
        };
        // Pressing Enter selects the clamped last item instead of silently closing
        let out = ctrl.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            out,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(ref id))) if id == &TabId::from("t1")
        ));

        // TextPrompt rejects empty/whitespace SaveFavorite
        ctrl.overlay = OverlayState::TextPrompt {
            kind: PromptKind::SaveFavorite(TabId::from("t1")),
            input: "   ".into(),
        };
        let out_empty = ctrl.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(out_empty, InputOutcome::Redraw));
        assert!(ctrl.overlay.is_open());

        // Paste routes into open TextPrompt (stripping newlines)
        let out_paste = ctrl.handle_paste("my-fav\n".into(), Some(&snap));
        assert!(matches!(out_paste, InputOutcome::Redraw));
        assert!(matches!(
            ctrl.overlay,
            OverlayState::TextPrompt { ref input, .. } if input.as_str().contains("my-fav")
        ));
    }

    #[test]
    fn mouse_border_release_no_fallthrough_and_cross_split_capture() {
        let mut snap = sample_snapshot();
        snap.splits = vec![
            SplitLayoutInfo {
                id: SplitId::from("left"),
                rect: Rect::new(0, 1, 39, 23),
                focused: true,
                cwd: "/tmp".into(),
                process_name: "nvim".into(),
                ssh: None,
                pending_reconnect_cmd: None,
                mouse_mode: MouseMode::Sgr,
                pane_title: None,
            },
            SplitLayoutInfo {
                id: SplitId::from("right"),
                rect: Rect::new(40, 1, 40, 23),
                focused: false,
                cwd: "/tmp".into(),
                process_name: "nvim".into(),
                ssh: None,
                pending_reconnect_cmd: None,
                mouse_mode: MouseMode::Sgr,
                pane_title: None,
            },
        ];
        snap.borders = vec![BorderSegment {
            axis: Axis::Horizontal,
            x: 39,
            y: 1,
            len: 23,
            branch_path: vec![],
            parent_rect: Rect::new(0, 1, 80, 23),
        }];
        let hits = HitRegions::default();
        let empty_grids = HashMap::new();
        let mut ctrl = InputController::default();

        // 1. Border drag + release over mouse-aware split must NOT send mouse-up to split
        ctrl.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 39,
                row: 5,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &hits,
            &empty_grids,
        );
        assert!(ctrl.mouse.dragging_border.is_some());
        let up_after_border = ctrl.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 10,
                row: 5,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &hits,
            &empty_grids,
        );
        assert!(matches!(up_after_border, InputOutcome::None));

        // 2. Down in left split, Drag + Up in right split -> both go to left split (clamped)
        let _ = ctrl.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 5,
                row: 5,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &hits,
            &empty_grids,
        );
        let drag_out = ctrl.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 60,
                row: 5,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &hits,
            &empty_grids,
        );
        assert!(matches!(
            drag_out,
            InputOutcome::Send(ClientMsg::InputBytes { ref split_id, .. }) if split_id == &SplitId::from("left")
        ));
        let up_out = ctrl.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 60,
                row: 5,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &hits,
            &empty_grids,
        );
        assert!(matches!(
            up_out,
            InputOutcome::Send(ClientMsg::InputBytes { ref split_id, .. }) if split_id == &SplitId::from("left")
        ));
        assert!(ctrl.mouse.mouse_capture.is_none());
    }

    #[test]
    fn parse_key_combo_plus_custom_prefix_and_modified_special_keys() {
        assert_eq!(
            parse_key_combo("ctrl++"),
            Some(KeyCombo::new(KeyModifiers::CONTROL, KeyCode::Char('+')))
        );
        assert_eq!(
            parse_key_combo("ctrl+plus"),
            Some(KeyCombo::new(KeyModifiers::CONTROL, KeyCode::Char('+')))
        );

        // Custom prefix = "cmd+t" must not be shadowed by hardcoded Cmd+T
        let mut cfg = Config::default();
        cfg.keys.prefix = "cmd+t".into();
        let snap = sample_snapshot();
        let mut ctrl = InputController::default();
        ctrl.apply_config(&cfg);
        let out = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::SUPER),
            Some(&snap),
        );
        assert!(matches!(out, InputOutcome::Redraw));
        assert!(ctrl.prefix_active);

        // Special key modifiers
        assert_eq!(
            encode_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT)),
            Some(b"\x1b[13;2u".to_vec())
        );
        assert_eq!(
            encode_key_event(KeyEvent::new(KeyCode::Backspace, KeyModifiers::CONTROL)),
            Some(vec![0x08])
        );
        assert_eq!(
            encode_key_event(KeyEvent::new(KeyCode::Home, KeyModifiers::CONTROL)),
            Some(b"\x1b[1;5H".to_vec())
        );
        assert_eq!(
            encode_key_event(KeyEvent::new(KeyCode::Delete, KeyModifiers::SHIFT)),
            Some(b"\x1b[3;2~".to_vec())
        );
        assert_eq!(
            encode_key_event(KeyEvent::new(KeyCode::F(1), KeyModifiers::SHIFT)),
            Some(b"\x1b[1;2P".to_vec())
        );
        assert_eq!(
            encode_key_event(KeyEvent::new(KeyCode::Char('@'), KeyModifiers::CONTROL)),
            Some(vec![0x00])
        );
    }

    #[test]
    fn window_crud_shortcuts_and_overlays() {
        use termul_proto::WindowSummary;
        let mut snap = sample_snapshot();
        snap.windows = vec![
            WindowSummary {
                id: WindowId::from("w1"),
                name: "main".into(),
                tab_count: 1,
                is_current: true,
                tabs: Vec::new(),
            },
            WindowSummary {
                id: WindowId::from("w2"),
                name: "work".into(),
                tab_count: 2,
                is_current: false,
                tabs: Vec::new(),
            },
        ];

        let mut ctrl = InputController::default();

        // Prefix + ')' cycles to next window ("work")
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        let out_next = ctrl.handle_key(KeyEvent::new(KeyCode::Char(')'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            out_next,
            InputOutcome::Send(ClientMsg::Action(CommandAction::SwitchWindow(ref name))) if name == "work"
        ));

        // Prefix + W opens CreateWindow prompt -> Enter sends CreateWindow
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('W'), KeyModifiers::SHIFT), Some(&snap));
        assert!(matches!(
            ctrl.overlay,
            OverlayState::TextPrompt {
                kind: PromptKind::CreateWindow,
                ..
            }
        ));
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE), Some(&snap));
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE), Some(&snap));
        let create_out = ctrl.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            create_out,
            InputOutcome::Send(ClientMsg::Action(CommandAction::CreateWindow { ref name })) if name == "db"
        ));

        // Prefix + R opens RenameWindow prefilled with "main"
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('R'), KeyModifiers::SHIFT), Some(&snap));
        assert!(matches!(
            ctrl.overlay,
            OverlayState::TextPrompt {
                kind: PromptKind::RenameWindow { ref current_name, .. },
                ref input,
            } if current_name == "main" && input.as_str() == "main"
        ));
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE), Some(&snap));
        let rename_out = ctrl.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            rename_out,
            InputOutcome::Send(ClientMsg::Action(CommandAction::RenameWindow {
                window: Some(ref wid),
                ref new_name,
            })) if wid == "w1" && new_name == "main2"
        ));

        // WindowSwitcher: Down -> Ctrl+R opens rename for "work", Del opens DeleteWindowConfirm -> 'y' deletes
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE), Some(&snap));
        ctrl.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), Some(&snap));
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL), Some(&snap));
        assert!(matches!(
            ctrl.overlay,
            OverlayState::TextPrompt {
                kind: PromptKind::RenameWindow { ref current_name, .. },
                ..
            } if current_name == "work"
        ));
        ctrl.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), Some(&snap));

        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE), Some(&snap));
        ctrl.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), Some(&snap));
        ctrl.handle_key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            ctrl.overlay,
            OverlayState::DeleteWindowConfirm { ref window_name, .. } if window_name == "work"
        ));
        let del_out = ctrl.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            del_out,
            InputOutcome::Send(ClientMsg::Action(CommandAction::DeleteWindow {
                window: Some(ref wid),
                force: true,
            })) if wid == "w2"
        ));
    }

    fn make_text_grid(lines: &[&str], cols: u16, rows: u16) -> SplitGrid {
        let mut grid = SplitGrid::new(cols, rows);
        for (r, line) in lines.iter().enumerate() {
            if r >= rows as usize {
                break;
            }
            for (c, ch) in line.chars().enumerate() {
                if c >= cols as usize {
                    break;
                }
                grid.cells[r * cols as usize + c].ch = ch;
            }
        }
        grid
    }

    #[test]
    fn double_and_triple_click_with_drag_select_words_and_lines() {
        let snap = sample_snapshot(); // single split s1 at (0, 1, 80, 23)
        let hits = HitRegions::default();
        let grid = make_text_grid(
            &[
                "alpha foo_bar x baz",
                "second src/main.rs end",
                "third line here",
            ],
            80,
            23,
        );
        let mut grids = HashMap::new();
        grids.insert(SplitId::from("s1"), grid);
        let mut ctrl = InputController::default();

        let t0 = Instant::now();
        let down = |col: u16, row: u16| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: col,
            row,
            modifiers: KeyModifiers::NONE,
        };
        let drag = |col: u16, row: u16| MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: col,
            row,
            modifiers: KeyModifiers::NONE,
        };
        let up = |col: u16, row: u16| MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: col,
            row,
            modifiers: KeyModifiers::NONE,
        };

        // 1. Double-click on 'b' in "foo_bar" (local cols 6..=12 at row 1 => screen col 8, row 1)
        ctrl.handle_mouse_at(down(8, 1), Some(&snap), &hits, &grids, t0);
        ctrl.handle_mouse_at(up(8, 1), Some(&snap), &hits, &grids, t0 + Duration::from_millis(20));
        let out_2 = ctrl.handle_mouse_at(
            down(8, 1),
            Some(&snap),
            &hits,
            &grids,
            t0 + Duration::from_millis(120),
        );
        assert!(matches!(out_2, InputOutcome::Redraw));
        let ov = ctrl.mouse.selection_overlay().unwrap();
        assert_eq!((ov.start_col, ov.start_row, ov.end_col, ov.end_row), (6, 0, 12, 0));
        let copy_word = ctrl.handle_mouse_at(
            up(8, 1),
            Some(&snap),
            &hits,
            &grids,
            t0 + Duration::from_millis(140),
        );
        assert!(matches!(
            copy_word,
            InputOutcome::SendMany(ref msgs) if matches!(
                msgs.as_slice(),
                [ClientMsg::CopySelection { start_col: 6, start_row: 0, end_col: 12, end_row: 0, .. }]
            )
        ));

        // 2. Double-click on 1-char word "x" (col 14) without drag -> still highlights and copies!
        let t1 = t0 + Duration::from_secs(2);
        ctrl.handle_mouse_at(down(14, 1), Some(&snap), &hits, &grids, t1);
        ctrl.handle_mouse_at(up(14, 1), Some(&snap), &hits, &grids, t1 + Duration::from_millis(10));
        ctrl.handle_mouse_at(down(14, 1), Some(&snap), &hits, &grids, t1 + Duration::from_millis(80));
        assert!(ctrl.mouse.selection_overlay().is_some());
        let copy_1ch = ctrl.handle_mouse_at(
            up(14, 1),
            Some(&snap),
            &hits,
            &grids,
            t1 + Duration::from_millis(100),
        );
        assert!(matches!(
            copy_1ch,
            InputOutcome::SendMany(ref msgs) if matches!(
                msgs.as_slice(),
                [ClientMsg::CopySelection { start_col: 14, start_row: 0, end_col: 14, end_row: 0, .. }]
            )
        ));

        // 3. Double-click "src/main.rs" (cols 7..=17 on row 2 -> local row 1), drag left into "second" (col 2),
        //    then drag right onto row 3 "here" (col 12 -> cols 11..=14 on local row 2)
        let t2 = t1 + Duration::from_secs(2);
        ctrl.handle_mouse_at(down(9, 2), Some(&snap), &hits, &grids, t2);
        ctrl.handle_mouse_at(up(9, 2), Some(&snap), &hits, &grids, t2 + Duration::from_millis(10));
        ctrl.handle_mouse_at(down(9, 2), Some(&snap), &hits, &grids, t2 + Duration::from_millis(80));
        ctrl.handle_mouse_at(drag(2, 2), Some(&snap), &hits, &grids, t2 + Duration::from_millis(120));
        let ov_left = ctrl.mouse.selection_overlay().unwrap();
        assert_eq!(
            (ov_left.start_col, ov_left.start_row, ov_left.end_col, ov_left.end_row),
            (0, 1, 17, 1)
        );
        ctrl.handle_mouse_at(drag(12, 3), Some(&snap), &hits, &grids, t2 + Duration::from_millis(160));
        let ov_right = ctrl.mouse.selection_overlay().unwrap();
        assert_eq!(
            (ov_right.start_col, ov_right.start_row, ov_right.end_col, ov_right.end_row),
            (7, 1, 14, 2)
        );
        let copy_drag_words = ctrl.handle_mouse_at(
            up(12, 3),
            Some(&snap),
            &hits,
            &grids,
            t2 + Duration::from_millis(180),
        );
        assert!(matches!(
            copy_drag_words,
            InputOutcome::SendMany(ref msgs) if matches!(
                msgs.as_slice(),
                [ClientMsg::CopySelection { start_col: 7, start_row: 1, end_col: 14, end_row: 2, .. }]
            )
        ));

        // 4. Triple-click line 1 (row 2 -> local row 1), then drag up to line 0 and down to line 2
        let t3 = t2 + Duration::from_secs(2);
        ctrl.handle_mouse_at(down(3, 2), Some(&snap), &hits, &grids, t3);
        ctrl.handle_mouse_at(up(3, 2), Some(&snap), &hits, &grids, t3 + Duration::from_millis(10));
        ctrl.handle_mouse_at(down(3, 2), Some(&snap), &hits, &grids, t3 + Duration::from_millis(80));
        ctrl.handle_mouse_at(up(3, 2), Some(&snap), &hits, &grids, t3 + Duration::from_millis(100));
        ctrl.handle_mouse_at(down(3, 2), Some(&snap), &hits, &grids, t3 + Duration::from_millis(160));
        let ov_line = ctrl.mouse.selection_overlay().unwrap();
        assert_eq!(
            (ov_line.start_col, ov_line.start_row, ov_line.end_col, ov_line.end_row),
            (0, 1, 79, 1)
        );
        ctrl.handle_mouse_at(drag(10, 1), Some(&snap), &hits, &grids, t3 + Duration::from_millis(200));
        let ov_lines_up = ctrl.mouse.selection_overlay().unwrap();
        assert_eq!(
            (ov_lines_up.start_col, ov_lines_up.start_row, ov_lines_up.end_col, ov_lines_up.end_row),
            (0, 0, 79, 1)
        );
        let copy_lines = ctrl.handle_mouse_at(
            up(10, 1),
            Some(&snap),
            &hits,
            &grids,
            t3 + Duration::from_millis(220),
        );
        assert!(matches!(
            copy_lines,
            InputOutcome::SendMany(ref msgs) if matches!(
                msgs.as_slice(),
                [ClientMsg::CopySelection { start_col: 0, start_row: 0, end_col: 79, end_row: 1, .. }]
            )
        ));

        // 5. 4th click cycles back to Char selection, and pressing a key clears highlight
        ctrl.handle_mouse_at(down(3, 2), Some(&snap), &hits, &grids, t3 + Duration::from_millis(280));
        assert_eq!(ctrl.mouse.selecting.as_ref().unwrap().mode, SelectionMode::Char);
        assert!(ctrl.mouse.selection_overlay().is_none());

        // Highlight again and verify typing clears selection
        ctrl.handle_mouse_at(down(3, 2), Some(&snap), &hits, &grids, t3 + Duration::from_millis(340));
        assert_eq!(ctrl.mouse.selecting.as_ref().unwrap().mode, SelectionMode::Word);
        assert!(ctrl.mouse.selection_overlay().is_some());
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE), Some(&snap));
        assert!(ctrl.mouse.selection_overlay().is_none());
    }

    #[test]
    fn sidebar_vertical_tab_bar_clicks_and_reorder() {
        let mut snap = sample_snapshot();
        snap.tabs.push(termul_proto::TabSummary {
            id: TabId::from("t2"),
            title: "logs".into(),
            pinned: false,
            is_favorite: false,
            split_count: 1,
            is_active: false,
            preview: None,
        });
        // Simulated Left sidebar HitRegions (bar at cols 0..24, rows 0..30)
        let hits = HitRegions {
            tab_bar_rect: Rect::new(0, 0, 24, 30),
            tab_rects: vec![
                (TabId::from("t1"), Rect::new(0, 2, 23, 1)),
                (TabId::from("t2"), Rect::new(0, 3, 23, 1)),
            ],
            archive_badge_rect: Some(Rect::new(16, 29, 7, 1)),
            favorite_badge_rect: Some(Rect::new(0, 29, 4, 1)),
            ..Default::default()
        };

        let grids = HashMap::new();
        let mut ctrl = InputController::default();

        // Clicking row 3 hits tab t2
        let down_t2 = ctrl.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 5,
                row: 3,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &hits,
            &grids,
        );
        assert!(matches!(
            down_t2,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(ref tid))) if tid == &TabId::from("t2")
        ));

        // Dragging vertically onto row 2 (t1) reorders t2 to index 0
        let up_t1 = ctrl.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 5,
                row: 2,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &hits,
            &grids,
        );
        assert!(matches!(
            up_t1,
            InputOutcome::Send(ClientMsg::Action(CommandAction::ReorderTab {
                ref tab_id,
                target_index: 0,
            })) if tab_id == &TabId::from("t2")
        ));

        // Clicking archive badge at (17, 29) opens ArchiveDrawer
        let arch_click = ctrl.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 17,
                row: 29,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &hits,
            &grids,
        );
        assert!(matches!(arch_click, InputOutcome::Redraw));
        assert!(matches!(ctrl.overlay, OverlayState::ArchiveDrawer { .. }));
    }

    #[test]
    fn shift_arrows_navigate_tabs_and_ctrl_shift_arrows_navigate_windows() {
        use termul_proto::{TabSummary, WindowSummary};
        let mut snap = sample_snapshot();
        snap.tabs = vec![
            TabSummary {
                id: TabId::from("t1"),
                title: "one".into(),
                pinned: false,
                is_favorite: false,
                split_count: 1,
                is_active: true,
                preview: None,
            },
            TabSummary {
                id: TabId::from("t2"),
                title: "two".into(),
                pinned: false,
                is_favorite: false,
                split_count: 1,
                is_active: false,
                preview: None,
            },
        ];
        snap.windows = vec![
            WindowSummary {
                id: WindowId::from("w1"),
                name: "main".into(),
                tab_count: 2,
                is_current: true,
                tabs: Vec::new(),
            },
            WindowSummary {
                id: WindowId::from("w2"),
                name: "work".into(),
                tab_count: 1,
                is_current: false,
                tabs: Vec::new(),
            },
            WindowSummary {
                id: WindowId::from("w3"),
                name: "ops".into(),
                tab_count: 1,
                is_current: false,
                tabs: Vec::new(),
            },
        ];

        let mut ctrl = InputController::default();

        // Shift+Right -> next tab (t2); Shift+Left -> wraps to last tab (t2)
        let out_next_tab = ctrl.handle_key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT),
            Some(&snap),
        );
        assert!(matches!(
            out_next_tab,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(ref id))) if id == &TabId::from("t2")
        ));
        let out_prev_tab = ctrl.handle_key(
            KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT),
            Some(&snap),
        );
        assert!(matches!(
            out_prev_tab,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(ref id))) if id == &TabId::from("t2")
        ));

        // Ctrl+Shift+Right -> next window ("work"); Ctrl+Shift+Left -> wraps to "ops"
        let out_next_win = ctrl.handle_key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL | KeyModifiers::SHIFT),
            Some(&snap),
        );
        assert!(matches!(
            out_next_win,
            InputOutcome::Send(ClientMsg::Action(CommandAction::SwitchWindow(ref name))) if name == "work"
        ));
        let out_prev_win = ctrl.handle_key(
            KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL | KeyModifiers::SHIFT),
            Some(&snap),
        );
        assert!(matches!(
            out_prev_win,
            InputOutcome::Send(ClientMsg::Action(CommandAction::SwitchWindow(ref name))) if name == "ops"
        ));

        // Setting prev_tab = "" disables the shortcut and forwards Shift+Left to PTY
        let mut cfg = Config::default();
        cfg.keys.prev_tab = KeyBindingList::empty();
        ctrl.apply_config(&cfg);
        let passthrough = ctrl.handle_key(
            KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT),
            Some(&snap),
        );
        assert!(matches!(
            passthrough,
            InputOutcome::Send(ClientMsg::InputBytes { ref bytes, .. }) if bytes == b"\x1b[1;2D"
        ));
    }

    #[test]
    fn prefix_tab_opt_tab_cmd_comma_and_cmd_p_cycling_and_ssh_fav_drag_feedback() {
        use termul_proto::{FavoriteSummary, TabSummary, WindowSummary};
        let mut snap = sample_snapshot();
        snap.tabs = vec![
            TabSummary {
                id: TabId::from("t1"),
                title: "shell".into(),
                pinned: false,
                is_favorite: false,
                split_count: 1,
                is_active: true,
                preview: None,
            },
            TabSummary {
                id: TabId::from("t2"),
                title: "logs".into(),
                pinned: false,
                is_favorite: false,
                split_count: 1,
                is_active: false,
                preview: None,
            },
        ];
        snap.windows = vec![
            WindowSummary {
                id: WindowId::from("w1"),
                name: "main".into(),
                tab_count: 2,
                is_current: true,
                tabs: Vec::new(),
            },
            WindowSummary {
                id: WindowId::from("w2"),
                name: "work".into(),
                tab_count: 1,
                is_current: false,
                tabs: Vec::new(),
            },
        ];
        snap.favorites = vec![FavoriteSummary {
            id: FavoriteId::from("f1"),
            name: "api".into(),
            split_count: 2,
            preview: None,
        }];
        snap.ssh_hosts = vec!["prod-1".into()];

        let mut ctrl = InputController::default();

        // 1. Prefix + Tab -> FocusLastTab
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        let out_last_tab = ctrl.handle_key(
            KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
            Some(&snap),
        );
        assert!(matches!(
            out_last_tab,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusLastTab))
        ));

        // 2. Opt + Tab (Alt+Tab) -> SwitchLastWindow
        let out_last_win = ctrl.handle_key(
            KeyEvent::new(KeyCode::Tab, KeyModifiers::ALT),
            Some(&snap),
        );
        assert!(matches!(
            out_last_win,
            InputOutcome::Send(ClientMsg::Action(CommandAction::SwitchLastWindow))
        ));

        // 3. Single Cmd+P tap stays open in non-hold mode; releasing Super does NOT trigger anything
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::SUPER),
            Some(&snap),
        );
        assert!(matches!(
            ctrl.overlay,
            OverlayState::RecentTabSwitcher {
                selected: 0,
                hold_cycling: false,
            }
        ));
        let rel_single = ctrl.handle_key(
            KeyEvent {
                code: KeyCode::Modifier(ModifierKeyCode::LeftSuper),
                modifiers: KeyModifiers::NONE,
                kind: KeyEventKind::Release,
                state: crossterm::event::KeyEventState::NONE,
            },
            Some(&snap),
        );
        assert!(matches!(rel_single, InputOutcome::None));
        assert!(matches!(
            ctrl.overlay,
            OverlayState::RecentTabSwitcher {
                selected: 0,
                hold_cycling: false,
            }
        ));
        // Follow-up Cmd+P from open picker enters hold_cycling at 1 (t2) and releasing Super commits t2
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::SUPER),
            Some(&snap),
        );
        assert!(matches!(
            ctrl.overlay,
            OverlayState::RecentTabSwitcher {
                selected: 1,
                hold_cycling: true,
            }
        ));
        let rel_followup = ctrl.handle_key(
            KeyEvent {
                code: KeyCode::Modifier(ModifierKeyCode::LeftSuper),
                modifiers: KeyModifiers::NONE,
                kind: KeyEventKind::Release,
                state: crossterm::event::KeyEventState::NONE,
            },
            Some(&snap),
        );
        assert!(matches!(
            rel_followup,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(ref id))) if id == &TabId::from("t2")
        ));
        assert!(!ctrl.overlay.is_open());

        // 4. Tapping P while holding Cmd cycles forward & back, releasing Super commits selected tab
        // Recent tabs: [t1 (0), t2 (1)]
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::SUPER),
            Some(&snap),
        );
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::SUPER),
            Some(&snap),
        );
        assert!(matches!(
            ctrl.overlay,
            OverlayState::RecentTabSwitcher {
                selected: 1,
                hold_cycling: true,
            }
        ));
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::SUPER),
            Some(&snap),
        );
        assert!(matches!(
            ctrl.overlay,
            OverlayState::RecentTabSwitcher {
                selected: 0,
                hold_cycling: true,
            }
        ));
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('P'), KeyModifiers::SUPER | KeyModifiers::SHIFT),
            Some(&snap),
        );
        assert!(matches!(
            ctrl.overlay,
            OverlayState::RecentTabSwitcher {
                selected: 1,
                hold_cycling: true,
            }
        ));
        let rel_commit = ctrl.handle_key(
            KeyEvent {
                code: KeyCode::Modifier(ModifierKeyCode::LeftSuper),
                modifiers: KeyModifiers::NONE,
                kind: KeyEventKind::Release,
                state: crossterm::event::KeyEventState::NONE,
            },
            Some(&snap),
        );
        assert!(matches!(
            rel_commit,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(ref id))) if id == &TabId::from("t2")
        ));
        assert!(!ctrl.overlay.is_open());

        // 4b. Single Ctrl+Tab immediately opens at selected=1 (hold_cycling=true) and release commits t2;
        //     Ctrl+Tab -> Ctrl+Shift+Tab -> release LeftControl commits t1
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Tab, KeyModifiers::CONTROL),
            Some(&snap),
        );
        assert!(matches!(
            ctrl.overlay,
            OverlayState::RecentTabSwitcher {
                selected: 1,
                hold_cycling: true,
            }
        ));
        let rel_ctrl_single = ctrl.handle_key(
            KeyEvent {
                code: KeyCode::Modifier(ModifierKeyCode::LeftControl),
                modifiers: KeyModifiers::NONE,
                kind: KeyEventKind::Release,
                state: crossterm::event::KeyEventState::NONE,
            },
            Some(&snap),
        );
        assert!(matches!(
            rel_ctrl_single,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(ref id))) if id == &TabId::from("t2")
        ));
        assert!(!ctrl.overlay.is_open());

        ctrl.handle_key(
            KeyEvent::new(KeyCode::Tab, KeyModifiers::CONTROL),
            Some(&snap),
        );
        ctrl.handle_key(
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::CONTROL | KeyModifiers::SHIFT),
            Some(&snap),
        );
        assert!(matches!(
            ctrl.overlay,
            OverlayState::RecentTabSwitcher {
                selected: 0,
                hold_cycling: true,
            }
        ));
        let rel_ctrl = ctrl.handle_key(
            KeyEvent {
                code: KeyCode::Modifier(ModifierKeyCode::LeftControl),
                modifiers: KeyModifiers::NONE,
                kind: KeyEventKind::Release,
                state: crossterm::event::KeyEventState::NONE,
            },
            Some(&snap),
        );
        assert!(matches!(
            rel_ctrl,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(ref id))) if id == &TabId::from("t1")
        ));

        // 4c. Ctrl+Shift+Tab from closed opens RecentTabSwitcher at oldest tab (len - 1) in hold-cycling mode
        ctrl.handle_key(
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::CONTROL | KeyModifiers::SHIFT),
            Some(&snap),
        );
        assert!(matches!(
            ctrl.overlay,
            OverlayState::RecentTabSwitcher {
                selected: 1,
                hold_cycling: true,
            }
        ));
        ctrl.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), Some(&snap));

        // 4d. Prefix + p opens non-hold manual RecentTabSwitcher; k/j/Enter work without modifier hold
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE),
            Some(&snap),
        );
        assert!(matches!(
            ctrl.overlay,
            OverlayState::RecentTabSwitcher {
                selected: 1,
                hold_cycling: false,
            }
        ));
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            ctrl.overlay,
            OverlayState::RecentTabSwitcher { selected: 0, hold_cycling: false }
        ));
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), Some(&snap));
        let manual_enter = ctrl.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            manual_enter,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(ref id))) if id == &TabId::from("t2")
        ));

        // 5. SshPicker launches SSH host
        ctrl.overlay = OverlayState::SshPicker {
            query: TextInput::default(),
            selected: 0,
        };
        let ssh_out = ctrl.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            ssh_out,
            InputOutcome::Send(ClientMsg::Action(CommandAction::LaunchSsh { ref alias })) if alias == "prod-1"
        ));
        ctrl.overlay = OverlayState::None;

        // 6. FavoriteManager Ctrl+R -> RenameFavorite, Del -> DeleteFavorite
        ctrl.overlay = OverlayState::FavoriteManager {
            query: TextInput::default(),
            selected: 0,
        };
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
            Some(&snap),
        );
        assert!(matches!(
            ctrl.overlay,
            OverlayState::TextPrompt {
                kind: PromptKind::RenameFavorite { ref current_name, .. },
                ..
            } if current_name == "api"
        ));
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE), Some(&snap));
        let fav_ren = ctrl.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            fav_ren,
            InputOutcome::Send(ClientMsg::Action(CommandAction::RenameFavorite {
                ref favorite_id,
                ref new_name,
            })) if favorite_id == &FavoriteId::from("f1") && new_name == "api2"
        ));
        ctrl.overlay = OverlayState::FavoriteManager {
            query: TextInput::default(),
            selected: 0,
        };
        let fav_del = ctrl.handle_key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            fav_del,
            InputOutcome::Send(ClientMsg::Action(CommandAction::DeleteFavorite(ref id))) if id == &FavoriteId::from("f1")
        ));
        ctrl.overlay = OverlayState::None;

        // 7. Cmd+, opens Settings GUI; changing setting emits UpdateConfig; clicking button emits OpenConfigFile
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(','), KeyModifiers::SUPER),
            Some(&snap),
        );
        assert!(matches!(ctrl.overlay, OverlayState::Settings { selected: 0 }));
        let theme_step =
            ctrl.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            theme_step,
            InputOutcome::Send(ClientMsg::Action(CommandAction::UpdateConfig(ref c))) if c.theme == "terminal"
        ));
        // Step Side Padding (L/R) (row 3) and Bottom Padding (row 4)
        ctrl.overlay = OverlayState::Settings { selected: 3 };
        let side_inc =
            ctrl.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            side_inc,
            InputOutcome::Send(ClientMsg::Action(CommandAction::UpdateConfig(ref c)))
                if c.padding.left == 2 && c.padding.right == 2
        ));
        let side_dec1 =
            ctrl.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            side_dec1,
            InputOutcome::Send(ClientMsg::Action(CommandAction::UpdateConfig(ref c)))
                if c.padding.left == 1 && c.padding.right == 1
        ));
        let side_dec0 =
            ctrl.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            side_dec0,
            InputOutcome::Send(ClientMsg::Action(CommandAction::UpdateConfig(ref c)))
                if c.padding.left == 0 && c.padding.right == 0
        ));

        ctrl.overlay = OverlayState::Settings { selected: 4 };
        let bot_dec0 =
            ctrl.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            bot_dec0,
            InputOutcome::Send(ClientMsg::Action(CommandAction::UpdateConfig(ref c)))
                if c.padding.bottom == 0
        ));
        let bot_inc1 =
            ctrl.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            bot_inc1,
            InputOutcome::Send(ClientMsg::Action(CommandAction::UpdateConfig(ref c)))
                if c.padding.bottom == 1
        ));
        let bot_inc2 =
            ctrl.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            bot_inc2,
            InputOutcome::Send(ClientMsg::Action(CommandAction::UpdateConfig(ref c)))
                if c.padding.bottom == 2
        ));

        // Toggle dim_inactive_splits (row 6)
        ctrl.overlay = OverlayState::Settings { selected: 6 };
        let dim_step =
            ctrl.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            dim_step,
            InputOutcome::Send(ClientMsg::Action(CommandAction::UpdateConfig(ref c))) if !c.dim_inactive_splits
        ));
        let hits_settings = HitRegions {
            settings_row_rects: vec![Rect::new(10, 5, 40, 1); SETTINGS_ROW_COUNT],
            settings_config_btn_rect: Some(Rect::new(10, 12, 40, 1)),
            ..Default::default()
        };
        let btn_out = ctrl.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 15,
                row: 12,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &hits_settings,
            &HashMap::new(),
        );
        assert!(matches!(
            btn_out,
            InputOutcome::Send(ClientMsg::Action(CommandAction::OpenConfigFile))
        ));
        assert!(!ctrl.overlay.is_open());

        // 8. Dragging a tab exposes TabDragOverlay with target index
        let tab_hits = HitRegions {
            tab_bar_rect: Rect::new(0, 29, 80, 1),
            tab_rects: vec![
                (TabId::from("t1"), Rect::new(10, 29, 10, 1)),
                (TabId::from("t2"), Rect::new(20, 29, 10, 1)),
            ],
            ..Default::default()
        };
        ctrl.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 12,
                row: 29,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &tab_hits,
            &HashMap::new(),
        );
        assert!(ctrl.mouse.tab_drag_overlay().is_none());
        let drag_out = ctrl.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 24,
                row: 29,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &tab_hits,
            &HashMap::new(),
        );
        assert!(matches!(drag_out, InputOutcome::Redraw));
        let ov = ctrl.mouse.tab_drag_overlay().expect("drag overlay must show");
        assert_eq!(ov.dragged_tab, TabId::from("t1"));
        assert_eq!(ov.target_index, Some(1));
        let up_reorder = ctrl.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 24,
                row: 29,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &tab_hits,
            &HashMap::new(),
        );
        assert!(matches!(
            up_reorder,
            InputOutcome::Send(ClientMsg::Action(CommandAction::ReorderTab {
                ref tab_id,
                target_index: 1,
            })) if tab_id == &TabId::from("t1")
        ));
        assert!(ctrl.mouse.tab_drag_overlay().is_none());
    }

    fn snap_with_tab() -> UiSnapshot {
        use termul_proto::TabSummary;
        let mut snap = sample_snapshot();
        snap.tabs.push(TabSummary {
            id: TabId::from("t1"),
            title: "shell".into(),
            pinned: false,
            is_favorite: false,
            split_count: 1,
            is_active: true,
            preview: None,
        });
        snap
    }

    #[test]
    fn scrollback_mode_entry_navigation_find_search_selection_and_mouse() {
        let mut snap = snap_with_tab();
        let mut ctrl = InputController::default();

        // 1. Prefix + PageUp enters scrollback mode and scrolls up 1 page
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        let out_pgup = ctrl.handle_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            out_pgup,
            InputOutcome::Send(ClientMsg::Scrollback {
                action: ScrollbackAction::Enter { scroll_page_up: true },
                ..
            })
        ));
        assert!(matches!(ctrl.overlay, OverlayState::Scrollback(_)));

        // 2. Count prefix + motions (`5j`, `12G`, `g`, `G`, `H/M/L`, `0/^/$`, `w/b/e/W/B/E`, `{/}/%`)
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('5'), KeyModifiers::NONE), Some(&snap));
        let out_5j = ctrl.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            out_5j,
            InputOutcome::Send(ClientMsg::Scrollback {
                action: ScrollbackAction::Motion { motion: ScrollbackMotion::Down, count: 5 },
                ..
            })
        ));

        ctrl.handle_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE), Some(&snap));
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE), Some(&snap));
        let out_12g = ctrl.handle_key(KeyEvent::new(KeyCode::Char('G'), KeyModifiers::SHIFT), Some(&snap));
        assert!(matches!(
            out_12g,
            InputOutcome::Send(ClientMsg::Scrollback {
                action: ScrollbackAction::GotoHistoryLine(12),
                ..
            })
        ));

        let out_top = ctrl.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            out_top,
            InputOutcome::Send(ClientMsg::Scrollback { action: ScrollbackAction::GotoHistoryTop, .. })
        ));
        let out_bot = ctrl.handle_key(KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            out_bot,
            InputOutcome::Send(ClientMsg::Scrollback { action: ScrollbackAction::GotoHistoryBottom, .. })
        ));

        for (code, mods, expected) in [
            (KeyCode::Char('H'), KeyModifiers::SHIFT, ScrollbackMotion::ScreenTop),
            (KeyCode::Char('M'), KeyModifiers::SHIFT, ScrollbackMotion::ScreenMiddle),
            (KeyCode::Char('L'), KeyModifiers::SHIFT, ScrollbackMotion::ScreenBottom),
            (KeyCode::Char('0'), KeyModifiers::NONE, ScrollbackMotion::LineStart),
            (KeyCode::Char('^'), KeyModifiers::NONE, ScrollbackMotion::FirstNonBlank),
            (KeyCode::Char('$'), KeyModifiers::NONE, ScrollbackMotion::LineEnd),
            (KeyCode::Char('w'), KeyModifiers::NONE, ScrollbackMotion::WordForward),
            (KeyCode::Char('b'), KeyModifiers::NONE, ScrollbackMotion::WordBackward),
            (KeyCode::Char('e'), KeyModifiers::NONE, ScrollbackMotion::WordEnd),
            (KeyCode::Char('W'), KeyModifiers::SHIFT, ScrollbackMotion::BigWordForward),
            (KeyCode::Char('B'), KeyModifiers::SHIFT, ScrollbackMotion::BigWordBackward),
            (KeyCode::Char('E'), KeyModifiers::SHIFT, ScrollbackMotion::BigWordEnd),
            (KeyCode::Char('{'), KeyModifiers::NONE, ScrollbackMotion::ParagraphUp),
            (KeyCode::Char('}'), KeyModifiers::NONE, ScrollbackMotion::ParagraphDown),
            (KeyCode::Char('%'), KeyModifiers::NONE, ScrollbackMotion::MatchingBracket),
        ] {
            let out = ctrl.handle_key(KeyEvent::new(code, mods), Some(&snap));
            assert!(
                matches!(
                    out,
                    InputOutcome::Send(ClientMsg::Scrollback {
                        action: ScrollbackAction::Motion { motion, count: 1 },
                        ..
                    }) if motion == expected
                ),
                "unexpected motion for {code:?}: {out:?}"
            );
        }

        // Ctrl scrolling bindings
        for (code, expected) in [
            (KeyCode::Char('b'), ScrollbackAction::ScrollPages(1)),
            (KeyCode::Char('f'), ScrollbackAction::ScrollPages(-1)),
            (KeyCode::Char('u'), ScrollbackAction::ScrollHalfPages(1)),
            (KeyCode::Char('d'), ScrollbackAction::ScrollHalfPages(-1)),
            (KeyCode::Char('y'), ScrollbackAction::ScrollViewportLines(1)),
            (KeyCode::Char('e'), ScrollbackAction::ScrollViewportLines(-1)),
        ] {
            let out = ctrl.handle_key(KeyEvent::new(code, KeyModifiers::CONTROL), Some(&snap));
            assert!(
                matches!(out, InputOutcome::Send(ClientMsg::Scrollback { action, .. }) if action == expected)
            );
        }

        // 3. Char find (`2tx`, `;`, `,`)
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE), Some(&snap));
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE), Some(&snap));
        let out_tx = ctrl.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            out_tx,
            InputOutcome::Send(ClientMsg::Scrollback {
                action: ScrollbackAction::FindChar { kind: CharFindKind::TillForward, ch: 'x', count: 2 },
                ..
            })
        ));
        let out_semi = ctrl.handle_key(KeyEvent::new(KeyCode::Char(';'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            out_semi,
            InputOutcome::Send(ClientMsg::Scrollback {
                action: ScrollbackAction::FindChar { kind: CharFindKind::TillForward, ch: 'x', count: 1 },
                ..
            })
        ));
        let out_comma = ctrl.handle_key(KeyEvent::new(KeyCode::Char(','), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            out_comma,
            InputOutcome::Send(ClientMsg::Scrollback {
                action: ScrollbackAction::FindChar { kind: CharFindKind::TillBackward, ch: 'x', count: 1 },
                ..
            })
        ));

        // 4. Inline `?` backward search + `n`/`N` navigation
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE), Some(&snap));
        let out_q = ctrl.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            out_q,
            InputOutcome::Send(ClientMsg::SearchScrollback { ref query, .. }) if query == "e"
        ));
        let grid = SplitGrid::new(80, 23);
        let hits = vec![
            SearchHit {
                line_offset: -10,
                start_col: 2,
                end_col: 3,
                preview: "e".into(),
                matched_text: "e".into(),
            },
            SearchHit {
                line_offset: -2,
                start_col: 4,
                end_col: 5,
                preview: "e".into(),
                matched_text: "e".into(),
            },
        ];
        let res_out = ctrl.handle_search_results(SplitId::from("s1"), hits, None, Some(&grid));
        assert!(matches!(
            res_out,
            InputOutcome::Send(ClientMsg::Scrollback {
                action: ScrollbackAction::GotoPoint { line_offset: -2, col: 4 },
                ..
            })
        ));
        ctrl.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), Some(&snap));
        // In backward search, 'n' goes to previous match (-10), 'N' reverses back (-2)
        let n_out = ctrl.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            n_out,
            InputOutcome::Send(ClientMsg::Scrollback {
                action: ScrollbackAction::GotoPoint { line_offset: -10, col: 2 },
                ..
            })
        ));
        let big_n_out = ctrl.handle_key(KeyEvent::new(KeyCode::Char('N'), KeyModifiers::SHIFT), Some(&snap));
        assert!(matches!(
            big_n_out,
            InputOutcome::Send(ClientMsg::Scrollback {
                action: ScrollbackAction::GotoPoint { line_offset: -2, col: 4 },
                ..
            })
        ));

        // 5. Tiered Esc (clears count -> clears selection -> exits) & visual selection + yank
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE), Some(&snap));
        ctrl.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(ctrl.overlay, OverlayState::Scrollback(_)));

        let out_v = ctrl.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            out_v,
            InputOutcome::Send(ClientMsg::Scrollback {
                action: ScrollbackAction::ToggleSelection(ScrollbackSelectionKind::Char),
                ..
            })
        ));
        let out_o = ctrl.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            out_o,
            InputOutcome::Send(ClientMsg::Scrollback {
                action: ScrollbackAction::SwapSelectionAnchor,
                ..
            })
        ));
        let out_esc_sel = ctrl.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            out_esc_sel,
            InputOutcome::Send(ClientMsg::Scrollback {
                action: ScrollbackAction::ClearSelection,
                ..
            })
        ));
        assert!(matches!(ctrl.overlay, OverlayState::Scrollback(_)));

        // `yy` yanks line and exits
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), Some(&snap));
        let out_yy = ctrl.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            out_yy,
            InputOutcome::Send(ClientMsg::Scrollback {
                action: ScrollbackAction::YankLine,
                ..
            })
        ));
        assert!(!ctrl.overlay.is_open());

        // 6. Mouse wheel/click & sync_with_snapshot
        ctrl.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL), Some(&snap));
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('['), KeyModifiers::NONE), Some(&snap));
        let hits_r = HitRegions::default();
        let empty_grids = HashMap::new();
        let wheel = ctrl.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 10,
                row: 5,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &hits_r,
            &empty_grids,
        );
        assert!(matches!(
            wheel,
            InputOutcome::Send(ClientMsg::Scrollback {
                action: ScrollbackAction::ScrollViewportLines(3),
                ..
            })
        ));
        let click = ctrl.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 5,
                row: 4,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &hits_r,
            &empty_grids,
        );
        assert!(matches!(
            click,
            InputOutcome::Send(ClientMsg::Scrollback {
                action: ScrollbackAction::GotoViewportPos { col: 5, row: 3 },
                ..
            })
        ));

        snap.focused_split = SplitId::from("s2");
        let sync_msg = ctrl.sync_with_snapshot(&snap);
        assert!(matches!(
            sync_msg,
            Some(ClientMsg::Scrollback {
                action: ScrollbackAction::Exit,
                ..
            })
        ));
        assert!(!ctrl.overlay.is_open());
    }

    #[test]
    fn scrollback_search_bottom_up_shift_enter_and_drag_select() {
        let snap = snap_with_tab(); // single split s1 at (0, 1, 80, 23)
        let mut ctrl = InputController::default();
        let grid = make_text_grid(&["first foo line", "middle line", "last foo line"], 80, 23);
        let mut grids = HashMap::new();
        grids.insert(SplitId::from("s1"), grid);
        let hits = HitRegions {
            search_pill_rect: Some(Rect::new(40, 1, 38, 1)),
            ..Default::default()
        };

        // 1. Cmd+F opens per-split search on s1
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::SUPER),
            Some(&snap),
        );
        assert!(ctrl.split_searches.contains_key(&SplitId::from("s1")));
        assert!(!ctrl.overlay.is_open());
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE), Some(&snap));
        let search_hits = vec![
            SearchHit {
                line_offset: -10,
                start_col: 0,
                end_col: 3,
                preview: "foo".into(),
                matched_text: "foo".into(),
            },
            SearchHit {
                line_offset: -5,
                start_col: 0,
                end_col: 3,
                preview: "foo".into(),
                matched_text: "foo".into(),
            },
            SearchHit {
                line_offset: 0,
                start_col: 5,
                end_col: 8,
                preview: "foo".into(),
                matched_text: "foo".into(),
            },
        ];
        ctrl.handle_search_results(
            SplitId::from("s1"),
            search_hits,
            None,
            grids.get(&SplitId::from("s1")),
        );
        // Default search starts at the bottom-most match (index 2, line_offset 0)
        assert_eq!(ctrl.split_searches[&SplitId::from("s1")].selected, 2);

        // Enter searches upward (older match -> index 1, line_offset -5)
        let up_enter =
            ctrl.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            up_enter,
            InputOutcome::Send(ClientMsg::Action(CommandAction::ScrollToLine {
                line_offset: -5,
                ..
            }))
        ));

        // Shift+Enter searches downward (prev/newer -> index 2, line_offset 0)
        let shift_enter =
            ctrl.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT), Some(&snap));
        assert!(matches!(
            shift_enter,
            InputOutcome::Send(ClientMsg::Action(CommandAction::ScrollToLine {
                line_offset: 0,
                ..
            }))
        ));

        // Up/Down match Enter / Shift+Enter direction
        let up_key = ctrl.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            up_key,
            InputOutcome::Send(ClientMsg::Action(CommandAction::ScrollToLine {
                line_offset: -5,
                ..
            }))
        ));
        let down_key =
            ctrl.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            down_key,
            InputOutcome::Send(ClientMsg::Action(CommandAction::ScrollToLine {
                line_offset: 0,
                ..
            }))
        ));

        // Clicking inside search_pill_rect does NOT start text selection
        let pill_click = ctrl.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 45,
                row: 1,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &hits,
            &grids,
        );
        assert!(matches!(pill_click, InputOutcome::None));
        assert!(ctrl.mouse.selecting.is_none());

        // Dragging on split during ScrollbackSearch selects & copies while keeping search open!
        ctrl.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 2,
                row: 2,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &hits,
            &grids,
        );
        let drag_out = ctrl.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 10,
                row: 2,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &hits,
            &grids,
        );
        assert!(matches!(drag_out, InputOutcome::Redraw));
        let sel_ov = ctrl.mouse.selection_overlay().expect("drag highlight active");
        assert_eq!((sel_ov.start_col, sel_ov.start_row, sel_ov.end_col, sel_ov.end_row), (2, 1, 10, 1));
        let copy_out = ctrl.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 10,
                row: 2,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &hits,
            &grids,
        );
        assert!(matches!(
            copy_out,
            InputOutcome::SendMany(ref msgs) if matches!(
                msgs.as_slice(),
                [ClientMsg::CopySelection { start_col: 2, start_row: 1, end_col: 10, end_row: 1, .. }]
            )
        ));
        assert!(ctrl.split_searches.contains_key(&SplitId::from("s1")));
        assert!(!ctrl.overlay.is_open());

        // 2. Scrollback mode: Cmd+F defaults to Backward (bottom-up), Shift+Enter steps prev while keeping input open, and drag selects
        ctrl.split_searches.clear();
        ctrl.overlay = OverlayState::Scrollback(Box::new(ScrollbackState::new(SplitId::from("s1"))));
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::SUPER),
            Some(&snap),
        );
        if let OverlayState::Scrollback(ref sb) = ctrl.overlay {
            assert!(sb.search_input_active);
            assert_eq!(sb.search_dir, Some(ScrollbackSearchDir::Backward));
        } else {
            panic!("expected Scrollback");
        }
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE), Some(&snap));
        let sb_hits = vec![
            SearchHit {
                line_offset: -10,
                start_col: 1,
                end_col: 4,
                preview: "foo".into(),
                matched_text: "foo".into(),
            },
            SearchHit {
                line_offset: -2,
                start_col: 2,
                end_col: 5,
                preview: "foo".into(),
                matched_text: "foo".into(),
            },
        ];
        let initial_goto = ctrl.handle_search_results(
            SplitId::from("s1"),
            sb_hits,
            None,
            grids.get(&SplitId::from("s1")),
        );
        assert!(matches!(
            initial_goto,
            InputOutcome::Send(ClientMsg::Scrollback {
                action: ScrollbackAction::GotoPoint { line_offset: -2, col: 2 },
                ..
            })
        ));
        // Up goes older (-10), Shift+Enter reverses back (-2) without closing search bar
        let sb_up = ctrl.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            sb_up,
            InputOutcome::Send(ClientMsg::Scrollback {
                action: ScrollbackAction::GotoPoint { line_offset: -10, col: 1 },
                ..
            })
        ));
        let sb_shift_enter =
            ctrl.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT), Some(&snap));
        assert!(matches!(
            sb_shift_enter,
            InputOutcome::Send(ClientMsg::Scrollback {
                action: ScrollbackAction::GotoPoint { line_offset: -2, col: 2 },
                ..
            })
        ));
        assert!(matches!(
            ctrl.overlay,
            OverlayState::Scrollback(ref sb) if sb.search_input_active
        ));

        // Dragging on split in scrollback mode copies selection (advance timestamp beyond MULTI_CLICK_WINDOW)
        let t_sb = Instant::now() + Duration::from_secs(2);
        ctrl.handle_mouse_at(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 1,
                row: 2,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &hits,
            &grids,
            t_sb,
        );
        ctrl.handle_mouse_at(
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 6,
                row: 2,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &hits,
            &grids,
            t_sb + Duration::from_millis(20),
        );
        let sb_copy = ctrl.handle_mouse_at(
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 6,
                row: 2,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &hits,
            &grids,
            t_sb + Duration::from_millis(40),
        );
        assert!(matches!(
            sb_copy,
            InputOutcome::SendMany(ref msgs) if matches!(
                msgs.as_slice(),
                [ClientMsg::CopySelection { start_col: 1, start_row: 1, end_col: 6, end_row: 1, .. }]
            )
        ));
    }

    #[test]
    fn cmd_p_cycling_handles_alternate_keys_and_key_release_fallbacks() {
        use termul_proto::TabSummary;
        let mut snap = sample_snapshot();
        snap.tabs = vec![
            TabSummary {
                id: TabId::from("t1"),
                title: "one".into(),
                pinned: false,
                is_favorite: false,
                split_count: 1,
                is_active: true,
                preview: None,
            },
            TabSummary {
                id: TabId::from("t2"),
                title: "two".into(),
                pinned: false,
                is_favorite: false,
                split_count: 1,
                is_active: false,
                preview: None,
            },
        ];
        let mut ctrl = InputController::default();

        // 1. Shift+Cmd+P arriving with stripped SHIFT (REPORT_ALTERNATE_KEYS uppercase 'P' + SUPER) opens CommandPalette
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('P'), KeyModifiers::SUPER),
            Some(&snap),
        );
        assert!(matches!(ctrl.overlay, OverlayState::CommandPalette { .. }));
        ctrl.overlay = OverlayState::None;

        // 2. Cmd+P -> Cmd+P enters hold_cycling at selected=1 (t2), Shift+P steps back to 0 (t1),
        //    Cmd+P steps to 1 (t2), and Release('p') without SUPER commits FocusTab
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::SUPER),
            Some(&snap),
        );
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::SUPER),
            Some(&snap),
        );
        assert!(matches!(
            ctrl.overlay,
            OverlayState::RecentTabSwitcher {
                selected: 1,
                hold_cycling: true,
            }
        ));
        // Stepping back with stripped SHIFT ('P' + empty modifiers while hold_cycling or 'P' + SUPER)
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('P'), KeyModifiers::SUPER),
            Some(&snap),
        );
        assert!(matches!(
            ctrl.overlay,
            OverlayState::RecentTabSwitcher {
                selected: 0,
                hold_cycling: true,
            }
        ));
        // Step forward again to selected=1 (t2)
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::SUPER),
            Some(&snap),
        );
        // Release('p') while SUPER still held does NOT commit early
        let still_held = ctrl.handle_key(
            KeyEvent::new_with_kind(
                KeyCode::Char('p'),
                KeyModifiers::SUPER,
                KeyEventKind::Release,
            ),
            Some(&snap),
        );
        assert!(matches!(still_held, InputOutcome::None));
        assert!(matches!(ctrl.overlay, OverlayState::RecentTabSwitcher { .. }));

        // Release('p') after SUPER was released commits t2!
        let fallback_commit = ctrl.handle_key(
            KeyEvent::new_with_kind(KeyCode::Char('p'), KeyModifiers::NONE, KeyEventKind::Release),
            Some(&snap),
        );
        assert!(matches!(
            fallback_commit,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(ref id))) if id == &TabId::from("t2")
        ));
        assert!(!ctrl.overlay.is_open());
    }

    #[test]
    fn opt_and_cmd_arrows_and_backspace_in_pty_and_overlays() {
        // 1. Forwarded PTY input sequences
        assert_eq!(
            encode_key_event(KeyEvent::new(KeyCode::Left, KeyModifiers::ALT)),
            Some(b"\x1bb".to_vec())
        );
        assert_eq!(
            encode_key_event(KeyEvent::new(KeyCode::Right, KeyModifiers::ALT)),
            Some(b"\x1bf".to_vec())
        );
        assert_eq!(
            encode_key_event(KeyEvent::new(KeyCode::Left, KeyModifiers::SUPER)),
            Some(vec![0x01])
        );
        assert_eq!(
            encode_key_event(KeyEvent::new(KeyCode::Right, KeyModifiers::SUPER)),
            Some(vec![0x05])
        );
        assert_eq!(
            encode_key_event(KeyEvent::new(KeyCode::Backspace, KeyModifiers::ALT)),
            Some(vec![0x1b, 0x7f])
        );
        assert_eq!(
            encode_key_event(KeyEvent::new(KeyCode::Backspace, KeyModifiers::SUPER)),
            Some(vec![0x15])
        );
        assert_eq!(
            encode_key_event(KeyEvent::new(KeyCode::Delete, KeyModifiers::ALT)),
            Some(b"\x1bd".to_vec())
        );
        assert_eq!(
            encode_key_event(KeyEvent::new(KeyCode::Delete, KeyModifiers::SUPER)),
            Some(vec![0x0b])
        );

        // 2. TextPrompt & other overlays edit with cursor movement
        let snap = sample_snapshot();
        let mut ctrl = InputController {
            overlay: OverlayState::TextPrompt {
                kind: PromptKind::CreateWindow,
                input: TextInput::new("alpha beta"),
            },
            ..Default::default()
        };
        ctrl.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::ALT), Some(&snap));
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
            Some(&snap),
        ); // deletes space -> "alphabeta"
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('-'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            ctrl.overlay,
            OverlayState::TextPrompt { ref input, .. } if input.as_str() == "alpha-beta"
        ));
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Left, KeyModifiers::SUPER),
            Some(&snap),
        );
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('X'), KeyModifiers::SHIFT), Some(&snap));
        assert!(matches!(
            ctrl.overlay,
            OverlayState::TextPrompt { ref input, .. } if input.as_str() == "Xalpha-beta"
        ));
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::ALT),
            Some(&snap),
        ); // deletes "X" left of cursor -> "alpha-beta"
        assert!(matches!(
            ctrl.overlay,
            OverlayState::TextPrompt { ref input, .. } if input.as_str() == "alpha-beta"
        ));
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Delete, KeyModifiers::ALT),
            Some(&snap),
        ); // deletes "alpha" right of cursor -> "-beta"
        assert!(matches!(
            ctrl.overlay,
            OverlayState::TextPrompt { ref input, .. } if input.as_str() == "-beta"
        ));

        // 3. Per-split search sends SearchScrollback on Opt+Backspace
        ctrl.overlay = OverlayState::None;
        ctrl.split_searches.insert(
            SplitId::from("s1"),
            SplitSearchState {
                query: TextInput::new("one two"),
                mode: SearchMode::Plain,
                matches: vec![],
                selected: 0,
                error: None,
            },
        );
        let search_del = ctrl.handle_key(
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::ALT),
            Some(&snap),
        );
        assert!(matches!(
            search_del,
            InputOutcome::Send(ClientMsg::SearchScrollback { ref query, .. }) if query == "one "
        ));
    }

    #[test]
    fn prefix_question_mark_opens_keyboard_shortcuts_overlay() {
        let snap = sample_snapshot();
        let mut ctrl = InputController::default();

        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        let out = ctrl.handle_key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(out, InputOutcome::Redraw));
        assert!(matches!(
            ctrl.overlay,
            OverlayState::KeyBindings { selected: 0, .. }
        ));

        ctrl.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            ctrl.overlay,
            OverlayState::KeyBindings { selected: 1, .. }
        ));

        ctrl.handle_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            ctrl.overlay,
            OverlayState::KeyBindings { ref query, selected: 0 } if query.as_str() == "z"
        ));

        ctrl.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), Some(&snap));
        assert!(!ctrl.overlay.is_open());
    }

    #[test]
    fn drag_selection_triggers_scrollback_at_top_and_bottom_edges() {
        let mut snap = sample_snapshot();
        // Put s1 at (0, 2, 80, 10) so rows above (0, 1) and below (12, 13) exist for overshoot.
        snap.splits[0].rect = Rect::new(0, 2, 80, 10);
        let hits = HitRegions::default();
        let mut grids = HashMap::new();
        let mut grid = SplitGrid::new(80, 10);
        grid.history_size = 20;
        grid.display_offset = 0;
        grids.insert(SplitId::from("s1"), grid);

        let down = |c, r| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: c,
            row: r,
            modifiers: KeyModifiers::NONE,
        };
        let drag = |c, r| MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: c,
            row: r,
            modifiers: KeyModifiers::NONE,
        };
        let up = |c, r| MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: c,
            row: r,
            modifiers: KeyModifiers::NONE,
        };

        let mut ctrl = InputController::default();
        let t0 = Instant::now();

        // 1. Horizontal drag along top row (row 2) or bottom row (row 11) must NOT trigger edge scroll.
        ctrl.handle_mouse_at(down(2, 2), Some(&snap), &hits, &grids, t0);
        let horiz_top = ctrl.handle_mouse_at(
            drag(25, 2),
            Some(&snap),
            &hits,
            &grids,
            t0 + Duration::from_millis(20),
        );
        assert!(matches!(horiz_top, InputOutcome::Redraw));
        assert!(ctrl.next_drag_scroll_at().is_none());
        let no_scroll_yet =
            ctrl.poll_drag_scroll_at(&grids, t0 + Duration::from_millis(500));
        assert!(matches!(no_scroll_yet, InputOutcome::None));
        ctrl.handle_mouse_at(
            up(25, 2),
            Some(&snap),
            &hits,
            &grids,
            t0 + Duration::from_millis(520),
        );

        let t1 = t0 + Duration::from_secs(2);
        grids.get_mut(&SplitId::from("s1")).unwrap().display_offset = 5;
        ctrl.handle_mouse_at(down(2, 11), Some(&snap), &hits, &grids, t1);
        let horiz_bot = ctrl.handle_mouse_at(
            drag(25, 11),
            Some(&snap),
            &hits,
            &grids,
            t1 + Duration::from_millis(20),
        );
        assert!(matches!(horiz_bot, InputOutcome::Redraw));
        assert!(ctrl.next_drag_scroll_at().is_none());
        ctrl.handle_mouse_at(
            up(25, 11),
            Some(&snap),
            &hits,
            &grids,
            t1 + Duration::from_millis(40),
        );

        // 2. Dragging past top edge immediately emits ScrollViewport { delta > 0 }, scales up to 3,
        //    rate-limits rapid drag moves within 50ms, and ticks on poll_drag_scroll_at.
        let t2 = t1 + Duration::from_secs(2);
        grids.get_mut(&SplitId::from("s1")).unwrap().display_offset = 0;
        // Start anchor at col 10, screen row 7 -> local row 5, grid line 5.
        ctrl.handle_mouse_at(down(10, 7), Some(&snap), &hits, &grids, t2);
        // Overshoot 1 row above top (row 1) -> immediate delta 1.
        let past_top = ctrl.handle_mouse_at(
            drag(4, 1),
            Some(&snap),
            &hits,
            &grids,
            t2 + Duration::from_millis(20),
        );
        assert!(matches!(
            past_top,
            InputOutcome::Send(ClientMsg::ScrollViewport { ref split_id, delta: 1 })
                if split_id == &SplitId::from("s1")
        ));
        assert_eq!(
            ctrl.next_drag_scroll_at(),
            Some(t2 + Duration::from_millis(70))
        );
        // Simulate server advancing display_offset by 1.
        grids.get_mut(&SplitId::from("s1")).unwrap().display_offset = 1;
        ctrl.on_grid_damage(&SplitId::from("s1"), grids.get(&SplitId::from("s1")));

        // Another drag event 10ms later at row 0 (overshoot 2) is rate-limited (no extra ScrollViewport yet).
        let rapid_drag = ctrl.handle_mouse_at(
            drag(3, 0),
            Some(&snap),
            &hits,
            &grids,
            t2 + Duration::from_millis(30),
        );
        assert!(matches!(rapid_drag, InputOutcome::Redraw));
        // Poll at +70ms fires with delta 2 (clamped up to 3).
        let tick1 = ctrl.poll_drag_scroll_at(&grids, t2 + Duration::from_millis(70));
        assert!(matches!(
            tick1,
            InputOutcome::Send(ClientMsg::ScrollViewport { delta: 2, .. })
        ));
        grids.get_mut(&SplitId::from("s1")).unwrap().display_offset = 3;
        ctrl.on_grid_damage(&SplitId::from("s1"), grids.get(&SplitId::from("s1")));

        // Verify negative grid-line selection end & original positive anchor line on MouseUp.
        // display_offset is 3, pointer is clamped to local row 0 -> grid line -3.
        let ov = ctrl.mouse.selection_overlay().unwrap();
        assert_eq!(
            (ov.start_col, ov.start_row, ov.end_col, ov.end_row),
            (10, 5, 3, -3)
        );

        // Returning mouse inside split (row 5) stops timer while preserving selection.
        let inside_drag = ctrl.handle_mouse_at(
            drag(6, 5),
            Some(&snap),
            &hits,
            &grids,
            t2 + Duration::from_millis(80),
        );
        assert!(matches!(inside_drag, InputOutcome::Redraw));
        assert!(ctrl.next_drag_scroll_at().is_none());

        // Drag onto top edge row itself (row 2) waits 120ms dwell before scrolling, then 50ms interval.
        let edge_row = ctrl.handle_mouse_at(
            drag(4, 2),
            Some(&snap),
            &hits,
            &grids,
            t2 + Duration::from_millis(90),
        );
        assert!(matches!(edge_row, InputOutcome::Redraw));
        assert_eq!(
            ctrl.next_drag_scroll_at(),
            Some(t2 + Duration::from_millis(210))
        );
        assert!(matches!(
            ctrl.poll_drag_scroll_at(&grids, t2 + Duration::from_millis(150)),
            InputOutcome::None
        ));
        assert!(matches!(
            ctrl.poll_drag_scroll_at(&grids, t2 + Duration::from_millis(210)),
            InputOutcome::Send(ClientMsg::ScrollViewport { delta: 1, .. })
        ));
        grids.get_mut(&SplitId::from("s1")).unwrap().display_offset = 4;
        ctrl.on_grid_damage(&SplitId::from("s1"), grids.get(&SplitId::from("s1")));

        // Release copies full multi-page grid-line range (-4..=5) and clears drag scroll timer.
        let copy_out = ctrl.handle_mouse_at(
            up(4, 2),
            Some(&snap),
            &hits,
            &grids,
            t2 + Duration::from_millis(230),
        );
        assert!(matches!(
            copy_out,
            InputOutcome::SendMany(ref msgs) if matches!(
                msgs.as_slice(),
                [ClientMsg::CopySelection { start_col: 4, start_row: -4, end_col: 10, end_row: 5, .. }]
            )
        ));
        assert!(ctrl.next_drag_scroll_at().is_none());

        // 3. Top of history stops scrolling cleanly.
        let t3 = t2 + Duration::from_secs(2);
        grids.get_mut(&SplitId::from("s1")).unwrap().display_offset = 20;
        ctrl.handle_mouse_at(down(5, 6), Some(&snap), &hits, &grids, t3);
        let at_top = ctrl.handle_mouse_at(
            drag(5, 1),
            Some(&snap),
            &hits,
            &grids,
            t3 + Duration::from_millis(10),
        );
        assert!(matches!(at_top, InputOutcome::Redraw));
        assert!(ctrl.next_drag_scroll_at().is_none());
        ctrl.handle_mouse_at(
            up(5, 1),
            Some(&snap),
            &hits,
            &grids,
            t3 + Duration::from_millis(20),
        );

        // 4. Dragging past bottom edge while scrolled scrolls down (delta < 0) and stops at offset 0.
        let t4 = t3 + Duration::from_secs(2);
        grids.get_mut(&SplitId::from("s1")).unwrap().display_offset = 2;
        ctrl.handle_mouse_at(down(5, 5), Some(&snap), &hits, &grids, t4);
        let past_bot = ctrl.handle_mouse_at(
            drag(8, 12),
            Some(&snap),
            &hits,
            &grids,
            t4 + Duration::from_millis(20),
        );
        assert!(matches!(
            past_bot,
            InputOutcome::Send(ClientMsg::ScrollViewport { delta: -1, .. })
        ));
        grids.get_mut(&SplitId::from("s1")).unwrap().display_offset = 0;
        ctrl.on_grid_damage(&SplitId::from("s1"), grids.get(&SplitId::from("s1")));
        assert!(ctrl.next_drag_scroll_at().is_none());
        ctrl.stop_drag_scroll();
        ctrl.handle_mouse_at(
            up(8, 12),
            Some(&snap),
            &hits,
            &grids,
            t4 + Duration::from_millis(40),
        );

        // 5. Per-split search sends ScrollViewport; Scrollback mode sends ScrollViewportLines.
        let t5 = t4 + Duration::from_secs(2);
        grids.get_mut(&SplitId::from("s1")).unwrap().display_offset = 3;
        ctrl.overlay = OverlayState::None;
        ctrl.split_searches
            .insert(SplitId::from("s1"), SplitSearchState::new(SearchMode::Plain));
        ctrl.handle_mouse_at(down(4, 6), Some(&snap), &hits, &grids, t5);
        let search_edge = ctrl.handle_mouse_at(
            drag(4, 1),
            Some(&snap),
            &hits,
            &grids,
            t5 + Duration::from_millis(20),
        );
        assert!(matches!(
            search_edge,
            InputOutcome::Send(ClientMsg::ScrollViewport { delta: 1, .. })
        ));
        ctrl.handle_mouse_at(
            up(4, 1),
            Some(&snap),
            &hits,
            &grids,
            t5 + Duration::from_millis(40),
        );

        let t6 = t5 + Duration::from_secs(2);
        ctrl.overlay = OverlayState::Scrollback(Box::new(ScrollbackState::new(SplitId::from("s1"))));
        ctrl.handle_mouse_at(down(4, 6), Some(&snap), &hits, &grids, t6);
        let sb_edge = ctrl.handle_mouse_at(
            drag(4, 0),
            Some(&snap),
            &hits,
            &grids,
            t6 + Duration::from_millis(20),
        );
        assert!(matches!(
            sb_edge,
            InputOutcome::Send(ClientMsg::Scrollback {
                action: ScrollbackAction::ScrollViewportLines(2),
                ..
            })
        ));
        ctrl.handle_mouse_at(
            up(4, 0),
            Some(&snap),
            &hits,
            &grids,
            t6 + Duration::from_millis(40),
        );
    }

    #[test]
    fn repeatable_prefix_mode_timing_and_fallthrough() {
        let snap = sample_snapshot();
        let mut ctrl = InputController::default();
        let t0 = Instant::now();

        // Prefix + L starts repeatable mode
        ctrl.handle_key_at(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
            t0,
        );
        let r1 = ctrl.handle_key_at(
            KeyEvent::new(KeyCode::Char('L'), KeyModifiers::SHIFT),
            Some(&snap),
            t0 + Duration::from_millis(10),
        );
        assert!(matches!(
            r1,
            InputOutcome::Send(ClientMsg::Action(CommandAction::ResizeSplit {
                dir: Direction::Right,
                ..
            }))
        ));
        assert!(ctrl.next_prefix_repeat_at().is_some());

        // Second L within timeout repeats resize without re-pressing prefix
        let r2 = ctrl.handle_key_at(
            KeyEvent::new(KeyCode::Char('L'), KeyModifiers::SHIFT),
            Some(&snap),
            t0 + Duration::from_millis(200),
        );
        assert!(matches!(
            r2,
            InputOutcome::Send(ClientMsg::Action(CommandAction::ResizeSplit {
                dir: Direction::Right,
                ..
            }))
        ));

        // Pressing an unrelated key ('a') cancels repeat mode AND forwards 'a' to PTY without dropping it
        let fwd = ctrl.handle_key_at(
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
            Some(&snap),
            t0 + Duration::from_millis(300),
        );
        assert!(ctrl.next_prefix_repeat_at().is_none());
        assert!(matches!(
            fwd,
            InputOutcome::Send(ClientMsg::InputBytes { ref bytes, .. }) if bytes == b"a"
        ));

        // Expiry after repeat_timeout_ms stops repeat mode
        ctrl.handle_key_at(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
            t0 + Duration::from_secs(2),
        );
        ctrl.handle_key_at(
            KeyEvent::new(KeyCode::Char('='), KeyModifiers::NONE),
            Some(&snap),
            t0 + Duration::from_secs(2),
        );
        assert!(ctrl.next_prefix_repeat_at().is_some());
        let expired = ctrl.handle_key_at(
            KeyEvent::new(KeyCode::Char('='), KeyModifiers::NONE),
            Some(&snap),
            t0 + Duration::from_secs(4),
        );
        assert!(ctrl.next_prefix_repeat_at().is_none());
        assert!(matches!(
            expired,
            InputOutcome::Send(ClientMsg::InputBytes { ref bytes, .. }) if bytes == b"="
        ));
    }

    #[test]
    fn custom_prefix_chords_and_multi_key_aliases_override_defaults() {
        let mut snap = sample_snapshot();
        snap.tabs = vec![
            termul_proto::TabSummary {
                id: TabId::from("t1"),
                title: "one".into(),
                pinned: false,
                is_favorite: false,
                split_count: 1,
                is_active: true,
                preview: None,
            },
            termul_proto::TabSummary {
                id: TabId::from("t2"),
                title: "two".into(),
                pinned: false,
                is_favorite: false,
                split_count: 1,
                is_active: false,
                preview: None,
            },
        ];

        let mut cfg = Config::default();
        cfg.keys.prev_tab = KeyBindingList::from_slice(&["shift+left", "alt+H"]);
        cfg.keys.next_tab = KeyBindingList::from_slice(&["shift+right", "alt+L"]);
        cfg.keys.prefix_chords.next_layout = KeyBindingList::single("space");
        cfg.keys.prefix_chords.join_pane = KeyBindingList::single("j");
        cfg.keys.prefix_chords.send_pane = KeyBindingList::single("s");
        cfg.keys.prefix_chords.focus_first_tab = KeyBindingList::single("0");
        cfg.keys.prefix_chords.focus_last_tab_index = KeyBindingList::single("9");
        cfg.keys.prefix_chords.send_prefix = KeyBindingList::single("ctrl+a");

        let mut ctrl = InputController::default();
        ctrl.apply_config(&cfg);

        // Multi-key alias Alt+Shift+H -> prev_tab
        let prev = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('H'), KeyModifiers::ALT | KeyModifiers::SHIFT),
            Some(&snap),
        );
        assert!(matches!(
            prev,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(ref id))) if id == &TabId::from("t2")
        ));

        // Custom prefix chords take precedence over built-in defaults
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        assert!(matches!(
            ctrl.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), Some(&snap)),
            InputOutcome::Send(ClientMsg::Action(CommandAction::NextLayout))
        ));

        ctrl.prefix_repeat_until = None;
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            ctrl.overlay,
            OverlayState::PanePicker {
                mode: PaneTransferMode::Join,
                ..
            }
        ));
        ctrl.overlay = OverlayState::None;

        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            ctrl.overlay,
            OverlayState::PanePicker {
                mode: PaneTransferMode::Send,
                ..
            }
        ));
        ctrl.overlay = OverlayState::None;

        // prefix 0 -> first tab; prefix 9 -> last tab
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        let first_tab = ctrl.handle_key(KeyEvent::new(KeyCode::Char('0'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            first_tab,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(ref id))) if id == &TabId::from("t1")
        ));

        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        let last_tab = ctrl.handle_key(KeyEvent::new(KeyCode::Char('9'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            last_tab,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(ref id))) if id == &TabId::from("t2")
        ));

        // send_prefix sends Ctrl+A bytes to PTY
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        let sent = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
            Some(&snap),
        );
        assert!(matches!(
            sent,
            InputOutcome::Send(ClientMsg::InputBytes { ref bytes, .. }) if bytes == &[0x01]
        ));
    }

    #[test]
    fn vim_navigator_passes_through_to_vim_and_switches_when_in_shell() {
        let mut snap = sample_snapshot();
        // Single split passes Ctrl+H through even with vim_navigator=true
        let mut ctrl = InputController::default();
        let cfg = Config {
            vim_navigator: true,
            ..Config::default()
        };
        ctrl.apply_config(&cfg);

        let single_out = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL),
            Some(&snap),
        );
        assert!(matches!(
            single_out,
            InputOutcome::Send(ClientMsg::InputBytes { .. })
        ));

        // Multi-split with shell focused -> FocusDirection(Left) & Ctrl+\ -> FocusLastSplit
        snap.splits.push(SplitLayoutInfo {
            id: SplitId::from("s2"),
            rect: Rect::new(41, 1, 39, 23),
            focused: false,
            cwd: "/tmp".into(),
            process_name: "zsh".into(),
            ssh: None,
            pending_reconnect_cmd: None,
            mouse_mode: MouseMode::None,
            pane_title: None,
        });
        let nav_out = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL),
            Some(&snap),
        );
        assert!(matches!(
            nav_out,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusDirection(Direction::Left)))
        ));
        let last_out = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('\\'), KeyModifiers::CONTROL),
            Some(&snap),
        );
        assert!(matches!(
            last_out,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusLastSplit))
        ));

        // When focused split is running nvim, Ctrl+H passes through to nvim
        snap.splits[0].process_name = "nvim".into();
        let vim_out = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL),
            Some(&snap),
        );
        assert!(matches!(
            vim_out,
            InputOutcome::Send(ClientMsg::InputBytes { .. })
        ));
    }

    #[test]
    fn pane_picker_path_picker_regex_search_and_copy_cwd() {
        use termul_proto::SearchPreset;
        let mut snap = sample_snapshot();
        snap.tabs = vec![
            termul_proto::TabSummary {
                id: TabId::from("t1"),
                title: "current".into(),
                pinned: false,
                is_favorite: false,
                split_count: 1,
                is_active: true,
                preview: None,
            },
            termul_proto::TabSummary {
                id: TabId::from("t2"),
                title: "logs".into(),
                pinned: false,
                is_favorite: false,
                split_count: 1,
                is_active: false,
                preview: None,
            },
        ];

        let mut ctrl = InputController::default();

        // 1. Copy CWD chord (`prefix Y`)
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        let cwd_out = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('Y'), KeyModifiers::SHIFT),
            Some(&snap),
        );
        assert!(matches!(cwd_out, InputOutcome::CopyClipboard(ref s) if s == "/tmp"));

        // 2. PanePicker (`prefix @`), Tab toggles axis, Enter emits JoinPane
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('@'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            ctrl.overlay,
            OverlayState::PanePicker {
                mode: PaneTransferMode::Join,
                axis: Axis::Horizontal,
                ..
            }
        ));
        ctrl.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            ctrl.overlay,
            OverlayState::PanePicker {
                axis: Axis::Vertical,
                ..
            }
        ));
        let join_out = ctrl.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            join_out,
            InputOutcome::Send(ClientMsg::Action(CommandAction::JoinPane {
                ref source_tab,
                axis: Axis::Vertical,
                ..
            })) if source_tab == &TabId::from("t2")
        ));
        ctrl.overlay = OverlayState::None;

        // 3. PathPicker (`prefix f`) -> ExtractPaneItems -> Ctrl+Y / Tab / Enter
        let sample_items = vec![
            ExtractedItem {
                kind: ExtractedItemKind::FilePath,
                display: "src/main.rs:12".into(),
                target: "/tmp/src/main.rs".into(),
                line: Some(12),
                exists: true,
                context: "error at src/main.rs:12".into(),
            },
            ExtractedItem {
                kind: ExtractedItemKind::Url,
                display: "https://example.com".into(),
                target: "https://example.com".into(),
                line: None,
                exists: true,
                context: "see https://example.com".into(),
            },
        ];
        let open_pp = |ctrl: &mut InputController| {
            ctrl.handle_key(
                KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
                Some(&snap),
            );
            let req = ctrl.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE), Some(&snap));
            assert!(matches!(
                req,
                InputOutcome::Send(ClientMsg::ExtractPaneItems { .. })
            ));
            ctrl.handle_extracted_items(SplitId::from("s1"), sample_items.clone());
        };
        open_pp(&mut ctrl);
        let copy_item = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
            Some(&snap),
        );
        assert!(matches!(copy_item, InputOutcome::CopyClipboard(ref s) if s == "src/main.rs:12"));
        assert!(!ctrl.overlay.is_open());

        open_pp(&mut ctrl);
        let paste_item = ctrl.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            paste_item,
            InputOutcome::Send(ClientMsg::Paste { ref text, .. }) if text == "src/main.rs:12"
        ));
        assert!(!ctrl.overlay.is_open());

        open_pp(&mut ctrl);
        let open_file = ctrl.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            open_file,
            InputOutcome::Send(ClientMsg::Action(CommandAction::OpenPathInEditor {
                ref path,
                line: Some(12),
            })) if path == "/tmp/src/main.rs"
        ));

        open_pp(&mut ctrl);
        ctrl.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), Some(&snap));
        let open_url = ctrl.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(open_url, InputOutcome::OpenUrl(ref u) if u == "https://example.com"));
        ctrl.overlay = OverlayState::None;

        // 4. ScrollbackSearch Ctrl+R toggles Regex, Tab cycles Preset, Ctrl+Y copies matched_text
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::SUPER),
            Some(&snap),
        );
        let rx_toggle = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
            Some(&snap),
        );
        assert!(matches!(
            rx_toggle,
            InputOutcome::Send(ClientMsg::SearchScrollback {
                mode: SearchMode::Regex,
                ..
            })
        ));
        let preset_cycle = ctrl.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            preset_cycle,
            InputOutcome::Send(ClientMsg::SearchScrollback {
                mode: SearchMode::Preset(SearchPreset::Url),
                ..
            })
        ));
        ctrl.handle_search_results(
            SplitId::from("s1"),
            vec![SearchHit {
                line_offset: -1,
                start_col: 0,
                end_col: 19,
                preview: "https://example.com".into(),
                matched_text: "https://example.com".into(),
            }],
            None,
            None,
        );
        let copy_match = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
            Some(&snap),
        );
        assert!(matches!(copy_match, InputOutcome::CopyClipboard(ref s) if s == "https://example.com"));
    }

    #[test]
    fn move_tab_picker_and_cmd_p_hold_release_poller_and_modifier_press_fallback() {
        use crossterm::event::ModifierKeyCode;
        use termul_proto::{TabSummary, WindowSummary};

        let mut snap = sample_snapshot();
        snap.window_id = WindowId::from("w1");
        snap.window_name = "main".into();
        snap.windows = vec![
            WindowSummary {
                id: WindowId::from("w1"),
                name: "main".into(),
                tab_count: 2,
                is_current: true,
                tabs: Vec::new(),
            },
            WindowSummary {
                id: WindowId::from("w2"),
                name: "ops".into(),
                tab_count: 1,
                is_current: false,
                tabs: Vec::new(),
            },
        ];
        snap.tabs = vec![
            TabSummary {
                id: TabId::from("t1"),
                title: "shell".into(),
                pinned: false,
                is_favorite: false,
                split_count: 1,
                is_active: true,
                preview: None,
            },
            TabSummary {
                id: TabId::from("t2"),
                title: "logs".into(),
                pinned: false,
                is_favorite: false,
                split_count: 1,
                is_active: false,
                preview: None,
            },
        ];

        let mut ctrl = InputController::default();

        // 1. prefix + m opens MoveTabPicker; Enter sends MoveTabToWindow(ops, follow=false)
        ctrl.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL), Some(&snap));
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(ctrl.overlay, OverlayState::MoveTabPicker { selected: 0, .. }));
        let move_existing = ctrl.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            move_existing,
            InputOutcome::Send(ClientMsg::Action(CommandAction::MoveTabToWindow {
                tab_id: None,
                ref target_window,
                follow: false,
            })) if target_window == "ops"
        ));

        // Typing a brand-new window name + Shift+Enter sets follow=true
        ctrl.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL), Some(&snap));
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE), Some(&snap));
        for ch in ['b', 'u', 'i', 'l', 'd'] {
            ctrl.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), Some(&snap));
        }
        let move_new = ctrl.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT), Some(&snap));
        assert!(matches!(
            move_new,
            InputOutcome::Send(ClientMsg::Action(CommandAction::MoveTabToWindow {
                tab_id: None,
                ref target_window,
                follow: true,
            })) if target_window == "build"
        ));

        // 2. RecentTabSwitcher OS-modifier polling: single Cmd+P / Ctrl+Tab tap stays open without
        // arming the poller or committing on release; 2nd press while modifier held enters hold_cycling,
        // arms the 16ms poller, and commits FocusTab on release!
        let t0 = Instant::now();
        ctrl.handle_key_at_with_os_mods(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::SUPER),
            Some(&snap),
            t0,
            Some(KeyModifiers::SUPER),
        );
        assert!(ctrl.next_quick_switcher_poll_at().is_none());
        let no_commit_single = ctrl.poll_quick_switcher_hold_release_with(
            Some(&snap),
            t0 + Duration::from_millis(16),
            Some(KeyModifiers::NONE),
        );
        assert!(matches!(no_commit_single, InputOutcome::None));
        assert!(matches!(
            ctrl.overlay,
            OverlayState::RecentTabSwitcher {
                selected: 0,
                hold_cycling: false
            }
        ));

        // Second Cmd+P while Cmd physically held enters hold_cycling + arms poll timer
        ctrl.handle_key_at_with_os_mods(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::SUPER),
            Some(&snap),
            t0 + Duration::from_millis(24),
            Some(KeyModifiers::SUPER),
        );
        assert!(matches!(
            ctrl.overlay,
            OverlayState::RecentTabSwitcher {
                selected: 1,
                hold_cycling: true
            }
        ));
        assert!(ctrl.next_quick_switcher_poll_at().is_some());

        // Polling while Cmd still held returns None; polling once Cmd is released commits t2!
        let still_held = ctrl.poll_quick_switcher_hold_release_with(
            Some(&snap),
            t0 + Duration::from_millis(40),
            Some(KeyModifiers::SUPER),
        );
        assert!(matches!(still_held, InputOutcome::None));
        let poll_commit = ctrl.poll_quick_switcher_hold_release_with(
            Some(&snap),
            t0 + Duration::from_millis(56),
            Some(KeyModifiers::NONE),
        );
        assert!(matches!(
            poll_commit,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(ref id))) if id == &TabId::from("t2")
        ));
        assert!(!ctrl.overlay.is_open());
        assert!(ctrl.next_quick_switcher_poll_at().is_none());

        // 2b. Single Ctrl+Tab with OS modifier held immediately opens at selected=1,
        //     arms the 16ms poller, and commits t2 when Ctrl is released!
        ctrl.handle_key_at_with_os_mods(
            KeyEvent::new(KeyCode::Tab, KeyModifiers::CONTROL),
            Some(&snap),
            t0 + Duration::from_millis(60),
            Some(KeyModifiers::CONTROL),
        );
        assert!(matches!(
            ctrl.overlay,
            OverlayState::RecentTabSwitcher {
                selected: 1,
                hold_cycling: true
            }
        ));
        assert!(ctrl.next_quick_switcher_poll_at().is_some());
        let still_held_ctrl = ctrl.poll_quick_switcher_hold_release_with(
            Some(&snap),
            t0 + Duration::from_millis(76),
            Some(KeyModifiers::CONTROL),
        );
        assert!(matches!(still_held_ctrl, InputOutcome::None));
        let poll_commit_ctrl = ctrl.poll_quick_switcher_hold_release_with(
            Some(&snap),
            t0 + Duration::from_millis(92),
            Some(KeyModifiers::NONE),
        );
        assert!(matches!(
            poll_commit_ctrl,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(ref id))) if id == &TabId::from("t2")
        ));
        assert!(!ctrl.overlay.is_open());
        assert!(ctrl.next_quick_switcher_poll_at().is_none());

        // Fast release on single Ctrl+Tab (OS reports NONE) commits t2 right away
        let fast_ctrl_commit = ctrl.handle_key_at_with_os_mods(
            KeyEvent::new(KeyCode::Tab, KeyModifiers::CONTROL),
            Some(&snap),
            t0 + Duration::from_millis(100),
            Some(KeyModifiers::NONE),
        );
        assert!(matches!(
            fast_ctrl_commit,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(ref id))) if id == &TabId::from("t2")
        ));
        assert!(!ctrl.overlay.is_open());

        // 3. Single Cmd+P with OS reporting NONE stays open without committing;
        //    follow-up Cmd+P with OS reporting NONE commits FocusTab("t2")!
        ctrl.handle_key_at_with_os_mods(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::SUPER),
            Some(&snap),
            t0 + Duration::from_millis(120),
            Some(KeyModifiers::NONE),
        );
        assert!(matches!(
            ctrl.overlay,
            OverlayState::RecentTabSwitcher {
                selected: 0,
                hold_cycling: false
            }
        ));
        ctrl.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), Some(&snap));

        ctrl.handle_key_at_with_os_mods(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::SUPER),
            Some(&snap),
            t0 + Duration::from_millis(130),
            Some(KeyModifiers::SUPER),
        );
        let fast_commit = ctrl.handle_key_at_with_os_mods(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::SUPER),
            Some(&snap),
            t0 + Duration::from_millis(140),
            Some(KeyModifiers::NONE),
        );
        assert!(matches!(
            fast_commit,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(ref id))) if id == &TabId::from("t2")
        ));
        assert!(!ctrl.overlay.is_open());

        // 4. Modifier(LeftSuper) after 2nd Cmd+P and Modifier(LeftControl) after 1st Ctrl+Tab
        //    (crossterm release without :3) commit, while Repeat does not
        ctrl.handle_key_at_with_os_mods(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::SUPER),
            Some(&snap),
            t0 + Duration::from_millis(200),
            None,
        );
        ctrl.handle_key_at_with_os_mods(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::SUPER),
            Some(&snap),
            t0 + Duration::from_millis(210),
            None,
        );
        let rep = ctrl.handle_key_at_with_os_mods(
            KeyEvent::new_with_kind(
                KeyCode::Modifier(ModifierKeyCode::LeftSuper),
                KeyModifiers::SUPER,
                KeyEventKind::Repeat,
            ),
            Some(&snap),
            t0 + Duration::from_millis(220),
            None,
        );
        assert!(matches!(rep, InputOutcome::None));
        let press_rel = ctrl.handle_key_at_with_os_mods(
            KeyEvent::new_with_kind(
                KeyCode::Modifier(ModifierKeyCode::LeftSuper),
                KeyModifiers::NONE,
                KeyEventKind::Press,
            ),
            Some(&snap),
            t0 + Duration::from_millis(240),
            None,
        );
        assert!(matches!(
            press_rel,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(ref id))) if id == &TabId::from("t2")
        ));

        ctrl.handle_key_at_with_os_mods(
            KeyEvent::new(KeyCode::Tab, KeyModifiers::CONTROL),
            Some(&snap),
            t0 + Duration::from_millis(260),
            None,
        );
        let press_rel_ctrl = ctrl.handle_key_at_with_os_mods(
            KeyEvent::new_with_kind(
                KeyCode::Modifier(ModifierKeyCode::LeftControl),
                KeyModifiers::NONE,
                KeyEventKind::Press,
            ),
            Some(&snap),
            t0 + Duration::from_millis(280),
            None,
        );
        assert!(matches!(
            press_rel_ctrl,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(ref id))) if id == &TabId::from("t2")
        ));
    }

    #[test]
    fn split_defaults_drop_v_and_s_while_custom_config_works() {
        let snap = sample_snapshot();
        let mut ctrl = InputController::default();

        for ch in ['v', 's'] {
            ctrl.handle_key(
                KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
                Some(&snap),
            );
            let out = ctrl.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), Some(&snap));
            assert!(!ctrl.prefix_active);
            assert!(
                matches!(out, InputOutcome::Redraw),
                "default Prefix+{ch} must not split"
            );
        }

        // Prefix+\ and Prefix+- remain default split chords
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        assert!(matches!(
            ctrl.handle_key(KeyEvent::new(KeyCode::Char('\\'), KeyModifiers::NONE), Some(&snap)),
            InputOutcome::Send(ClientMsg::Action(CommandAction::Split(Axis::Horizontal)))
        ));
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        assert!(matches!(
            ctrl.handle_key(KeyEvent::new(KeyCode::Char('-'), KeyModifiers::NONE), Some(&snap)),
            InputOutcome::Send(ClientMsg::Action(CommandAction::Split(Axis::Vertical)))
        ));

        // Explicit user config can still bind v / s
        let mut cfg = Config::default();
        cfg.keys.prefix_chords.split_horizontal = KeyBindingList::from_slice(&["\\", "v"]);
        cfg.keys.prefix_chords.split_vertical = KeyBindingList::from_slice(&["-", "s"]);
        ctrl.apply_config(&cfg);
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        assert!(matches!(
            ctrl.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE), Some(&snap)),
            InputOutcome::Send(ClientMsg::Action(CommandAction::Split(Axis::Horizontal)))
        ));
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        assert!(matches!(
            ctrl.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE), Some(&snap)),
            InputOutcome::Send(ClientMsg::Action(CommandAction::Split(Axis::Vertical)))
        ));
    }

    #[test]
    fn window_switcher_switches_tabs_across_windows_and_guards_tab_delete() {
        use termul_proto::{TabSummary, WindowSummary};
        let make_tab = |id: &str, title: &str, active: bool| TabSummary {
            id: TabId::from(id),
            title: title.into(),
            pinned: false,
            is_favorite: false,
            split_count: 1,
            is_active: active,
            preview: None,
        };
        let mut snap = sample_snapshot();
        snap.active_tab = TabId::from("t2");
        snap.windows = vec![
            WindowSummary {
                id: WindowId::from("w1"),
                name: "main".into(),
                tab_count: 2,
                is_current: true,
                tabs: vec![
                    make_tab("t1", "shell", false),
                    make_tab("t2", "editor", true),
                ],
            },
            WindowSummary {
                id: WindowId::from("w2"),
                name: "work".into(),
                tab_count: 1,
                is_current: false,
                tabs: vec![make_tab("t3", "deploy-logs", true)],
            },
        ];

        let mut ctrl = InputController::default();
        // Prefix + w opens WindowSwitcher pre-selected on current window's active tab ("t2", idx 2)
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            ctrl.overlay,
            OverlayState::WindowSwitcher { selected: 2, .. }
        ));

        // Delete on a tab row does NOT open DeleteWindowConfirm
        ctrl.handle_key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(ctrl.overlay, OverlayState::WindowSwitcher { .. }));

        // Ctrl+R on a tab row opens RenameTab
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL), Some(&snap));
        assert!(matches!(
            ctrl.overlay,
            OverlayState::TextPrompt {
                kind: PromptKind::RenameTab(ref tid),
                ref input,
            } if tid == &TabId::from("t2") && input.as_str() == "editor"
        ));
        ctrl.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), Some(&snap));

        // Reopen, move Down twice (past "work" header to "deploy-logs") and press Enter -> FocusTab("t3")
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE), Some(&snap));
        ctrl.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), Some(&snap));
        ctrl.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), Some(&snap));
        let focus_out = ctrl.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            focus_out,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(ref tid))) if tid == &TabId::from("t3")
        ));

        // Fuzzy filter by tab title -> Enter sends FocusTab("t3")
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE), Some(&snap));
        for c in "deploy".chars() {
            ctrl.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE), Some(&snap));
        }
        let filtered_out = ctrl.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            filtered_out,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(ref tid))) if tid == &TabId::from("t3")
        ));

        // Non-matching query + Enter creates window with that name
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE), Some(&snap));
        for c in "brandnew".chars() {
            ctrl.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE), Some(&snap));
        }
        let create_out = ctrl.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            create_out,
            InputOutcome::Send(ClientMsg::Action(CommandAction::SwitchOrCreateWindow(ref name))) if name == "brandnew"
        ));
    }

    #[test]
    fn paste_confirm_prompts_on_newlines_and_respects_setting() {
        let snap = sample_snapshot();
        let mut ctrl = InputController::default();

        // Single-line paste goes straight through
        let single = ctrl.handle_paste("echo ok".into(), Some(&snap));
        assert!(matches!(
            single,
            InputOutcome::Send(ClientMsg::Paste { ref text, .. }) if text == "echo ok"
        ));
        assert!(!ctrl.overlay.is_open());

        // Multiline pastes (\n, \r, \r\n) open PasteConfirm; 'y' / Enter sends, 'n' / Esc cancels
        for payload in ["rm -rf /\n", "line1\rline2", "line1\r\nline2"] {
            let prompt = ctrl.handle_paste(payload.into(), Some(&snap));
            assert!(matches!(prompt, InputOutcome::Redraw));
            assert!(matches!(
                ctrl.overlay,
                OverlayState::PasteConfirm { ref text, .. } if text == payload
            ));
            let cancel = ctrl.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), Some(&snap));
            assert!(matches!(cancel, InputOutcome::Redraw));
            assert!(!ctrl.overlay.is_open());

            ctrl.handle_paste(payload.into(), Some(&snap));
            let esc = ctrl.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), Some(&snap));
            assert!(matches!(esc, InputOutcome::Redraw));
            assert!(!ctrl.overlay.is_open());

            ctrl.handle_paste(payload.into(), Some(&snap));
            let confirm_y = ctrl.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), Some(&snap));
            assert!(matches!(
                confirm_y,
                InputOutcome::Send(ClientMsg::Paste { ref text, .. }) if text == payload
            ));
            assert!(!ctrl.overlay.is_open());

            ctrl.handle_paste(payload.into(), Some(&snap));
            let confirm_enter = ctrl.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), Some(&snap));
            assert!(matches!(
                confirm_enter,
                InputOutcome::Send(ClientMsg::Paste { ref text, .. }) if text == payload
            ));
            assert!(!ctrl.overlay.is_open());
        }

        // sync_with_snapshot dismisses PasteConfirm if target split disappears
        ctrl.handle_paste("echo hi\n".into(), Some(&snap));
        assert!(matches!(ctrl.overlay, OverlayState::PasteConfirm { .. }));
        let mut empty_snap = sample_snapshot();
        empty_snap.splits.clear();
        ctrl.sync_with_snapshot(&empty_snap);
        assert!(!ctrl.overlay.is_open());

        // Setting confirm_paste_newlines = false sends multiline paste directly
        let cfg = Config {
            confirm_paste_newlines: false,
            ..Config::default()
        };
        ctrl.apply_config(&cfg);
        let direct = ctrl.handle_paste("echo hi\n".into(), Some(&snap));
        assert!(matches!(
            direct,
            InputOutcome::Send(ClientMsg::Paste { ref text, .. }) if text == "echo hi\n"
        ));
        assert!(!ctrl.overlay.is_open());
    }

    #[test]
    fn shift_cmd_f_global_search_stale_filter_and_jump() {
        let mut snap = snap_with_tab();
        snap.active_tab = TabId::from("t1");
        let mut ctrl = InputController::default();

        // Shift+Cmd+F opens GlobalSearch
        let open = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::SUPER | KeyModifiers::SHIFT),
            Some(&snap),
        );
        assert!(matches!(open, InputOutcome::Redraw));
        assert!(matches!(ctrl.overlay, OverlayState::GlobalSearch { .. }));

        // Typing sends GlobalSearch request and sets loading = true
        let out = ctrl.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            out,
            InputOutcome::Send(ClientMsg::GlobalSearch { ref query }) if query == "a"
        ));
        let out2 = ctrl.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            out2,
            InputOutcome::Send(ClientMsg::GlobalSearch { ref query }) if query == "ab"
        ));

        // Stale response for "a" is ignored
        let stale = ctrl.handle_global_search_results(
            "a".into(),
            vec![GlobalSearchHit {
                window_id: WindowId::from("w1"),
                window_name: "main".into(),
                tab_id: TabId::from("t9"),
                tab_index: 9,
                tab_title: "stale".into(),
                split_id: SplitId::from("s9"),
                split_index: 1,
                split_count: 1,
                is_current_window: true,
                row: 0,
                start_col: 0,
                end_col: 1,
                preview: "a".into(),
                matched_text: "a".into(),
            }],
        );
        assert!(matches!(stale, InputOutcome::None));

        // Matching response populates hits
        let fresh = ctrl.handle_global_search_results(
            "ab".into(),
            vec![
                GlobalSearchHit {
                    window_id: WindowId::from("w1"),
                    window_name: "main".into(),
                    tab_id: TabId::from("t1"),
                    tab_index: 1,
                    tab_title: "shell".into(),
                    split_id: SplitId::from("s1"),
                    split_index: 1,
                    split_count: 1,
                    is_current_window: true,
                    row: 0,
                    start_col: 0,
                    end_col: 2,
                    preview: "ab in t1".into(),
                    matched_text: "ab".into(),
                },
                GlobalSearchHit {
                    window_id: WindowId::from("w1"),
                    window_name: "main".into(),
                    tab_id: TabId::from("t2"),
                    tab_index: 2,
                    tab_title: "logs".into(),
                    split_id: SplitId::from("s2"),
                    split_index: 1,
                    split_count: 2,
                    is_current_window: true,
                    row: 3,
                    start_col: 0,
                    end_col: 2,
                    preview: "ab in t2".into(),
                    matched_text: "ab".into(),
                },
            ],
        );
        assert!(matches!(fresh, InputOutcome::Redraw));

        // Down selects hit 1 (in tab t2), Enter jumps to tab t2 + split s2
        ctrl.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), Some(&snap));
        let jump = ctrl.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            jump,
            InputOutcome::SendMany(ref msgs)
                if msgs.len() == 2
                    && matches!(&msgs[0], ClientMsg::Action(CommandAction::FocusTab(t)) if t == &TabId::from("t2"))
                    && matches!(&msgs[1], ClientMsg::Action(CommandAction::FocusSplit(s)) if s == &SplitId::from("s2"))
        ));
        assert!(!ctrl.overlay.is_open());
    }

    #[test]
    fn mouse_scroll_enters_scrollback_and_auto_exits_at_bottom() {
        let mut snap = snap_with_tab();
        let hits = HitRegions::default();
        let mut grids = HashMap::new();
        let mut ctrl = InputController::default();

        // ScrollUp on normal pane enters scrollback mode with exit_at_bottom = true
        let up = ctrl.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 10,
                row: 5,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &hits,
            &grids,
        );
        assert!(matches!(
            up,
            InputOutcome::SendMany(ref msgs)
                if msgs.len() == 2
                    && matches!(&msgs[0], ClientMsg::Scrollback { action: ScrollbackAction::Enter { scroll_page_up: false }, .. })
                    && matches!(&msgs[1], ClientMsg::Scrollback { action: ScrollbackAction::ScrollViewportLines(3), .. })
        ));
        assert!(matches!(ctrl.overlay, OverlayState::Scrollback(ref sb) if sb.exit_at_bottom));

        // Damage shows display_offset > 0, then ScrollDown at offset 3 exits immediately
        let mut g = make_text_grid(&["line"], 80, 23);
        g.history_size = 50;
        g.display_offset = 3;
        grids.insert(SplitId::from("s1"), g);
        assert!(ctrl.on_grid_damage(&SplitId::from("s1"), grids.get(&SplitId::from("s1"))).is_none());

        let down_exit = ctrl.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 10,
                row: 5,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &hits,
            &grids,
        );
        assert!(matches!(
            down_exit,
            InputOutcome::Send(ClientMsg::Scrollback {
                action: ScrollbackAction::Exit,
                ..
            })
        ));
        assert!(!ctrl.overlay.is_open());

        // App mouse_mode forwards ScrollUp unless Shift is held
        snap.splits[0].mouse_mode = MouseMode::Sgr;
        let forwarded = ctrl.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 10,
                row: 5,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &hits,
            &grids,
        );
        assert!(matches!(forwarded, InputOutcome::Send(ClientMsg::InputBytes { .. })));
        assert!(!ctrl.overlay.is_open());

        let shift_override = ctrl.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 10,
                row: 5,
                modifiers: KeyModifiers::SHIFT,
            },
            Some(&snap),
            &hits,
            &grids,
        );
        assert!(matches!(shift_override, InputOutcome::SendMany(_)));
        assert!(matches!(ctrl.overlay, OverlayState::Scrollback(_)));

        // Keyboard-entered scrollback does NOT auto-exit on ScrollDown
        ctrl.overlay = OverlayState::None;
        ctrl.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL), Some(&snap));
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('['), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(ctrl.overlay, OverlayState::Scrollback(ref sb) if !sb.exit_at_bottom));
        let kb_down = ctrl.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 10,
                row: 5,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &hits,
            &grids,
        );
        assert!(matches!(
            kb_down,
            InputOutcome::Send(ClientMsg::Scrollback {
                action: ScrollbackAction::ScrollViewportLines(-3),
                ..
            })
        ));
        assert!(matches!(ctrl.overlay, OverlayState::Scrollback(_)));
    }

    #[test]
    fn paste_confirm_scrolls_with_keyboard_and_mouse() {
        let snap = sample_snapshot();
        let mut ctrl = InputController::default();
        ctrl.set_paste_confirm_visible_lines(5);
        let text: String = (1..=20).map(|i| format!("echo {i:02}\n")).collect();
        ctrl.handle_paste(text, Some(&snap));

        let cur_scroll = |c: &InputController| match &c.overlay {
            OverlayState::PasteConfirm { scroll, .. } => *scroll,
            other => panic!("expected PasteConfirm, got {other:?}"),
        };
        assert_eq!(cur_scroll(&ctrl), 0);

        ctrl.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), Some(&snap));
        assert_eq!(cur_scroll(&ctrl), 1);
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), Some(&snap));
        assert_eq!(cur_scroll(&ctrl), 2);
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE), Some(&snap));
        assert_eq!(cur_scroll(&ctrl), 1);
        ctrl.handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE), Some(&snap));
        assert_eq!(cur_scroll(&ctrl), 5);
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL), Some(&snap));
        assert_eq!(cur_scroll(&ctrl), 7);
        ctrl.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL), Some(&snap));
        assert_eq!(cur_scroll(&ctrl), 5);
        ctrl.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE), Some(&snap));
        assert_eq!(cur_scroll(&ctrl), 15);
        ctrl.handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE), Some(&snap));
        assert_eq!(cur_scroll(&ctrl), 0);

        // Mouse wheel scroll down/up clamps properly
        let hits = HitRegions {
            paste_confirm_visible_lines: 5,
            ..Default::default()
        };
        let empty = HashMap::new();
        ctrl.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 10,
                row: 5,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &hits,
            &empty,
        );
        assert_eq!(cur_scroll(&ctrl), 3);
        ctrl.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 10,
                row: 5,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &hits,
            &empty,
        );
        assert_eq!(cur_scroll(&ctrl), 0);
    }

    #[test]
    fn multi_split_search_focus_routing_and_cmd_f_twice_visible_search() {
        let mut snap = snap_with_tab();
        snap.splits[0].rect = Rect::new(0, 1, 40, 23);
        snap.splits.push(SplitLayoutInfo {
            id: SplitId::from("s2"),
            rect: Rect::new(41, 1, 39, 23),
            focused: false,
            cwd: "/tmp".into(),
            process_name: "zsh".into(),
            ssh: None,
            pending_reconnect_cmd: None,
            mouse_mode: MouseMode::Sgr,
            pane_title: None,
        });
        let mut ctrl = InputController::default();
        let grids = HashMap::new();
        let hits = HitRegions::default();

        // 1. Open search on s1 and type "a"
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::SUPER),
            Some(&snap),
        );
        let q1 = ctrl.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            q1,
            InputOutcome::Send(ClientMsg::SearchScrollback { ref split_id, ref query, .. })
                if split_id == &SplitId::from("s1") && query == "a"
        ));

        // 2. Click second split (s2) -> sends FocusSplit(s2) and keeps s1's search open
        let click_s2 = ctrl.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 50,
                row: 5,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &hits,
            &grids,
        );
        assert!(matches!(
            click_s2,
            InputOutcome::SendMany(ref msgs)
                if matches!(&msgs[0], ClientMsg::Action(CommandAction::FocusSplit(sid)) if sid == &SplitId::from("s2"))
        ));
        assert!(ctrl.split_searches.contains_key(&SplitId::from("s1")));

        // Apply focus change to snapshot -> typing goes to s2's PTY, not s1's search box
        snap.focused_split = SplitId::from("s2");
        snap.splits[0].focused = false;
        snap.splits[1].focused = true;
        assert!(ctrl.sync_with_snapshot(&snap).is_none());
        assert!(ctrl.split_searches.contains_key(&SplitId::from("s1")));
        let pty_key = ctrl.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            pty_key,
            InputOutcome::Send(ClientMsg::InputBytes { ref split_id, .. })
                if split_id == &SplitId::from("s2")
        ));

        // 3. Cmd+F on s2 opens a SECOND independent search box; typing goes to s2's search box
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::SUPER),
            Some(&snap),
        );
        assert_eq!(ctrl.split_searches.len(), 2);
        let q2 = ctrl.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            q2,
            InputOutcome::Send(ClientMsg::SearchScrollback { ref split_id, ref query, .. })
                if split_id == &SplitId::from("s2") && query == "b"
        ));
        assert_eq!(ctrl.split_searches[&SplitId::from("s1")].query.as_str(), "a");
        assert_eq!(ctrl.split_searches[&SplitId::from("s2")].query.as_str(), "b");

        // 4. Clicking s1's pill sends FocusSplit(s1) without starting selection
        let pill_hits = HitRegions {
            search_pill_rects: vec![
                (SplitId::from("s1"), Rect::new(10, 1, 28, 1)),
                (SplitId::from("s2"), Rect::new(50, 1, 28, 1)),
            ],
            ..Default::default()
        };
        let click_s1_pill = ctrl.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 15,
                row: 1,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &pill_hits,
            &grids,
        );
        assert!(matches!(
            click_s1_pill,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusSplit(ref sid)))
                if sid == &SplitId::from("s1")
        ));
        assert!(ctrl.mouse.selecting.is_none());

        // 5. Esc on focused s2 closes ONLY s2's search box
        ctrl.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), Some(&snap));
        assert!(!ctrl.split_searches.contains_key(&SplitId::from("s2")));
        assert!(ctrl.split_searches.contains_key(&SplitId::from("s1")));

        // 6. Focus s1 and press Cmd+F while s1 already has a non-empty search box ->
        // opens a fresh, independent tab-level VisibleScreenSearch WITHOUT reusing/overwriting s1's box!
        snap.focused_split = SplitId::from("s1");
        snap.splits[0].focused = true;
        snap.splits[1].focused = false;
        let to_vis = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::SUPER),
            Some(&snap),
        );
        assert!(matches!(to_vis, InputOutcome::Redraw));
        assert!(matches!(
            ctrl.overlay,
            OverlayState::VisibleScreenSearch {
                ref query,
                ref return_to_scrollback,
                ..
            } if query.is_empty() && return_to_scrollback.is_none()
        ));
        assert_eq!(ctrl.split_searches[&SplitId::from("s1")].query.as_str(), "a");

        // Type "a" inside the independent tab search bar -> sends SearchVisibleSplits
        let vis_q =
            ctrl.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            vis_q,
            InputOutcome::Send(ClientMsg::SearchVisibleSplits { ref query, .. }) if query == "a"
        ));

        // Populate matches across both s1 and s2; Enter steps to s2 focusing it (never ScrollToLine)
        ctrl.handle_visible_splits_search_results(
            "a".into(),
            SearchMode::Plain,
            vec![
                (
                    SplitId::from("s1"),
                    vec![SearchHit {
                        line_offset: 1,
                        start_col: 0,
                        end_col: 1,
                        preview: "a1".into(),
                        matched_text: "a".into(),
                    }],
                ),
                (
                    SplitId::from("s2"),
                    vec![SearchHit {
                        line_offset: 2,
                        start_col: 0,
                        end_col: 1,
                        preview: "a2".into(),
                        matched_text: "a".into(),
                    }],
                ),
            ],
            None,
            Some(&snap),
        );
        let step_next =
            ctrl.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            step_next,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusSplit(ref sid)))
                if sid == &SplitId::from("s2")
        ));

        // Pressing Cmd+F again closes VisibleScreenSearch WITHOUT overwriting s1's search box ("a")
        let back = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::SUPER),
            Some(&snap),
        );
        assert!(matches!(back, InputOutcome::Redraw));
        assert!(!ctrl.overlay.is_open());
        assert_eq!(ctrl.split_searches[&SplitId::from("s1")].query.as_str(), "a");

        // Double-tapping Cmd+F on an unsearched split (s2) cleans up the transient empty box
        snap.focused_split = SplitId::from("s2");
        snap.splits[0].focused = false;
        snap.splits[1].focused = true;
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::SUPER),
            Some(&snap),
        );
        assert!(ctrl.split_searches.contains_key(&SplitId::from("s2")));
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::SUPER),
            Some(&snap),
        );
        assert!(!ctrl.split_searches.contains_key(&SplitId::from("s2")));
        assert!(matches!(
            ctrl.overlay,
            OverlayState::VisibleScreenSearch { .. }
        ));
    }

    #[test]
    fn hover_focus_setting_and_scrolled_up_on_screen_search() {
        let mut snap = snap_with_tab();
        snap.splits[0].rect = Rect::new(0, 1, 40, 23);
        snap.splits.push(SplitLayoutInfo {
            id: SplitId::from("s2"),
            rect: Rect::new(41, 1, 39, 23),
            focused: false,
            cwd: "/tmp".into(),
            process_name: "zsh".into(),
            ssh: None,
            pending_reconnect_cmd: None,
            mouse_mode: MouseMode::None,
            pane_title: None,
        });
        let hits = HitRegions::default();
        let grids = HashMap::new();
        let mut ctrl = InputController::default();

        // Hover over s2 focuses s2 once; repeat move in s2 is deduplicated
        let mv1 = ctrl.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Moved,
                column: 50,
                row: 5,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &hits,
            &grids,
        );
        assert!(matches!(
            mv1,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusSplit(ref sid)))
                if sid == &SplitId::from("s2")
        ));
        let mv2 = ctrl.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Moved,
                column: 55,
                row: 6,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &hits,
            &grids,
        );
        assert!(matches!(mv2, InputOutcome::None));

        // Disabling focus_follows_mouse prevents hover focus changes
        let cfg = Config {
            focus_follows_mouse: false,
            ..Config::default()
        };
        ctrl.apply_config(&cfg);
        let mv_off = ctrl.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Moved,
                column: 60,
                row: 6,
                modifiers: KeyModifiers::NONE,
            },
            Some(&snap),
            &hits,
            &grids,
        );
        assert!(matches!(mv_off, InputOutcome::None));

        // Settings row 14 toggles focus_follows_mouse
        let toggled = ctrl.apply_settings_step(14, 1);
        assert!(ctrl.config.focus_follows_mouse);
        assert!(matches!(
            toggled,
            InputOutcome::Send(ClientMsg::Action(CommandAction::UpdateConfig(ref c)))
                if c.focus_follows_mouse
        ));

        // Cmd+F Cmd+F while already scrolled up in Scrollback mode opens VisibleScreenSearch
        // without exiting scrollback, and Esc restores Scrollback mode!
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        ctrl.handle_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(ctrl.overlay, OverlayState::Scrollback(_)));
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::SUPER),
            Some(&snap),
        );
        assert!(matches!(
            ctrl.overlay,
            OverlayState::Scrollback(ref sb) if sb.search_input_active
        ));
        let vis_open = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::SUPER),
            Some(&snap),
        );
        assert!(matches!(vis_open, InputOutcome::Redraw));
        assert!(matches!(
            ctrl.overlay,
            OverlayState::VisibleScreenSearch {
                return_to_scrollback: Some(_),
                ..
            }
        ));
        let esc_back = ctrl.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(esc_back, InputOutcome::Redraw));
        assert!(matches!(ctrl.overlay, OverlayState::Scrollback(_)));
    }

    #[test]
    fn setup_keys_confirm_handles_apply_skip_later_and_unknown_keys() {
        use crate::setup_keys::TerminalKind;
        use std::path::PathBuf;

        let make_overlay = || OverlayState::SetupKeysConfirm {
            terminal: TerminalKind::Alacritty,
            config_path: PathBuf::from("/tmp/alacritty.toml"),
            missing: vec!["Shift+Enter"],
            file_exists: true,
        };

        let mut ctrl = InputController::default();

        // 'y' applies
        ctrl.set_overlay(make_overlay());
        let out_y = ctrl.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), None);
        assert!(matches!(
            out_y,
            InputOutcome::ApplySetupKeys {
                terminal: TerminalKind::Alacritty,
                ref config_path,
            } if config_path == &PathBuf::from("/tmp/alacritty.toml")
        ));
        assert!(!ctrl.overlay.is_open());

        // Enter applies
        ctrl.set_overlay(make_overlay());
        let out_enter = ctrl.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), None);
        assert!(matches!(
            out_enter,
            InputOutcome::ApplySetupKeys {
                terminal: TerminalKind::Alacritty,
                ..
            }
        ));
        assert!(!ctrl.overlay.is_open());

        // 's' skips current version
        ctrl.set_overlay(make_overlay());
        let out_s = ctrl.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE), None);
        assert!(matches!(
            out_s,
            InputOutcome::SkipSetupKeysVersion {
                terminal: TerminalKind::Alacritty,
            }
        ));
        assert!(!ctrl.overlay.is_open());

        // 'n' dismisses for this session
        ctrl.set_overlay(make_overlay());
        let out_n = ctrl.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), None);
        assert!(matches!(out_n, InputOutcome::Redraw));
        assert!(!ctrl.overlay.is_open());

        // Esc dismisses for this session
        ctrl.set_overlay(make_overlay());
        let out_esc = ctrl.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), None);
        assert!(matches!(out_esc, InputOutcome::Redraw));
        assert!(!ctrl.overlay.is_open());

        // Unrelated key keeps modal open
        ctrl.set_overlay(make_overlay());
        let out_other =
            ctrl.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE), None);
        assert!(matches!(out_other, InputOutcome::None));
        assert!(matches!(ctrl.overlay, OverlayState::SetupKeysConfirm { .. }));
    }

    #[test]
    fn meta_bs_and_os_mods_fallback_work_for_pty_and_ui_inputs() {
        // encode_key_event treats META like SUPER and Char('\x08') like Backspace
        assert_eq!(
            encode_key_event(KeyEvent::new(KeyCode::Backspace, KeyModifiers::META)),
            Some(vec![0x15])
        );
        assert_eq!(
            encode_key_event(KeyEvent::new(KeyCode::Delete, KeyModifiers::META)),
            Some(vec![0x0b])
        );
        assert_eq!(
            encode_key_event(KeyEvent::new(KeyCode::Left, KeyModifiers::META)),
            Some(vec![0x01])
        );
        assert_eq!(
            encode_key_event(KeyEvent::new(KeyCode::Right, KeyModifiers::META)),
            Some(vec![0x05])
        );
        assert_eq!(
            encode_key_event(KeyEvent::new(KeyCode::Char('\x08'), KeyModifiers::NONE)),
            Some(vec![0x7f])
        );
        assert_eq!(
            encode_key_event(KeyEvent::new(KeyCode::Char('\x08'), KeyModifiers::ALT)),
            Some(vec![0x1b, 0x7f])
        );
        assert_eq!(
            encode_key_event(KeyEvent::new(KeyCode::Char('\x08'), KeyModifiers::SUPER)),
            Some(vec![0x15])
        );
        assert_eq!(
            encode_key_event(KeyEvent::new(KeyCode::Char('\x08'), KeyModifiers::CONTROL)),
            Some(vec![0x08])
        );

        // augment_editing_key_with_os_mods guardrails
        let with_shift = augment_editing_key_with_os_mods(
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
            Some(KeyModifiers::ALT | KeyModifiers::SHIFT),
        );
        assert_eq!(with_shift.modifiers, KeyModifiers::NONE);

        let with_ctrl = augment_editing_key_with_os_mods(
            KeyEvent::new(KeyCode::Left, KeyModifiers::NONE),
            Some(KeyModifiers::SUPER | KeyModifiers::CONTROL),
        );
        assert_eq!(with_ctrl.modifiers, KeyModifiers::NONE);

        let already_mod = augment_editing_key_with_os_mods(
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::CONTROL),
            Some(KeyModifiers::SUPER),
        );
        assert_eq!(already_mod.modifiers, KeyModifiers::CONTROL);

        let non_editing = augment_editing_key_with_os_mods(
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
            Some(KeyModifiers::ALT),
        );
        assert_eq!(non_editing.modifiers, KeyModifiers::NONE);

        // PTY forwarding via handle_key_at_with_os_mods
        let mut ctrl = InputController::default();
        let snap = sample_snapshot();
        let now = Instant::now();
        let pty_cases = [
            (KeyCode::Backspace, KeyModifiers::ALT, vec![0x1b, 0x7f]),
            (KeyCode::Backspace, KeyModifiers::SUPER, vec![0x15]),
            (KeyCode::Delete, KeyModifiers::ALT, b"\x1bd".to_vec()),
            (KeyCode::Delete, KeyModifiers::SUPER, vec![0x0b]),
            (KeyCode::Left, KeyModifiers::ALT, b"\x1bb".to_vec()),
            (KeyCode::Right, KeyModifiers::ALT, b"\x1bf".to_vec()),
            (KeyCode::Left, KeyModifiers::SUPER, vec![0x01]),
            (KeyCode::Right, KeyModifiers::SUPER, vec![0x05]),
        ];
        for (code, os_mod, expected) in pty_cases {
            let out = ctrl.handle_key_at_with_os_mods(
                KeyEvent::new(code, KeyModifiers::NONE),
                Some(&snap),
                now,
                Some(os_mod),
            );
            assert!(
                matches!(out, InputOutcome::Send(ClientMsg::InputBytes { ref bytes, .. }) if bytes == &expected),
                "expected {expected:?} for ({code:?}, os_mod={os_mod:?}), got {out:?}"
            );
        }

        // UI TextPrompt via handle_key_at_with_os_mods
        ctrl.set_overlay(OverlayState::TextPrompt {
            kind: PromptKind::RenameTab(TabId::from("t1")),
            input: TextInput::new("one two three"),
        });
        ctrl.handle_key_at_with_os_mods(
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
            Some(&snap),
            now,
            Some(KeyModifiers::ALT),
        );
        match ctrl.overlay {
            OverlayState::TextPrompt { ref input, .. } => assert_eq!(input.text, "one two "),
            ref other => panic!("expected TextPrompt, got {other:?}"),
        }
        ctrl.handle_key_at_with_os_mods(
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
            Some(&snap),
            now,
            Some(KeyModifiers::SUPER),
        );
        match ctrl.overlay {
            OverlayState::TextPrompt { ref input, .. } => assert_eq!(input.text, ""),
            ref other => panic!("expected TextPrompt, got {other:?}"),
        }

        // Per-split search via handle_key_at_with_os_mods
        ctrl.set_overlay(OverlayState::None);
        ctrl.split_searches.insert(
            snap.focused_split.clone(),
            SplitSearchState {
                query: TextInput::new("foo bar"),
                mode: SearchMode::Plain,
                matches: Vec::new(),
                selected: 0,
                error: None,
            },
        );
        ctrl.handle_key_at_with_os_mods(
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
            Some(&snap),
            now,
            Some(KeyModifiers::ALT),
        );
        assert_eq!(
            ctrl.split_searches.get(&snap.focused_split).unwrap().query.text,
            "foo "
        );
    }
}
