use crate::overlays::{
    filter_archived_tabs, filter_favorites, filter_palette_entries, filter_quick_items,
    filter_ssh_hosts, OverlayState, OverlayTrigger, PaletteAction, PromptKind, QuickItem,
    QuickItemKind, SETTINGS_ROW_COUNT,
};
use crate::renderer::{HitRegions, SelectionOverlay, SplitGrid, TabDragOverlay};
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, ModifierKeyCode, MouseButton, MouseEvent,
    MouseEventKind,
};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use termul_core::{
    Axis, BorderSegment, Config, Direction, NerdFontsMode, Rect, SplitId, TabBarPosition, TabId,
    Theme, WindowId,
};
use termul_proto::{ClientMsg, CommandAction, MouseMode, UiSnapshot, FLAG_WIDE_CHAR_SPACER};

const MULTI_CLICK_WINDOW: Duration = Duration::from_millis(450);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionMode {
    Char,
    Word,
    Line,
}

#[derive(Debug, Clone)]
pub struct TextSelection {
    pub split_id: SplitId,
    pub rect: Rect,
    pub mode: SelectionMode,
    pub anchor_start: (u16, u16),
    pub anchor_end: (u16, u16),
    pub start: (u16, u16),
    pub end: (u16, u16),
    pub active_drag: bool,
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
    Detach,
    Shutdown,
    Redraw,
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
        if self.modifiers != ev.modifiers {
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
            KeyCode::Char(c.to_ascii_lowercase())
        }
    };
    Some(KeyCombo::new(modifiers, code))
}

fn resolve_optional_combo(spec: &str, default: KeyCombo) -> Option<KeyCombo> {
    if spec.trim().is_empty() {
        None
    } else {
        Some(parse_key_combo(spec).unwrap_or(default))
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedKeys {
    pub prefix: KeyCombo,
    pub quick_switcher: KeyCombo,
    pub command_palette: KeyCombo,
    pub search: KeyCombo,
    pub prev_tab: Option<KeyCombo>,
    pub next_tab: Option<KeyCombo>,
    pub prev_window: Option<KeyCombo>,
    pub next_window: Option<KeyCombo>,
    pub last_window: Option<KeyCombo>,
    pub settings: Option<KeyCombo>,
}

impl Default for ResolvedKeys {
    fn default() -> Self {
        Self::from_config(&Config::default())
    }
}

impl ResolvedKeys {
    pub fn from_config(config: &Config) -> Self {
        Self {
            prefix: parse_key_combo(&config.keys.prefix)
                .unwrap_or_else(|| KeyCombo::new(KeyModifiers::CONTROL, KeyCode::Char(' '))),
            quick_switcher: parse_key_combo(&config.keys.quick_switcher)
                .unwrap_or_else(|| KeyCombo::new(KeyModifiers::SUPER, KeyCode::Char('p'))),
            command_palette: parse_key_combo(&config.keys.command_palette).unwrap_or_else(|| {
                KeyCombo::new(KeyModifiers::SUPER | KeyModifiers::SHIFT, KeyCode::Char('p'))
            }),
            search: parse_key_combo(&config.keys.search)
                .unwrap_or_else(|| KeyCombo::new(KeyModifiers::SUPER, KeyCode::Char('f'))),
            prev_tab: resolve_optional_combo(
                &config.keys.prev_tab,
                KeyCombo::new(KeyModifiers::SHIFT, KeyCode::Left),
            ),
            next_tab: resolve_optional_combo(
                &config.keys.next_tab,
                KeyCombo::new(KeyModifiers::SHIFT, KeyCode::Right),
            ),
            prev_window: resolve_optional_combo(
                &config.keys.prev_window,
                KeyCombo::new(KeyModifiers::CONTROL | KeyModifiers::SHIFT, KeyCode::Left),
            ),
            next_window: resolve_optional_combo(
                &config.keys.next_window,
                KeyCombo::new(KeyModifiers::CONTROL | KeyModifiers::SHIFT, KeyCode::Right),
            ),
            last_window: resolve_optional_combo(
                &config.keys.last_window,
                KeyCombo::new(KeyModifiers::ALT, KeyCode::Tab),
            ),
            settings: resolve_optional_combo(
                &config.keys.settings,
                KeyCombo::new(KeyModifiers::SUPER, KeyCode::Char(',')),
            ),
        }
    }
}

pub struct InputController {
    pub prefix_active: bool,
    pub overlay: OverlayState,
    pub mouse: MouseDragState,
    pub keys: ResolvedKeys,
    pub config: Config,
}

impl Default for InputController {
    fn default() -> Self {
        let config = Config::default();
        let keys = ResolvedKeys::from_config(&config);
        Self {
            prefix_active: false,
            overlay: OverlayState::None,
            mouse: MouseDragState::default(),
            keys,
            config,
        }
    }
}

impl InputController {
    pub fn apply_config(&mut self, config: &Config) {
        self.config = config.clone();
        self.keys = ResolvedKeys::from_config(config);
    }

    fn set_overlay(&mut self, overlay: OverlayState) {
        if overlay.is_open() {
            self.mouse.clear();
        }
        self.overlay = overlay;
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
                    input.push_str(&clean);
                    return InputOutcome::Redraw;
                }
                OverlayState::QuickSwitcher { query, selected, .. }
                | OverlayState::SshPicker { query, selected }
                | OverlayState::FavoriteManager { query, selected }
                | OverlayState::CommandPalette { query, selected }
                | OverlayState::ArchiveDrawer { query, selected }
                | OverlayState::WindowSwitcher { query, selected } => {
                    query.push_str(&clean);
                    *selected = 0;
                    return InputOutcome::Redraw;
                }
                OverlayState::ScrollbackSearch {
                    split_id,
                    query,
                    selected,
                    ..
                } => {
                    query.push_str(&clean);
                    *selected = 0;
                    return InputOutcome::Send(ClientMsg::SearchScrollback {
                        split_id: split_id.clone(),
                        query: query.clone(),
                    });
                }
                OverlayState::None
                | OverlayState::Settings { .. }
                | OverlayState::PinnedCloseConfirm
                | OverlayState::DeleteWindowConfirm { .. } => {
                    return InputOutcome::None;
                }
            }
        }
        if let Some(s) = snap {
            if !s.focused_split.as_str().is_empty() {
                self.mouse.selecting = None;
                return InputOutcome::Send(ClientMsg::Paste {
                    split_id: s.focused_split.clone(),
                    text,
                });
            }
        }
        InputOutcome::None
    }

    pub fn handle_key(&mut self, key: KeyEvent, snap: Option<&UiSnapshot>) -> InputOutcome {
        if key.kind == KeyEventKind::Release {
            if is_super_modifier(key.code)
                && matches!(
                    self.overlay,
                    OverlayState::QuickSwitcher {
                        cmd_hold_cycling: true,
                        ..
                    }
                )
            {
                if let OverlayState::QuickSwitcher {
                    query,
                    selected,
                    cmd_hold_cycling: true,
                } = std::mem::replace(&mut self.overlay, OverlayState::None)
                {
                    if let Some(s) = snap {
                        let items = filter_quick_items(s, &query);
                        if !items.is_empty() {
                            let idx = selected.min(items.len() - 1);
                            return activate_quick_item(&items[idx]);
                        }
                    }
                    return InputOutcome::Redraw;
                }
            }
            return InputOutcome::None;
        }
        if matches!(key.code, KeyCode::Modifier(_)) {
            return InputOutcome::None;
        }
        self.mouse.selecting = None;

        // 1. If an overlay is open, route keys to it.
        if self.overlay.is_open() {
            return self.handle_overlay_key(key, snap);
        }

        // 2. Direct configured shortcuts (CSI u / Super / custom combos).
        if self.keys.settings.as_ref().is_some_and(|k| k.matches(&key)) {
            self.prefix_active = false;
            self.set_overlay(OverlayState::Settings { selected: 0 });
            return InputOutcome::Redraw;
        }
        if self.keys.command_palette.matches(&key) {
            self.prefix_active = false;
            self.set_overlay(OverlayState::CommandPalette {
                query: String::new(),
                selected: 0,
            });
            return InputOutcome::Redraw;
        }
        if self.keys.quick_switcher.matches(&key) {
            self.prefix_active = false;
            self.set_overlay(OverlayState::QuickSwitcher {
                query: String::new(),
                selected: 0,
                cmd_hold_cycling: false,
            });
            return InputOutcome::Redraw;
        }
        if self.keys.search.matches(&key) {
            self.prefix_active = false;
            if let Some(sid) = snap
                .filter(|s| !s.tabs.is_empty() && !s.focused_split.as_str().is_empty())
                .map(|s| s.focused_split.clone())
            {
                self.set_overlay(OverlayState::ScrollbackSearch {
                    split_id: sid,
                    query: String::new(),
                    matches: Vec::new(),
                    selected: 0,
                });
                return InputOutcome::Redraw;
            }
        }
        if self.keys.prev_window.as_ref().is_some_and(|k| k.matches(&key)) {
            self.prefix_active = false;
            return focus_relative_window(snap, -1);
        }
        if self.keys.next_window.as_ref().is_some_and(|k| k.matches(&key)) {
            self.prefix_active = false;
            return focus_relative_window(snap, 1);
        }
        if self.keys.prev_tab.as_ref().is_some_and(|k| k.matches(&key)) {
            self.prefix_active = false;
            return focus_relative_tab(snap, -1);
        }
        if self.keys.next_tab.as_ref().is_some_and(|k| k.matches(&key)) {
            self.prefix_active = false;
            return focus_relative_tab(snap, 1);
        }
        if self.keys.last_window.as_ref().is_some_and(|k| k.matches(&key)) {
            self.prefix_active = false;
            return InputOutcome::Send(ClientMsg::Action(CommandAction::SwitchLastWindow));
        }

        // 3. Universal prefix chord (default Ctrl+Space) — checked before hardcoded Cmd+T
        // so custom `prefix = "cmd+t"` is never shadowed.
        if self.keys.prefix.matches(&key) {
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
            return self.handle_prefix_chord(key, snap);
        }

        // Default Cmd+T new tab shortcut (after configured keys & prefix).
        if key.modifiers == KeyModifiers::SUPER && matches!(key.code, KeyCode::Char('t' | 'T')) {
            return InputOutcome::Send(ClientMsg::Action(CommandAction::NewTab {
                title: None,
                cmd: None,
            }));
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

    fn handle_prefix_chord(&mut self, key: KeyEvent, snap: Option<&UiSnapshot>) -> InputOutcome {
        match key.code {
            KeyCode::Tab => InputOutcome::Send(ClientMsg::Action(CommandAction::FocusLastTab)),
            KeyCode::Char('p') => {
                self.set_overlay(OverlayState::QuickSwitcher {
                    query: String::new(),
                    selected: 0,
                    cmd_hold_cycling: false,
                });
                InputOutcome::Redraw
            }
            KeyCode::Char(':') | KeyCode::Char(' ') => {
                self.set_overlay(OverlayState::CommandPalette {
                    query: String::new(),
                    selected: 0,
                });
                InputOutcome::Redraw
            }
            KeyCode::Char('/') => {
                if let Some(sid) = snap
                    .filter(|s| !s.tabs.is_empty() && !s.focused_split.as_str().is_empty())
                    .map(|s| s.focused_split.clone())
                {
                    self.set_overlay(OverlayState::ScrollbackSearch {
                        split_id: sid,
                        query: String::new(),
                        matches: Vec::new(),
                        selected: 0,
                    });
                }
                InputOutcome::Redraw
            }
            KeyCode::Char('c') => InputOutcome::Send(ClientMsg::Action(CommandAction::NewTab {
                title: None,
                cmd: None,
            })),
            KeyCode::Char('x') => self.trigger_close_with_guard(snap),
            KeyCode::Char('\\') | KeyCode::Char('v') => {
                InputOutcome::Send(ClientMsg::Action(CommandAction::Split(Axis::Horizontal)))
            }
            KeyCode::Char('-') | KeyCode::Char('s') => {
                InputOutcome::Send(ClientMsg::Action(CommandAction::Split(Axis::Vertical)))
            }
            KeyCode::Char('h') | KeyCode::Left => InputOutcome::Send(ClientMsg::Action(
                CommandAction::FocusDirection(Direction::Left),
            )),
            KeyCode::Char('j') | KeyCode::Down => InputOutcome::Send(ClientMsg::Action(
                CommandAction::FocusDirection(Direction::Down),
            )),
            KeyCode::Char('k') | KeyCode::Up => InputOutcome::Send(ClientMsg::Action(
                CommandAction::FocusDirection(Direction::Up),
            )),
            KeyCode::Char('l') | KeyCode::Right => InputOutcome::Send(ClientMsg::Action(
                CommandAction::FocusDirection(Direction::Right),
            )),
            KeyCode::Char('H') => InputOutcome::Send(ClientMsg::Action(
                CommandAction::ResizeSplit {
                    dir: Direction::Left,
                    delta: 0.05,
                },
            )),
            KeyCode::Char('J') => InputOutcome::Send(ClientMsg::Action(
                CommandAction::ResizeSplit {
                    dir: Direction::Down,
                    delta: 0.05,
                },
            )),
            KeyCode::Char('K') => InputOutcome::Send(ClientMsg::Action(
                CommandAction::ResizeSplit {
                    dir: Direction::Up,
                    delta: 0.05,
                },
            )),
            KeyCode::Char('L') => InputOutcome::Send(ClientMsg::Action(
                CommandAction::ResizeSplit {
                    dir: Direction::Right,
                    delta: 0.05,
                },
            )),
            KeyCode::Char('z') => InputOutcome::Send(ClientMsg::Action(CommandAction::ToggleZoom)),
            KeyCode::Char('i') => {
                InputOutcome::Send(ClientMsg::Action(CommandAction::TogglePin(None)))
            }
            KeyCode::Char('*') => {
                if let Some(s) = snap.filter(|s| !s.tabs.is_empty() && !s.active_tab.as_str().is_empty()) {
                    self.set_overlay(OverlayState::TextPrompt {
                        kind: PromptKind::SaveFavorite(s.active_tab.clone()),
                        input: String::new(),
                    });
                }
                InputOutcome::Redraw
            }
            KeyCode::Char('a') => {
                InputOutcome::Send(ClientMsg::Action(CommandAction::ArchiveTab(None)))
            }
            KeyCode::Char('A') => {
                self.set_overlay(OverlayState::ArchiveDrawer {
                    query: String::new(),
                    selected: 0,
                });
                InputOutcome::Redraw
            }
            KeyCode::Char('w') => {
                self.set_overlay(OverlayState::WindowSwitcher {
                    query: String::new(),
                    selected: 0,
                });
                InputOutcome::Redraw
            }
            KeyCode::Char('W') => {
                self.set_overlay(OverlayState::TextPrompt {
                    kind: PromptKind::CreateWindow,
                    input: String::new(),
                });
                InputOutcome::Redraw
            }
            KeyCode::Char('R') => {
                if let Some(win) = snap.and_then(|s| s.windows.iter().find(|w| w.is_current)) {
                    self.set_overlay(OverlayState::TextPrompt {
                        kind: PromptKind::RenameWindow {
                            id: win.id.clone(),
                            current_name: win.name.clone(),
                        },
                        input: win.name.clone(),
                    });
                }
                InputOutcome::Redraw
            }
            KeyCode::Char('X') => self.trigger_delete_current_window(snap),
            KeyCode::Char(')') => focus_relative_window(snap, 1),
            KeyCode::Char('(') => focus_relative_window(snap, -1),
            KeyCode::Char('r') => {
                if let Some(s) = snap.filter(|s| !s.tabs.is_empty() && !s.active_tab.as_str().is_empty()) {
                    self.set_overlay(OverlayState::TextPrompt {
                        kind: PromptKind::RenameTab(s.active_tab.clone()),
                        input: String::new(),
                    });
                }
                InputOutcome::Redraw
            }
            KeyCode::Char(c @ '1'..='9') => {
                let idx = (c as usize) - ('1' as usize);
                if let Some(tab) = snap.and_then(|s| s.tabs.get(idx)) {
                    return InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(
                        tab.id.clone(),
                    )));
                }
                InputOutcome::Redraw
            }
            KeyCode::Char('0') => {
                if let Some(tab) = snap.and_then(|s| s.tabs.last()) {
                    return InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(
                        tab.id.clone(),
                    )));
                }
                InputOutcome::Redraw
            }
            KeyCode::Char(']') => focus_relative_tab(snap, 1),
            KeyCode::Char('[') => focus_relative_tab(snap, -1),
            KeyCode::Char('d') => InputOutcome::Detach,
            _ => InputOutcome::Redraw,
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
                let modes = [NerdFontsMode::Auto, NerdFontsMode::True, NerdFontsMode::False];
                let cur = modes
                    .iter()
                    .position(|m| *m == next.nerd_fonts)
                    .unwrap_or(0) as isize;
                let next_idx = (cur + delta).rem_euclid(modes.len() as isize) as usize;
                next.nerd_fonts = modes[next_idx];
            }
            4 => {
                next.dim_inactive_splits = !next.dim_inactive_splits;
            }
            5 => {
                next.archive.enabled = !next.archive.enabled;
            }
            6 => {
                next.persistence.restore_on_reboot = !next.persistence.restore_on_reboot;
            }
            7 => {
                next.ssh.enabled = !next.ssh.enabled;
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

    fn handle_overlay_key(&mut self, key: KeyEvent, snap: Option<&UiSnapshot>) -> InputOutcome {
        let is_plain_text_mod =
            !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);

        if key.code == KeyCode::Esc
            || (key.modifiers == KeyModifiers::CONTROL
                && matches!(key.code, KeyCode::Char('c' | 'C')))
        {
            self.overlay = OverlayState::None;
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
            OverlayState::TextPrompt { kind, mut input } => match key.code {
                KeyCode::Enter => {
                    let trimmed = input.trim();
                    match kind {
                        PromptKind::RenameTab(tid) => {
                            InputOutcome::Send(ClientMsg::Action(CommandAction::RenameTab {
                                tab_id: tid,
                                title: Some(input),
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
                KeyCode::Backspace => {
                    input.pop();
                    self.overlay = OverlayState::TextPrompt { kind, input };
                    InputOutcome::Redraw
                }
                KeyCode::Char(c) if is_plain_text_mod => {
                    input.push(c);
                    self.overlay = OverlayState::TextPrompt { kind, input };
                    InputOutcome::Redraw
                }
                _ => {
                    self.overlay = OverlayState::TextPrompt { kind, input };
                    InputOutcome::None
                }
            },
            OverlayState::QuickSwitcher {
                mut query,
                mut selected,
                mut cmd_hold_cycling,
            } => {
                let Some(s) = snap else {
                    return InputOutcome::Redraw;
                };
                let items = filter_quick_items(s, &query);
                selected = selected.min(items.len().saturating_sub(1));
                let step_forward = self.keys.quick_switcher.matches(&key);
                let step_backward = (key.modifiers == (KeyModifiers::SUPER | KeyModifiers::SHIFT)
                    && matches!(key.code, KeyCode::Char('p' | 'P')))
                    || (cmd_hold_cycling
                        && key.modifiers == KeyModifiers::SHIFT
                        && matches!(key.code, KeyCode::Char('p' | 'P')));

                if step_forward {
                    cmd_hold_cycling = true;
                    if !items.is_empty() {
                        selected = (selected + 1) % items.len();
                    }
                    self.overlay = OverlayState::QuickSwitcher {
                        query,
                        selected,
                        cmd_hold_cycling,
                    };
                    return InputOutcome::Redraw;
                }
                if step_backward {
                    cmd_hold_cycling = true;
                    if !items.is_empty() {
                        selected = if selected == 0 {
                            items.len() - 1
                        } else {
                            selected - 1
                        };
                    }
                    self.overlay = OverlayState::QuickSwitcher {
                        query,
                        selected,
                        cmd_hold_cycling,
                    };
                    return InputOutcome::Redraw;
                }

                match key.code {
                    KeyCode::Down => {
                        if !items.is_empty() {
                            selected = (selected + 1).min(items.len() - 1);
                        }
                        self.overlay = OverlayState::QuickSwitcher {
                            query,
                            selected,
                            cmd_hold_cycling,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::Up => {
                        selected = selected.saturating_sub(1);
                        self.overlay = OverlayState::QuickSwitcher {
                            query,
                            selected,
                            cmd_hold_cycling,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::Enter => {
                        if let Some(item) = items.get(selected) {
                            activate_quick_item(item)
                        } else {
                            InputOutcome::Redraw
                        }
                    }
                    KeyCode::Backspace => {
                        query.pop();
                        self.overlay = OverlayState::QuickSwitcher {
                            query,
                            selected: 0,
                            cmd_hold_cycling: false,
                        };
                        InputOutcome::Redraw
                    }
                    KeyCode::Char(c) if is_plain_text_mod => {
                        query.push(typed_char(c, key.modifiers));
                        self.overlay = OverlayState::QuickSwitcher {
                            query,
                            selected: 0,
                            cmd_hold_cycling: false,
                        };
                        InputOutcome::Redraw
                    }
                    _ => {
                        self.overlay = OverlayState::QuickSwitcher {
                            query,
                            selected,
                            cmd_hold_cycling,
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
                let hosts = filter_ssh_hosts(s, &query);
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
                    KeyCode::Backspace => {
                        query.pop();
                        self.overlay = OverlayState::SshPicker { query, selected: 0 };
                        InputOutcome::Redraw
                    }
                    KeyCode::Char(c) if is_plain_text_mod => {
                        query.push(typed_char(c, key.modifiers));
                        self.overlay = OverlayState::SshPicker { query, selected: 0 };
                        InputOutcome::Redraw
                    }
                    _ => {
                        self.overlay = OverlayState::SshPicker { query, selected };
                        InputOutcome::None
                    }
                }
            }
            OverlayState::FavoriteManager {
                mut query,
                mut selected,
            } => {
                let Some(s) = snap else {
                    return InputOutcome::Redraw;
                };
                let favs = filter_favorites(s, &query);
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
                                input: query,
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
                                input: name,
                            });
                        } else {
                            self.overlay = OverlayState::FavoriteManager { query, selected };
                        }
                        InputOutcome::Redraw
                    }
                    KeyCode::Delete | KeyCode::Char('d' | 'D')
                        if key.code == KeyCode::Delete || key.modifiers == KeyModifiers::CONTROL =>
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
                    KeyCode::Backspace => {
                        query.pop();
                        self.overlay = OverlayState::FavoriteManager { query, selected: 0 };
                        InputOutcome::Redraw
                    }
                    KeyCode::Char(c) if is_plain_text_mod => {
                        query.push(typed_char(c, key.modifiers));
                        self.overlay = OverlayState::FavoriteManager { query, selected: 0 };
                        InputOutcome::Redraw
                    }
                    _ => {
                        self.overlay = OverlayState::FavoriteManager { query, selected };
                        InputOutcome::None
                    }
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
                let entries = filter_palette_entries(&query);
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
                    KeyCode::Backspace => {
                        query.pop();
                        self.overlay = OverlayState::CommandPalette { query, selected: 0 };
                        InputOutcome::Redraw
                    }
                    KeyCode::Char(c) if is_plain_text_mod => {
                        query.push(c);
                        self.overlay = OverlayState::CommandPalette { query, selected: 0 };
                        InputOutcome::Redraw
                    }
                    _ => {
                        self.overlay = OverlayState::CommandPalette { query, selected };
                        InputOutcome::None
                    }
                }
            }
            OverlayState::ArchiveDrawer {
                mut query,
                mut selected,
            } => {
                let Some(s) = snap else {
                    return InputOutcome::Redraw;
                };
                let items = filter_archived_tabs(s, &query);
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
                    KeyCode::Delete => {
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
                    KeyCode::Backspace => {
                        query.pop();
                        self.overlay = OverlayState::ArchiveDrawer { query, selected: 0 };
                        InputOutcome::Redraw
                    }
                    KeyCode::Char(c) if is_plain_text_mod => {
                        query.push(c);
                        self.overlay = OverlayState::ArchiveDrawer { query, selected: 0 };
                        InputOutcome::Redraw
                    }
                    _ => {
                        self.overlay = OverlayState::ArchiveDrawer { query, selected };
                        InputOutcome::None
                    }
                }
            }
            OverlayState::WindowSwitcher {
                mut query,
                mut selected,
            } => {
                let Some(s) = snap else {
                    return InputOutcome::Redraw;
                };
                let filtered: Vec<_> = s
                    .windows
                    .iter()
                    .filter(|w| {
                        query.is_empty()
                            || w.name.to_lowercase().contains(&query.to_lowercase())
                    })
                    .collect();
                selected = selected.min(filtered.len().saturating_sub(1));
                match key.code {
                    KeyCode::Down => {
                        if !filtered.is_empty() {
                            selected = (selected + 1).min(filtered.len() - 1);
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
                        let name = if !query.trim().is_empty()
                            && filtered.iter().all(|w| w.name != query.trim())
                        {
                            query.trim().to_string()
                        } else if let Some(w) = filtered.get(selected) {
                            w.name.clone()
                        } else {
                            return InputOutcome::Redraw;
                        };
                        InputOutcome::Send(ClientMsg::Action(CommandAction::SwitchOrCreateWindow(
                            name,
                        )))
                    }
                    KeyCode::Char('n' | 'N') if key.modifiers == KeyModifiers::CONTROL => {
                        self.set_overlay(OverlayState::TextPrompt {
                            kind: PromptKind::CreateWindow,
                            input: query,
                        });
                        InputOutcome::Redraw
                    }
                    KeyCode::Char('r' | 'R') if key.modifiers == KeyModifiers::CONTROL => {
                        if let Some(w) = filtered.get(selected) {
                            let wid = w.id.clone();
                            let wname = w.name.clone();
                            self.set_overlay(OverlayState::TextPrompt {
                                kind: PromptKind::RenameWindow {
                                    id: wid,
                                    current_name: wname.clone(),
                                },
                                input: wname,
                            });
                        } else {
                            self.overlay = OverlayState::WindowSwitcher { query, selected };
                        }
                        InputOutcome::Redraw
                    }
                    KeyCode::Delete | KeyCode::Char('d' | 'D')
                        if key.code == KeyCode::Delete || key.modifiers == KeyModifiers::CONTROL =>
                    {
                        if let Some(w) = filtered.get(selected) {
                            let wid = w.id.clone();
                            let wname = w.name.clone();
                            self.trigger_delete_window(wid, wname, s)
                        } else {
                            self.overlay = OverlayState::WindowSwitcher { query, selected };
                            InputOutcome::Redraw
                        }
                    }
                    KeyCode::Backspace => {
                        query.pop();
                        self.overlay = OverlayState::WindowSwitcher { query, selected: 0 };
                        InputOutcome::Redraw
                    }
                    KeyCode::Char(c) if is_plain_text_mod => {
                        query.push(c);
                        self.overlay = OverlayState::WindowSwitcher { query, selected: 0 };
                        InputOutcome::Redraw
                    }
                    _ => {
                        self.overlay = OverlayState::WindowSwitcher { query, selected };
                        InputOutcome::None
                    }
                }
            }
            OverlayState::ScrollbackSearch {
                split_id,
                mut query,
                matches,
                mut selected,
            } => match key.code {
                KeyCode::Enter => {
                    if !matches.is_empty() {
                        selected = selected.min(matches.len() - 1);
                        if key.modifiers.contains(KeyModifiers::SHIFT) {
                            selected = if selected == 0 {
                                matches.len() - 1
                            } else {
                                selected - 1
                            };
                        } else {
                            selected = (selected + 1) % matches.len();
                        }
                        let line_offset = matches[selected].line_offset;
                        let sid = split_id.clone();
                        self.overlay = OverlayState::ScrollbackSearch {
                            split_id,
                            query,
                            matches,
                            selected,
                        };
                        return InputOutcome::Send(ClientMsg::Action(CommandAction::ScrollToLine {
                            split_id: sid,
                            line_offset,
                        }));
                    }
                    self.overlay = OverlayState::ScrollbackSearch {
                        split_id,
                        query,
                        matches,
                        selected,
                    };
                    InputOutcome::Redraw
                }
                KeyCode::Up => {
                    if !matches.is_empty() {
                        selected = selected.min(matches.len() - 1);
                        selected = if selected == 0 {
                            matches.len() - 1
                        } else {
                            selected - 1
                        };
                        let line_offset = matches[selected].line_offset;
                        let sid = split_id.clone();
                        self.overlay = OverlayState::ScrollbackSearch {
                            split_id,
                            query,
                            matches,
                            selected,
                        };
                        return InputOutcome::Send(ClientMsg::Action(CommandAction::ScrollToLine {
                            split_id: sid,
                            line_offset,
                        }));
                    }
                    self.overlay = OverlayState::ScrollbackSearch {
                        split_id,
                        query,
                        matches,
                        selected,
                    };
                    InputOutcome::Redraw
                }
                KeyCode::Down => {
                    if !matches.is_empty() {
                        selected = selected.min(matches.len() - 1);
                        selected = (selected + 1) % matches.len();
                        let line_offset = matches[selected].line_offset;
                        let sid = split_id.clone();
                        self.overlay = OverlayState::ScrollbackSearch {
                            split_id,
                            query,
                            matches,
                            selected,
                        };
                        return InputOutcome::Send(ClientMsg::Action(CommandAction::ScrollToLine {
                            split_id: sid,
                            line_offset,
                        }));
                    }
                    self.overlay = OverlayState::ScrollbackSearch {
                        split_id,
                        query,
                        matches,
                        selected,
                    };
                    InputOutcome::Redraw
                }
                KeyCode::Backspace => {
                    query.pop();
                    let sid = split_id.clone();
                    let q = query.clone();
                    self.overlay = OverlayState::ScrollbackSearch {
                        split_id,
                        query,
                        matches,
                        selected: 0,
                    };
                    InputOutcome::Send(ClientMsg::SearchScrollback {
                        split_id: sid,
                        query: q,
                    })
                }
                KeyCode::Char(c) if is_plain_text_mod => {
                    query.push(c);
                    let sid = split_id.clone();
                    let q = query.clone();
                    self.overlay = OverlayState::ScrollbackSearch {
                        split_id,
                        query,
                        matches,
                        selected: 0,
                    };
                    InputOutcome::Send(ClientMsg::SearchScrollback {
                        split_id: sid,
                        query: q,
                    })
                }
                _ => {
                    self.overlay = OverlayState::ScrollbackSearch {
                        split_id,
                        query,
                        matches,
                        selected,
                    };
                    InputOutcome::None
                }
            },
        }
    }

    fn open_trigger(&mut self, trigger: OverlayTrigger, snap: Option<&UiSnapshot>) -> InputOutcome {
        match trigger {
            OverlayTrigger::QuickSwitcher => {
                self.set_overlay(OverlayState::QuickSwitcher {
                    query: String::new(),
                    selected: 0,
                    cmd_hold_cycling: false,
                });
                InputOutcome::Redraw
            }
            OverlayTrigger::SshPicker => {
                self.set_overlay(OverlayState::SshPicker {
                    query: String::new(),
                    selected: 0,
                });
                InputOutcome::Redraw
            }
            OverlayTrigger::FavoriteManager => {
                self.set_overlay(OverlayState::FavoriteManager {
                    query: String::new(),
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
                    query: String::new(),
                    selected: 0,
                });
                InputOutcome::Redraw
            }
            OverlayTrigger::ScrollbackSearch => {
                if let Some(s) = snap.filter(|s| !s.tabs.is_empty() && !s.focused_split.as_str().is_empty()) {
                    self.set_overlay(OverlayState::ScrollbackSearch {
                        split_id: s.focused_split.clone(),
                        query: String::new(),
                        matches: Vec::new(),
                        selected: 0,
                    });
                }
                InputOutcome::Redraw
            }
            OverlayTrigger::WindowSwitcher => {
                self.set_overlay(OverlayState::WindowSwitcher {
                    query: String::new(),
                    selected: 0,
                });
                InputOutcome::Redraw
            }
            OverlayTrigger::CreateWindow => {
                self.set_overlay(OverlayState::TextPrompt {
                    kind: PromptKind::CreateWindow,
                    input: String::new(),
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
                        input: win.name.clone(),
                    });
                }
                InputOutcome::Redraw
            }
            OverlayTrigger::DeleteCurrentWindow => self.trigger_delete_current_window(snap),
            OverlayTrigger::RenameCurrentTab => {
                if let Some(s) = snap.filter(|s| !s.tabs.is_empty() && !s.active_tab.as_str().is_empty()) {
                    self.set_overlay(OverlayState::TextPrompt {
                        kind: PromptKind::RenameTab(s.active_tab.clone()),
                        input: String::new(),
                    });
                }
                InputOutcome::Redraw
            }
            OverlayTrigger::SaveCurrentFavorite => {
                if let Some(s) = snap.filter(|s| !s.tabs.is_empty() && !s.active_tab.as_str().is_empty()) {
                    self.set_overlay(OverlayState::TextPrompt {
                        kind: PromptKind::SaveFavorite(s.active_tab.clone()),
                        input: String::new(),
                    });
                }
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
                            query: String::new(),
                            selected: 0,
                        });
                        return InputOutcome::Redraw;
                    }
                    if hits
                        .favorite_badge_rect
                        .is_some_and(|r| r.contains(ev.column, ev.row))
                    {
                        self.set_overlay(OverlayState::QuickSwitcher {
                            query: String::new(),
                            selected: 0,
                            cmd_hold_cycling: false,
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

                // Forward to mouse-aware inner app unless Shift is held.
                if !ev.modifiers.contains(KeyModifiers::SHIFT) {
                    if let Some(split) = s.splits.iter().find(|sp| sp.rect.contains(ev.column, ev.row))
                    {
                        if split.mouse_mode != MouseMode::None {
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
                if let Some(split) = s.splits.iter().find(|sp| sp.rect.contains(ev.column, ev.row))
                {
                    let lx = ev.column - split.rect.x;
                    let ly = ev.row - split.rect.y;
                    let count = match self.mouse.last_click.as_ref() {
                        Some(prev)
                            if prev.split_id == split.id
                                && prev.row == ly
                                && prev.col.abs_diff(lx) <= 1
                                && now.saturating_duration_since(prev.at)
                                    <= MULTI_CLICK_WINDOW =>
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
                    let (mode, anchor_start, anchor_end) = match count {
                        2 => {
                            let (ws, we) = word_bounds_at(grid, split.rect, lx, ly);
                            (SelectionMode::Word, (ws, ly), (we, ly))
                        }
                        3 => {
                            let (ls, le) = line_bounds_at(grid, split.rect);
                            (SelectionMode::Line, (ls, ly), (le, ly))
                        }
                        _ => (SelectionMode::Char, (lx, ly), (lx, ly)),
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
                    });

                    if !split.focused {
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

                if let Some(ref mut sel) = self.mouse.selecting {
                    if !sel.active_drag {
                        return InputOutcome::None;
                    }
                    let lc = ev
                        .column
                        .clamp(sel.rect.x, sel.rect.right().saturating_sub(1))
                        - sel.rect.x;
                    let lr = ev
                        .row
                        .clamp(sel.rect.y, sel.rect.bottom().saturating_sub(1))
                        - sel.rect.y;
                    let grid = grids.get(&sel.split_id);
                    match sel.mode {
                        SelectionMode::Char => {
                            sel.start = sel.anchor_start;
                            sel.end = (lc, lr);
                        }
                        SelectionMode::Word => {
                            let (ws, we) = word_bounds_at(grid, sel.rect, lc, lr);
                            if (lr, lc) < (sel.anchor_start.1, sel.anchor_start.0) {
                                sel.start = (ws, lr);
                                sel.end = sel.anchor_end;
                            } else if (lr, lc) > (sel.anchor_end.1, sel.anchor_end.0) {
                                sel.start = sel.anchor_start;
                                sel.end = (we, lr);
                            } else {
                                sel.start = sel.anchor_start;
                                sel.end = sel.anchor_end;
                            }
                        }
                        SelectionMode::Line => {
                            let (ls, le) = line_bounds_at(grid, sel.rect);
                            let min_r = sel.anchor_start.1.min(lr);
                            let max_r = sel.anchor_start.1.max(lr);
                            sel.start = (ls, min_r);
                            sel.end = (le, max_r);
                        }
                    }
                    return InputOutcome::Redraw;
                }

                InputOutcome::None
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

                if let Some(ref mut sel) = self.mouse.selecting {
                    if sel.active_drag {
                        sel.active_drag = false;
                        if sel.mode != SelectionMode::Char || sel.start != sel.end {
                            let ((sc, sr), (ec, er)) = normalized_bounds(sel.start, sel.end);
                            return InputOutcome::SendMany(vec![ClientMsg::CopySelection {
                                split_id: sel.split_id.clone(),
                                start_col: sc,
                                start_row: sr,
                                end_col: ec,
                                end_row: er,
                            }]);
                        }
                    }
                    self.mouse.selecting = None;
                    return InputOutcome::Redraw;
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
                        delta: 3,
                    });
                }
                InputOutcome::None
            }
            MouseEventKind::ScrollDown => {
                self.mouse.selecting = None;
                if let Some(split) = s.splits.iter().find(|sp| sp.rect.contains(ev.column, ev.row))
                {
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

fn is_super_modifier(code: KeyCode) -> bool {
    matches!(
        code,
        KeyCode::Modifier(
            ModifierKeyCode::LeftSuper
                | ModifierKeyCode::RightSuper
                | ModifierKeyCode::LeftMeta
                | ModifierKeyCode::RightMeta
        )
    )
}

fn typed_char(c: char, modifiers: KeyModifiers) -> char {
    if modifiers.contains(KeyModifiers::SHIFT) && c.is_ascii_lowercase() {
        c.to_ascii_uppercase()
    } else {
        c
    }
}

fn activate_quick_item(item: &QuickItem) -> InputOutcome {
    match &item.kind {
        QuickItemKind::Favorite(fid) => {
            InputOutcome::Send(ClientMsg::Action(CommandAction::SpawnFavorite(fid.clone())))
        }
        QuickItemKind::ActiveTab(tid) => {
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(tid.clone())))
        }
        QuickItemKind::ArchivedTab(tid) => {
            InputOutcome::Send(ClientMsg::Action(CommandAction::RestoreTab(tid.clone())))
        }
    }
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

fn normalized_bounds(a: (u16, u16), b: (u16, u16)) -> ((u16, u16), (u16, u16)) {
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

/// Converts a `crossterm::event::KeyEvent` into VT/xterm input bytes for a PTY.
pub fn encode_key_event(key: KeyEvent) -> Option<Vec<u8>> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let mod_mask = (if shift { 1u8 } else { 0 })
        + (if alt { 2u8 } else { 0 })
        + (if ctrl { 4u8 } else { 0 });

    let mut out = Vec::new();
    match key.code {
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
                if alt {
                    out.push(0x1b);
                }
                let mut buf = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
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
        KeyCode::Backspace => {
            if alt {
                out.push(0x1b);
            }
            if ctrl {
                out.push(0x08);
            } else {
                out.push(0x7f);
            }
        }
        KeyCode::Esc => out.push(0x1b),
        KeyCode::Up => out.extend_from_slice(csi_letter(b'A', mod_mask).as_bytes()),
        KeyCode::Down => out.extend_from_slice(csi_letter(b'B', mod_mask).as_bytes()),
        KeyCode::Right => out.extend_from_slice(csi_letter(b'C', mod_mask).as_bytes()),
        KeyCode::Left => out.extend_from_slice(csi_letter(b'D', mod_mask).as_bytes()),
        KeyCode::Home => out.extend_from_slice(csi_letter(b'H', mod_mask).as_bytes()),
        KeyCode::End => out.extend_from_slice(csi_letter(b'F', mod_mask).as_bytes()),
        KeyCode::Insert => out.extend_from_slice(csi_tilde(2, mod_mask).as_bytes()),
        KeyCode::Delete => out.extend_from_slice(csi_tilde(3, mod_mask).as_bytes()),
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
            splits: vec![SplitLayoutInfo {
                id: SplitId::from("s1"),
                rect: Rect::new(0, 1, 80, 23),
                focused: true,
                cwd: "/tmp".into(),
                process_name: "zsh".into(),
                ssh: None,
                pending_reconnect_cmd: None,
                mouse_mode: MouseMode::None,
            }],
            borders: vec![],
            focused_ssh: None,
            archive_count: 0,
            archived_tabs: vec![],
            favorites: vec![],
            ssh_hosts: vec![],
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

        // Cmd+P opens QuickSwitcher
        let out3 = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::SUPER),
            Some(&snap),
        );
        assert!(matches!(out3, InputOutcome::Redraw));
        assert!(matches!(ctrl.overlay, OverlayState::QuickSwitcher { .. }));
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

        // Ctrl+Space [ wraps from t1 to t3
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(&snap),
        );
        let prev = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('['), KeyModifiers::NONE),
            Some(&snap),
        );
        assert!(matches!(
            prev,
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(ref id))) if id == &TabId::from("t3")
        ));

        // Ctrl+Space ] advances from t1 to t2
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

        // Custom Alt+P -> QuickSwitcher
        let out2 = ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::ALT),
            Some(&snap),
        );
        assert!(matches!(out2, InputOutcome::Redraw));
        assert!(matches!(ctrl.overlay, OverlayState::QuickSwitcher { .. }));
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
                query: String::new(),
                selected: 5, // OOB should be clamped cleanly
            },
            ..Default::default()
        };

        // Typing 'd' filters instead of deleting
        let out_d = ctrl.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE), Some(&snap));
        assert!(matches!(out_d, InputOutcome::Redraw));
        assert!(matches!(
            ctrl.overlay,
            OverlayState::ArchiveDrawer { ref query, .. } if query == "d"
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
        use termul_proto::FavoriteSummary;
        let mut snap = sample_snapshot();
        snap.favorites = vec![FavoriteSummary {
            id: FavoriteId::from("f1"),
            name: "prod-stack".into(),
            split_count: 2,
            preview: None,
        }];

        let mut ctrl = InputController {
            overlay: OverlayState::QuickSwitcher {
                query: String::new(),
                selected: 10, // OOB after snapshot shrink
                cmd_hold_cycling: false,
            },
            ..Default::default()
        };
        // Pressing Enter selects the clamped last item instead of silently closing
        let out = ctrl.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), Some(&snap));
        assert!(matches!(
            out,
            InputOutcome::Send(ClientMsg::Action(CommandAction::SpawnFavorite(ref id))) if id == &FavoriteId::from("f1")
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
            OverlayState::TextPrompt { ref input, .. } if input.contains("my-fav")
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
            },
            WindowSummary {
                id: WindowId::from("w2"),
                name: "work".into(),
                tab_count: 2,
                is_current: false,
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
            } if current_name == "main" && input == "main"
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
            },
            WindowSummary {
                id: WindowId::from("w2"),
                name: "work".into(),
                tab_count: 1,
                is_current: false,
            },
            WindowSummary {
                id: WindowId::from("w3"),
                name: "ops".into(),
                tab_count: 1,
                is_current: false,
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
        cfg.keys.prev_tab = String::new();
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
            },
            WindowSummary {
                id: WindowId::from("w2"),
                name: "work".into(),
                tab_count: 1,
                is_current: false,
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

        // 3. Single Cmd+P + release Super stays open in normal search mode
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::SUPER),
            Some(&snap),
        );
        assert!(matches!(
            ctrl.overlay,
            OverlayState::QuickSwitcher {
                selected: 0,
                cmd_hold_cycling: false,
                ..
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
        assert!(matches!(ctrl.overlay, OverlayState::QuickSwitcher { .. }));

        // 4. Tapping P while holding Cmd cycles forward & back, releasing Super commits selected tab
        // Quick items order: [Favorite("api") -> 0, ActiveTab("t1") -> 1, ActiveTab("t2") -> 2]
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
            OverlayState::QuickSwitcher {
                selected: 2,
                cmd_hold_cycling: true,
                ..
            }
        ));
        ctrl.handle_key(
            KeyEvent::new(KeyCode::Char('P'), KeyModifiers::SUPER | KeyModifiers::SHIFT),
            Some(&snap),
        );
        assert!(matches!(
            ctrl.overlay,
            OverlayState::QuickSwitcher {
                selected: 1,
                cmd_hold_cycling: true,
                ..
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
            InputOutcome::Send(ClientMsg::Action(CommandAction::FocusTab(ref id))) if id == &TabId::from("t1")
        ));
        assert!(!ctrl.overlay.is_open());

        // 5. SshPicker launches SSH host
        ctrl.overlay = OverlayState::SshPicker {
            query: String::new(),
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
            query: String::new(),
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
            query: String::new(),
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
        // Toggle dim_inactive_splits (row 4)
        ctrl.overlay = OverlayState::Settings { selected: 4 };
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
}
