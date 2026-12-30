use crate::scrollback::CompactScrollback;
use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::{Dimensions, GridCell, Row, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config as TermConfig, Term, TermDamage, TermMode};
use alacritty_terminal::vi_mode::ViMotion;
use alacritty_terminal::vte::ansi::{
    Attr, CharsetIndex, ClearMode, Color, CursorShape as VtCursorShape, CursorStyle, Handler,
    Hyperlink, KeyboardModes, KeyboardModesApplyBehavior, LineClearMode, Mode, NamedColor,
    NamedPrivateMode, PrivateMode, Processor, Rgb, StandardCharset, TabulationClearMode,
};
use regex_automata::meta::{Config as RegexMetaConfig, Regex};
use regex_automata::util::syntax::Config as RegexSyntaxConfig;
use std::collections::HashSet;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use termul_core::SplitId;
use termul_proto::{
    CellColor, CharFindKind, CursorShape, CursorState, DirtyCell, ExtractedItem,
    ExtractedItemKind, MouseMode, ScrollbackAction, ScrollbackMotion, ScrollbackSelectionKind,
    SearchHit, SearchMode, SearchPreset, ServerMsg, FLAG_BOLD, FLAG_DIM, FLAG_INVERSE,
    FLAG_ITALIC, FLAG_SELECTED, FLAG_STRIKETHROUGH, FLAG_UNDERLINE, FLAG_WIDE_CHAR,
    FLAG_WIDE_CHAR_SPACER,
};
use termul_store::{SavedCell, SavedLine, ScrollbackSnapshot};
use unicode_width::UnicodeWidthChar;

/// Maximum number of `SearchHit`s returned by a single scrollback search so responses
/// always stay well below `termul_proto::framing::MAX_FRAME_BYTES`.
pub const MAX_SEARCH_HITS: usize = 2_000;
const MAX_PREVIEW_CHARS: usize = 240;

#[derive(Debug, Default)]
pub struct VtOutputEvents {
    pub osc7_cwd: Option<PathBuf>,
    pub clipboard_text: Option<String>,
    pub pty_replies: Vec<Vec<u8>>,
    /// `Some(Some(t))` = OSC 0/2 title set; `Some(None)` = title cleared/reset; `None` = unchanged.
    pub pane_title: Option<Option<String>>,
    pub dirty: bool,
    pub mouse_mode_changed: bool,
}

#[derive(Clone, Default)]
struct ListenerState {
    clipboard_store: Option<String>,
    pty_replies: Vec<Vec<u8>>,
    pane_title: Option<Option<String>>,
}

#[derive(Clone, Default)]
pub struct TermulEventListener {
    inner: Arc<Mutex<ListenerState>>,
}

impl TermulEventListener {
    fn drain(&self) -> (Option<String>, Vec<Vec<u8>>, Option<Option<String>>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let clip = guard.clipboard_store.take();
        let replies = std::mem::take(&mut guard.pty_replies);
        let title = guard.pane_title.take();
        (clip, replies, title)
    }
}

fn sanitize_pane_title(raw: &str) -> Option<String> {
    let clean: String = raw
        .chars()
        .map(|c| if matches!(c, '\r' | '\n' | '\t') { ' ' } else { c })
        .filter(|c| !c.is_control())
        .collect();
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.chars().take(256).collect())
    }
}

impl EventListener for TermulEventListener {
    fn send_event(&self, event: Event) {
        match event {
            Event::ClipboardStore(_, text) => {
                if let Ok(mut guard) = self.inner.lock() {
                    guard.clipboard_store = Some(text);
                }
            }
            Event::PtyWrite(text) => {
                if let Ok(mut guard) = self.inner.lock() {
                    guard.pty_replies.push(text.into_bytes());
                }
            }
            Event::Title(title) => {
                if let Ok(mut guard) = self.inner.lock() {
                    guard.pane_title = Some(sanitize_pane_title(&title));
                }
            }
            Event::ResetTitle => {
                if let Ok(mut guard) = self.inner.lock() {
                    guard.pane_title = Some(None);
                }
            }
            _ => {}
        }
    }
}

struct TermSize {
    cols: usize,
    rows: usize,
}

impl Dimensions for TermSize {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

/// Streaming byte scanner for OSC 7 CWD notifications (`\x1b]7;file://host/path\x07` or `\x1b\\`).
#[derive(Debug, Default)]
pub struct Osc7Scanner {
    state: Osc7State,
    buf: Vec<u8>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Osc7State {
    #[default]
    Normal,
    Esc,
    OscStart,
    Osc7,
    Body,
    BodyEsc,
}

impl Osc7Scanner {
    pub fn feed(&mut self, bytes: &[u8]) -> Option<PathBuf> {
        let mut last_path = None;
        for &b in bytes {
            match self.state {
                Osc7State::Normal => {
                    if b == 0x1b {
                        self.state = Osc7State::Esc;
                    }
                }
                Osc7State::Esc => {
                    if b == b']' {
                        self.state = Osc7State::OscStart;
                    } else if b == 0x1b {
                        self.state = Osc7State::Esc;
                    } else {
                        self.state = Osc7State::Normal;
                    }
                }
                Osc7State::OscStart => {
                    if b == b'7' {
                        self.state = Osc7State::Osc7;
                    } else if b == 0x1b {
                        self.state = Osc7State::Esc;
                    } else {
                        self.state = Osc7State::Normal;
                    }
                }
                Osc7State::Osc7 => {
                    if b == b';' {
                        self.buf.clear();
                        self.state = Osc7State::Body;
                    } else if b == 0x1b {
                        self.state = Osc7State::Esc;
                    } else {
                        self.state = Osc7State::Normal;
                    }
                }
                Osc7State::Body => {
                    if b == 0x07 {
                        if let Some(p) = parse_osc7_uri(&self.buf) {
                            last_path = Some(p);
                        }
                        self.buf.clear();
                        self.state = Osc7State::Normal;
                    } else if b == 0x1b {
                        self.state = Osc7State::BodyEsc;
                    } else if self.buf.len() < 4096 {
                        self.buf.push(b);
                    } else {
                        self.buf.clear();
                        self.state = Osc7State::Normal;
                    }
                }
                Osc7State::BodyEsc => {
                    if b == b'\\' {
                        if let Some(p) = parse_osc7_uri(&self.buf) {
                            last_path = Some(p);
                        }
                        self.buf.clear();
                        self.state = Osc7State::Normal;
                    } else if b == 0x1b {
                        self.buf.clear();
                        self.state = Osc7State::Esc;
                    } else {
                        self.buf.clear();
                        self.state = Osc7State::Normal;
                    }
                }
            }
        }
        last_path
    }
}

fn local_hostname() -> &'static str {
    ccore::host_info::local_hostname()
}

fn is_local_osc7_host(host: &str) -> bool {
    if host.is_empty() || host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let local = local_hostname();
    if local.is_empty() {
        return false;
    }
    if host.eq_ignore_ascii_case(local) {
        return true;
    }
    // Also accept short hostname match (e.g. `myhost` vs `myhost.local`).
    let host_short = host.split('.').next().unwrap_or(host);
    let local_short = local.split('.').next().unwrap_or(local);
    !host_short.is_empty()
        && host_short.eq_ignore_ascii_case(local_short)
        && (host.contains('.') != local.contains('.'))
}

fn parse_osc7_uri(body: &[u8]) -> Option<PathBuf> {
    let raw = std::str::from_utf8(body).ok()?.trim();
    let after_scheme = raw.strip_prefix("file://")?;
    let slash_idx = after_scheme.find('/')?;
    let host = &after_scheme[..slash_idx];
    if !is_local_osc7_host(host) {
        return None;
    }
    let rest = &after_scheme[slash_idx..];
    // Strip optional URI query/fragment suffixes.
    let encoded_path = rest.split(['?', '#']).next().unwrap_or(rest);
    let decoded = percent_decode_bytes(encoded_path);
    if decoded.is_empty() || decoded.contains(&0) {
        None
    } else {
        Some(PathBuf::from(OsString::from_vec(decoded)))
    }
}

fn percent_decode_bytes(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

struct ScrollCaptureHandler<'a> {
    term: &'a mut Term<TermulEventListener>,
    scrollback: &'a mut CompactScrollback,
    display_offset: &'a mut usize,
    scroll_region: &'a mut std::ops::Range<Line>,
}

impl ScrollCaptureHandler<'_> {
    fn capture_top_rows(&mut self, count: usize) {
        if self.term.mode().contains(TermMode::ALT_SCREEN) || count == 0 {
            return;
        }
        let grid = self.term.grid();
        let screen_lines = grid.screen_lines();
        let cols = grid.columns();
        let n = count.min(screen_lines);
        if n == 0 {
            return;
        }
        for r in 0..n {
            self.scrollback.push_row(&grid[Line(r as i32)], cols);
        }
        if *self.display_offset > 0 {
            *self.display_offset = (*self.display_offset + n).min(self.scrollback.len());
        }
    }

    fn reset_region(&mut self) {
        *self.scroll_region = Line(0)..Line(self.term.screen_lines() as i32);
    }
}

impl Handler for ScrollCaptureHandler<'_> {
    fn input(&mut self, c: char) {
        if self.term.mode().contains(TermMode::LINE_WRAP)
            && self.scroll_region.start == Line(0)
            && self.scroll_region.end > Line(0)
            && self.term.grid().cursor.point.line + 1 == self.scroll_region.end
        {
            let w = if c.is_ascii() {
                if c.is_ascii_control() {
                    0
                } else {
                    1
                }
            } else {
                UnicodeWidthChar::width(c).unwrap_or(0)
            };
            if w > 0 {
                let grid = self.term.grid();
                let needs_wrap = grid.cursor.input_needs_wrap;
                let cols = grid.columns();
                let col = grid.cursor.point.column.0;
                let wide_wrap = !needs_wrap && w == 2 && col + 1 >= cols;
                if needs_wrap || wide_wrap {
                    if grid.cursor.point.line == Line(0) {
                        if wide_wrap {
                            let cell = self.term.grid_mut().cursor_cell();
                            cell.c = ' ';
                            cell.flags.insert(Flags::LEADING_WIDE_CHAR_SPACER);
                        }
                        self.term
                            .grid_mut()
                            .cursor_cell()
                            .flags
                            .insert(Flags::WRAPLINE);
                    }
                    self.capture_top_rows(1);
                }
            }
        }
        self.term.input(c);
    }

    fn decaln(&mut self) {
        self.term.decaln();
    }

    fn goto(&mut self, line: i32, col: usize) {
        self.term.goto(line, col);
    }

    fn goto_line(&mut self, line: i32) {
        self.term.goto_line(line);
    }

    fn goto_col(&mut self, col: usize) {
        self.term.goto_col(col);
    }

    fn insert_blank(&mut self, count: usize) {
        self.term.insert_blank(count);
    }

    fn move_up(&mut self, lines: usize) {
        self.term.move_up(lines);
    }

    fn move_down(&mut self, lines: usize) {
        self.term.move_down(lines);
    }

    fn move_forward(&mut self, cols: usize) {
        self.term.move_forward(cols);
    }

    fn move_backward(&mut self, cols: usize) {
        self.term.move_backward(cols);
    }

    fn identify_terminal(&mut self, intermediate: Option<char>) {
        self.term.identify_terminal(intermediate);
    }

    fn report_keyboard_mode(&mut self) {
        self.term.report_keyboard_mode();
    }

    fn push_keyboard_mode(&mut self, mode: KeyboardModes) {
        self.term.push_keyboard_mode(mode);
    }

    fn pop_keyboard_modes(&mut self, to_pop: u16) {
        self.term.pop_keyboard_modes(to_pop);
    }

    fn set_keyboard_mode(&mut self, mode: KeyboardModes, apply: KeyboardModesApplyBehavior) {
        self.term.set_keyboard_mode(mode, apply);
    }

    fn device_status(&mut self, arg: usize) {
        self.term.device_status(arg);
    }

    fn move_down_and_cr(&mut self, lines: usize) {
        self.term.move_down_and_cr(lines);
    }

    fn move_up_and_cr(&mut self, lines: usize) {
        self.term.move_up_and_cr(lines);
    }

    fn put_tab(&mut self, count: u16) {
        self.term.put_tab(count);
    }

    fn backspace(&mut self) {
        self.term.backspace();
    }

    fn carriage_return(&mut self) {
        self.term.carriage_return();
    }

    fn linefeed(&mut self) {
        if self.scroll_region.start == Line(0)
            && self.scroll_region.end > Line(0)
            && self.term.grid().cursor.point.line + 1 == self.scroll_region.end
        {
            self.capture_top_rows(1);
        }
        self.term.linefeed();
    }

    fn bell(&mut self) {
        self.term.bell();
    }

    fn substitute(&mut self) {
        self.term.substitute();
    }

    fn newline(&mut self) {
        if self.scroll_region.start == Line(0)
            && self.scroll_region.end > Line(0)
            && self.term.grid().cursor.point.line + 1 == self.scroll_region.end
        {
            self.capture_top_rows(1);
        }
        self.term.newline();
    }

    fn set_horizontal_tabstop(&mut self) {
        self.term.set_horizontal_tabstop();
    }

    fn scroll_up(&mut self, lines: usize) {
        if self.scroll_region.start == Line(0) {
            let max_n = (self.scroll_region.end.0 - self.scroll_region.start.0).max(0) as usize;
            let n = lines.min(max_n);
            if n > 0 {
                self.capture_top_rows(n);
            }
        }
        self.term.scroll_up(lines);
    }

    fn scroll_down(&mut self, lines: usize) {
        self.term.scroll_down(lines);
    }

    fn insert_blank_lines(&mut self, lines: usize) {
        self.term.insert_blank_lines(lines);
    }

    fn delete_lines(&mut self, lines: usize) {
        let origin = self.term.grid().cursor.point.line;
        if origin == Line(0) && self.scroll_region.contains(&Line(0)) {
            let screen_lines = self.term.grid().screen_lines();
            let region_len =
                (self.scroll_region.end.0 - self.scroll_region.start.0).max(0) as usize;
            let n = lines.min(screen_lines).min(region_len);
            if n > 0 {
                self.capture_top_rows(n);
            }
        }
        self.term.delete_lines(lines);
    }

    fn erase_chars(&mut self, count: usize) {
        self.term.erase_chars(count);
    }

    fn delete_chars(&mut self, count: usize) {
        self.term.delete_chars(count);
    }

    fn move_backward_tabs(&mut self, count: u16) {
        self.term.move_backward_tabs(count);
    }

    fn move_forward_tabs(&mut self, count: u16) {
        self.term.move_forward_tabs(count);
    }

    fn save_cursor_position(&mut self) {
        self.term.save_cursor_position();
    }

    fn restore_cursor_position(&mut self) {
        self.term.restore_cursor_position();
    }

    fn clear_line(&mut self, mode: LineClearMode) {
        self.term.clear_line(mode);
    }

    fn set_color(&mut self, index: usize, color: Rgb) {
        self.term.set_color(index, color);
    }

    fn dynamic_color_sequence(&mut self, prefix: String, index: usize, terminator: &str) {
        self.term.dynamic_color_sequence(prefix, index, terminator);
    }

    fn reset_color(&mut self, index: usize) {
        self.term.reset_color(index);
    }

    fn clipboard_store(&mut self, clipboard: u8, base64: &[u8]) {
        self.term.clipboard_store(clipboard, base64);
    }

    fn clipboard_load(&mut self, clipboard: u8, terminator: &str) {
        self.term.clipboard_load(clipboard, terminator);
    }

    fn clear_screen(&mut self, mode: ClearMode) {
        match mode {
            ClearMode::Saved if !self.term.mode().contains(TermMode::ALT_SCREEN) => {
                self.scrollback.clear();
                *self.display_offset = 0;
            }
            ClearMode::All if !self.term.mode().contains(TermMode::ALT_SCREEN) => {
                let grid = self.term.grid();
                let screen_lines = grid.screen_lines();
                let cols = grid.columns();
                let mut last_non_empty: Option<usize> = None;
                for r in (0..screen_lines).rev() {
                    let row = &grid[Line(r as i32)];
                    if (0..cols).any(|c| !row[Column(c)].is_empty()) {
                        last_non_empty = Some(r);
                        break;
                    }
                }
                if let Some(r) = last_non_empty {
                    self.capture_top_rows(r + 1);
                }
            }
            _ => {}
        }
        self.term.clear_screen(mode);
    }

    fn clear_tabs(&mut self, mode: TabulationClearMode) {
        self.term.clear_tabs(mode);
    }

    fn reset_state(&mut self) {
        self.scrollback.clear();
        *self.display_offset = 0;
        self.reset_region();
        self.term.reset_state();
    }

    fn reverse_index(&mut self) {
        self.term.reverse_index();
    }

    fn set_hyperlink(&mut self, hyperlink: Option<Hyperlink>) {
        self.term.set_hyperlink(hyperlink);
    }

    fn terminal_attribute(&mut self, attr: Attr) {
        self.term.terminal_attribute(attr);
    }

    fn set_private_mode(&mut self, mode: PrivateMode) {
        if matches!(mode, PrivateMode::Named(NamedPrivateMode::ColumnMode)) {
            self.reset_region();
        }
        self.term.set_private_mode(mode);
    }

    fn unset_private_mode(&mut self, mode: PrivateMode) {
        if matches!(mode, PrivateMode::Named(NamedPrivateMode::ColumnMode)) {
            self.reset_region();
        }
        self.term.unset_private_mode(mode);
    }

    fn report_private_mode(&mut self, mode: PrivateMode) {
        self.term.report_private_mode(mode);
    }

    fn set_mode(&mut self, mode: Mode) {
        self.term.set_mode(mode);
    }

    fn unset_mode(&mut self, mode: Mode) {
        self.term.unset_mode(mode);
    }

    fn report_mode(&mut self, mode: Mode) {
        self.term.report_mode(mode);
    }

    fn set_scrolling_region(&mut self, top: usize, bottom: Option<usize>) {
        let screen_lines = self.term.screen_lines();
        let eff_bottom = bottom.unwrap_or(screen_lines);
        if top < eff_bottom {
            let start = Line((top as i32).saturating_sub(1).max(0));
            let end = Line(eff_bottom.min(i32::MAX as usize) as i32);
            let limit = Line(screen_lines as i32);
            self.scroll_region.start = start.min(limit);
            self.scroll_region.end = end.min(limit);
        }
        self.term.set_scrolling_region(top, bottom);
    }

    fn set_keypad_application_mode(&mut self) {
        self.term.set_keypad_application_mode();
    }

    fn unset_keypad_application_mode(&mut self) {
        self.term.unset_keypad_application_mode();
    }

    fn configure_charset(&mut self, index: CharsetIndex, charset: StandardCharset) {
        self.term.configure_charset(index, charset);
    }

    fn set_active_charset(&mut self, index: CharsetIndex) {
        self.term.set_active_charset(index);
    }

    fn set_cursor_style(&mut self, style: Option<CursorStyle>) {
        self.term.set_cursor_style(style);
    }

    fn set_cursor_shape(&mut self, shape: VtCursorShape) {
        self.term.set_cursor_shape(shape);
    }

    fn set_title(&mut self, title: Option<String>) {
        self.term.set_title(title);
    }

    fn push_title(&mut self) {
        self.term.push_title();
    }

    fn pop_title(&mut self) {
        self.term.pop_title();
    }

    fn text_area_size_pixels(&mut self) {
        self.term.text_area_size_pixels();
    }

    fn text_area_size_chars(&mut self) {
        self.term.text_area_size_chars();
    }
}

pub(crate) fn maybe_malloc_trim() {
    ccore::host_info::release_unused_heap_memory();
}

/// Streaming byte scanner for DEC private mode 2026 (Synchronized Output: `CSI ? 2026 h/l`),
/// including semicolon-separated parameter lists such as `CSI ? 25 ; 2026 h`.
#[derive(Debug, Default)]
struct SyncOutputScanner {
    state: SyncScanState,
    active: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum SyncScanState {
    #[default]
    Normal,
    Esc,
    CsiEntry,
    CsiPrivate {
        param: u32,
        has_digit: bool,
        matched_2026: bool,
    },
}

impl SyncOutputScanner {
    fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.state = match self.state {
                SyncScanState::Normal => {
                    if b == 0x1b {
                        SyncScanState::Esc
                    } else {
                        SyncScanState::Normal
                    }
                }
                SyncScanState::Esc => {
                    if b == b'[' {
                        SyncScanState::CsiEntry
                    } else if b == 0x1b {
                        SyncScanState::Esc
                    } else {
                        SyncScanState::Normal
                    }
                }
                SyncScanState::CsiEntry => {
                    if b == b'?' {
                        SyncScanState::CsiPrivate {
                            param: 0,
                            has_digit: false,
                            matched_2026: false,
                        }
                    } else if b == 0x1b {
                        SyncScanState::Esc
                    } else {
                        SyncScanState::Normal
                    }
                }
                SyncScanState::CsiPrivate {
                    param,
                    has_digit,
                    matched_2026,
                } => match b {
                    b'0'..=b'9' => SyncScanState::CsiPrivate {
                        param: param.saturating_mul(10).saturating_add((b - b'0') as u32),
                        has_digit: true,
                        matched_2026,
                    },
                    b';' => SyncScanState::CsiPrivate {
                        param: 0,
                        has_digit: false,
                        matched_2026: matched_2026 || (has_digit && param == 2026),
                    },
                    b'h' => {
                        if matched_2026 || (has_digit && param == 2026) {
                            self.active = true;
                        }
                        SyncScanState::Normal
                    }
                    b'l' => {
                        if matched_2026 || (has_digit && param == 2026) {
                            self.active = false;
                        }
                        SyncScanState::Normal
                    }
                    0x1b => SyncScanState::Esc,
                    _ => SyncScanState::Normal,
                },
            };
        }
    }

    fn is_active(&self) -> bool {
        self.active
    }

    fn reset_active(&mut self) {
        self.active = false;
    }
}

pub struct VtSplit {
    term: Term<TermulEventListener>,
    listener: TermulEventListener,
    processor: Processor,
    osc7: Osc7Scanner,
    sync_scanner: SyncOutputScanner,
    sync_deadline: Option<std::time::Instant>,
    scrollback: CompactScrollback,
    max_history: usize,
    scroll_display_offset: usize,
    scroll_region: std::ops::Range<Line>,
    pending_recompact: bool,
    pub cols: u16,
    pub rows: u16,
}

impl VtSplit {
    pub fn new(cols: u16, rows: u16, scrollback_lines: usize) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let listener = TermulEventListener::default();
        // Keep alacritty's live grid at 0 history so it never allocates MAX_CACHE_SIZE (1,000)
        // or 10,000 full-width Row<Cell> buffers; scrollback streams directly into CompactScrollback.
        let cfg = TermConfig {
            scrolling_history: 0,
            ..Default::default()
        };
        let term = Term::new(
            cfg,
            &TermSize {
                cols: cols as usize,
                rows: rows as usize,
            },
            listener.clone(),
        );
        Self {
            term,
            listener,
            processor: Processor::new(),
            osc7: Osc7Scanner::default(),
            sync_scanner: SyncOutputScanner::default(),
            sync_deadline: None,
            scrollback: CompactScrollback::new(scrollback_lines),
            max_history: scrollback_lines,
            scroll_display_offset: 0,
            scroll_region: Line(0)..Line(rows as i32),
            pending_recompact: false,
            cols,
            rows,
        }
    }

    fn advance_bytes(&mut self, bytes: &[u8]) {
        if self.in_scrollback_mode() || self.pending_recompact {
            self.processor.advance(&mut self.term, bytes);
            if self.pending_recompact && !self.in_alt_screen() {
                self.recompact_from_term();
            }
        } else {
            let mut handler = ScrollCaptureHandler {
                term: &mut self.term,
                scrollback: &mut self.scrollback,
                display_offset: &mut self.scroll_display_offset,
                scroll_region: &mut self.scroll_region,
            };
            self.processor.advance(&mut handler, bytes);
        }
    }

    fn hydrate_term_for_vi(&mut self) {
        if self.in_alt_screen() || self.pending_recompact {
            return;
        }
        let target_offset = self.scroll_display_offset;
        self.scroll_display_offset = 0;

        let cols = self.cols.max(1) as usize;
        let k = self.scrollback.len().min(self.max_history);
        self.term.grid_mut().update_history(self.max_history);
        if k > 0 {
            let start = self.scrollback.len() - k;
            let mut rows_to_insert = Vec::with_capacity(k);
            self.scrollback.for_each_range(start, self.scrollback.len(), |line| {
                rows_to_insert.push(line.to_grid_row(cols));
            });
            self.scrollback.clear();
            let actual_k = rows_to_insert.len();
            if actual_k > 0 {
                let grid = self.term.grid_mut();
                let s = grid.screen_lines();
                grid.scroll_up::<Color>(&(Line(0)..Line(s as i32)), actual_k);
                let top = grid.topmost_line().0;
                let total = actual_k + s;
                for i in (actual_k..total).rev() {
                    let r = std::mem::replace(
                        &mut grid[Line(top + (i - actual_k) as i32)],
                        Row::new(1),
                    );
                    grid[Line(top + i as i32)] = r;
                }
                for (j, row) in rows_to_insert.into_iter().enumerate() {
                    grid[Line(top + j as i32)] = row;
                }
            }
        } else {
            self.scrollback.clear();
        }
        if target_offset > 0 {
            let delta = target_offset.min(i32::MAX as usize) as i32;
            self.term.scroll_display(Scroll::Delta(delta));
        }
    }

    fn recompact_from_term(&mut self) {
        if self.in_alt_screen() {
            self.pending_recompact = true;
            return;
        }
        let h = self.term.grid().history_size();
        if h > 0 {
            let grid = self.term.grid();
            let cols = grid.columns();
            for l in -(h as i32)..0 {
                self.scrollback.push_row(&grid[Line(l)], cols);
            }
        }
        let grid = self.term.grid_mut();
        grid.update_history(0);
        grid.clear_history();
        grid.truncate();
        self.pending_recompact = false;
        self.scroll_display_offset = 0;
        if h > 0 {
            maybe_malloc_trim();
        }
    }

    pub fn process_bytes(&mut self, bytes: &[u8]) -> VtOutputEvents {
        let prev_mouse = self.mouse_mode();
        let osc7_cwd = self.osc7.feed(bytes);
        self.sync_scanner.feed(bytes);
        if self.sync_scanner.is_active() {
            self.sync_deadline.get_or_insert_with(|| {
                std::time::Instant::now() + std::time::Duration::from_millis(120)
            });
        } else {
            self.sync_deadline = None;
        }
        self.advance_bytes(bytes);
        let (clipboard_text, pty_replies, pane_title) = self.listener.drain();
        let mouse_mode_changed = prev_mouse != self.mouse_mode();
        VtOutputEvents {
            osc7_cwd,
            clipboard_text,
            pty_replies,
            pane_title,
            dirty: !bytes.is_empty(),
            mouse_mode_changed,
        }
    }

    pub fn sync_update_deadline(&mut self, now: std::time::Instant) -> Option<std::time::Instant> {
        let dl = self.sync_deadline?;
        if now < dl {
            Some(dl)
        } else {
            self.sync_deadline = None;
            self.sync_scanner.reset_active();
            None
        }
    }

    pub fn in_alt_screen(&self) -> bool {
        self.term.mode().contains(TermMode::ALT_SCREEN)
    }

    pub fn bracketed_paste_enabled(&self) -> bool {
        self.term.mode().contains(TermMode::BRACKETED_PASTE)
    }

    pub fn mouse_mode(&self) -> MouseMode {
        let mode = self.term.mode();
        if !mode.intersects(TermMode::MOUSE_MODE) {
            MouseMode::None
        } else if mode.contains(TermMode::SGR_MOUSE) {
            MouseMode::Sgr
        } else {
            MouseMode::Normal
        }
    }

    pub fn scroll_to_bottom(&mut self) -> bool {
        if self.in_scrollback_mode() {
            if self.term.grid().display_offset() > 0 {
                self.term.scroll_display(Scroll::Bottom);
                true
            } else {
                false
            }
        } else if self.scroll_display_offset > 0 {
            self.scroll_display_offset = 0;
            true
        } else {
            false
        }
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        if self.cols == cols && self.rows == rows {
            return;
        }
        if self.in_scrollback_mode() || self.pending_recompact {
            self.cols = cols;
            self.rows = rows;
            self.term.resize(TermSize {
                cols: cols as usize,
                rows: rows as usize,
            });
            self.scroll_region = Line(0)..Line(rows as i32);
            return;
        }

        let old_cols = self.cols;
        let old_rows = self.rows;
        if self.in_alt_screen() {
            if cols != old_cols {
                self.scrollback.reflow(cols as usize);
            }
            self.term.resize(TermSize {
                cols: cols as usize,
                rows: rows as usize,
            });
        } else {
            // 1. Resize rows first (matching alacritty's Grid::resize order).
            if rows < old_rows {
                let req = (self.term.grid().cursor.point.line.0 as usize + 1)
                    .saturating_sub(rows as usize);
                if req > 0 {
                    let grid = self.term.grid();
                    let n = req.min(grid.screen_lines());
                    let gcols = grid.columns();
                    for r in 0..n {
                        self.scrollback.push_row(&grid[Line(r as i32)], gcols);
                    }
                    if self.scroll_display_offset > 0 {
                        self.scroll_display_offset =
                            (self.scroll_display_offset + n).min(self.scrollback.len());
                    }
                }
                self.term.resize(TermSize {
                    cols: old_cols as usize,
                    rows: rows as usize,
                });
            } else if rows > old_rows {
                let added = (rows - old_rows) as usize;
                self.term.resize(TermSize {
                    cols: old_cols as usize,
                    rows: rows as usize,
                });
                let from_history = self.scrollback.len().min(added);
                if from_history > 0 {
                    let grid = self.term.grid_mut();
                    for r in (0..old_rows as usize).rev() {
                        let moved = std::mem::replace(&mut grid[Line(r as i32)], Row::new(1));
                        grid[Line((r + from_history) as i32)] = moved;
                    }
                    for i in (0..from_history).rev() {
                        if let Some(line) = self.scrollback.pop_newest() {
                            grid[Line(i as i32)] = line.to_grid_row(old_cols as usize);
                        }
                    }
                    let max_line = Line(rows as i32 - 1);
                    grid.cursor.point.line =
                        (grid.cursor.point.line + from_history).min(max_line);
                }
                self.scroll_display_offset = self.scroll_display_offset.saturating_sub(added);
            }

            // 2. Resize columns second.
            if cols != old_cols {
                self.scrollback.reflow(cols as usize);
                if cols < old_cols {
                    // Temporarily allow live grid history so lines pushed off during shrink_columns
                    // reflow are captured into CompactScrollback rather than dropped.
                    self.term.grid_mut().update_history(self.max_history);
                    self.term.resize(TermSize {
                        cols: cols as usize,
                        rows: rows as usize,
                    });
                    let h = self.term.grid().history_size();
                    if h > 0 {
                        let grid = self.term.grid();
                        let gcols = grid.columns();
                        for l in -(h as i32)..0 {
                            self.scrollback.push_row(&grid[Line(l)], gcols);
                        }
                    }
                    let grid = self.term.grid_mut();
                    grid.update_history(0);
                    grid.clear_history();
                    grid.truncate();
                    if h > 0 {
                        maybe_malloc_trim();
                    }
                } else {
                    self.term.resize(TermSize {
                        cols: cols as usize,
                        rows: rows as usize,
                    });
                }
            }
        }

        self.cols = cols;
        self.rows = rows;
        self.scroll_region = Line(0)..Line(rows as i32);
        self.scroll_display_offset = self.scroll_display_offset.min(self.scrollback.len());
        self.sync_deadline = None;
        self.sync_scanner.reset_active();
    }

    pub fn scroll_display(&mut self, delta: i32) {
        if delta == 0 {
            return;
        }
        if self.in_scrollback_mode() {
            self.term.scroll_display(Scroll::Delta(delta));
        } else if !self.in_alt_screen() {
            let max_off = self.scrollback.len() as i64;
            let next = (self.scroll_display_offset as i64 + delta as i64).clamp(0, max_off);
            self.scroll_display_offset = next as usize;
        }
    }

    pub fn in_scrollback_mode(&self) -> bool {
        self.term.mode().contains(TermMode::VI)
    }

    pub fn history_size(&self) -> usize {
        if self.in_scrollback_mode() || self.pending_recompact {
            self.term.grid().history_size()
        } else if self.in_alt_screen() {
            0
        } else {
            self.scrollback.len()
        }
    }

    pub fn display_offset(&self) -> usize {
        if self.in_scrollback_mode() {
            self.term.grid().display_offset()
        } else if self.in_alt_screen() {
            0
        } else {
            self.scroll_display_offset
        }
    }

    pub fn enter_scrollback_mode(&mut self, scroll_page_up: bool) {
        if !self.in_scrollback_mode() {
            self.hydrate_term_for_vi();
            self.term.toggle_vi_mode();
        }
        self.term.selection = None;
        if scroll_page_up {
            self.scroll_pages(1);
        }
    }

    pub fn exit_scrollback_mode(&mut self) -> bool {
        let had_selection = self.term.selection.take().is_some();
        let was_vi = if self.in_scrollback_mode() {
            self.term.toggle_vi_mode();
            true
        } else {
            false
        };
        let scrolled = if self.term.grid().display_offset() > 0 {
            self.term.scroll_display(Scroll::Bottom);
            true
        } else if self.scroll_display_offset > 0 {
            self.scroll_display_offset = 0;
            true
        } else {
            false
        };
        if was_vi {
            self.recompact_from_term();
        }
        had_selection || was_vi || scrolled
    }

    fn sync_vi_selection(&mut self) {
        let point = self.term.vi_mode_cursor.point;
        if let Some(sel) = self.term.selection.as_mut().filter(|s| !s.is_empty()) {
            sel.update(point, Side::Left);
            sel.include_all();
        }
    }

    fn first_non_blank_col(&self, line: Line) -> Column {
        let grid = self.term.grid();
        let line_cells = &grid[line];
        for c in 0..grid.columns() {
            let cell = &line_cells[Column(c)];
            if !cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                && cell.c != ' '
                && cell.c != '\t'
                && cell.c != '\0'
            {
                return Column(c);
            }
        }
        Column(0)
    }

    fn scroll_with_cursor(&mut self, lines: i32) {
        let prev_line = self.term.vi_mode_cursor.point.line.0;
        self.term.scroll_display(Scroll::Delta(lines));
        let new_offset = self.term.grid().display_offset() as i32;
        let vp_top = -new_offset;
        let vp_bot = vp_top + self.term.bottommost_line().0;
        let topmost = self.term.topmost_line().0;
        let bottommost = self.term.bottommost_line().0;
        let target = prev_line
            .saturating_sub(lines)
            .clamp(topmost, bottommost)
            .clamp(vp_top, vp_bot);
        self.term.vi_mode_cursor.point.line = Line(target);
        let last_col = self.term.last_column();
        self.term.vi_mode_cursor.point.column =
            self.term.vi_mode_cursor.point.column.min(last_col);
        self.sync_vi_selection();
    }

    pub fn scroll_pages(&mut self, pages: i32) {
        let page = (self.rows as i32).max(1);
        self.scroll_with_cursor(pages.clamp(-10_000, 10_000).saturating_mul(page));
    }

    pub fn scroll_half_pages(&mut self, half_pages: i32) {
        let half = ((self.rows as i32) / 2).max(1);
        self.scroll_with_cursor(half_pages.clamp(-10_000, 10_000).saturating_mul(half));
    }

    pub fn apply_scrollback_action(&mut self, action: ScrollbackAction) -> Option<String> {
        match action {
            ScrollbackAction::Enter { scroll_page_up } => {
                self.enter_scrollback_mode(scroll_page_up);
                return None;
            }
            ScrollbackAction::Exit => {
                self.exit_scrollback_mode();
                return None;
            }
            _ => {}
        }

        if !self.in_scrollback_mode() {
            return None;
        }

        match action {
            ScrollbackAction::Enter { .. } | ScrollbackAction::Exit => unreachable!(),
            ScrollbackAction::Motion { motion, count } => {
                let count = count.clamp(1, 10_000);
                match motion {
                    ScrollbackMotion::ScreenTop => {
                        let disp = self.term.grid().display_offset() as i32;
                        let top = (-disp)
                            .clamp(self.term.topmost_line().0, self.term.bottommost_line().0);
                        let line = Line(top);
                        let col = self.first_non_blank_col(line);
                        self.term.vi_goto_point(Point::new(line, col));
                    }
                    ScrollbackMotion::ScreenMiddle => {
                        let disp = self.term.grid().display_offset() as i32;
                        let screen_lines = self.term.grid().screen_lines() as i32;
                        let mid = (-disp + (screen_lines - 1) / 2)
                            .clamp(self.term.topmost_line().0, self.term.bottommost_line().0);
                        let line = Line(mid);
                        let col = self.first_non_blank_col(line);
                        self.term.vi_goto_point(Point::new(line, col));
                    }
                    ScrollbackMotion::ScreenBottom => {
                        let disp = self.term.grid().display_offset() as i32;
                        let screen_lines = self.term.grid().screen_lines() as i32;
                        let bot = (-disp + screen_lines - 1)
                            .clamp(self.term.topmost_line().0, self.term.bottommost_line().0);
                        let line = Line(bot);
                        let col = self.first_non_blank_col(line);
                        self.term.vi_goto_point(Point::new(line, col));
                    }
                    ScrollbackMotion::Up => {
                        let cur = self.term.vi_mode_cursor.point;
                        let top = self.term.topmost_line().0;
                        let bot = self.term.bottommost_line().0;
                        let target = cur.line.0.saturating_sub(count as i32).clamp(top, bot);
                        let col = cur.column.min(self.term.last_column());
                        self.term.vi_goto_point(Point::new(Line(target), col));
                    }
                    ScrollbackMotion::Down => {
                        let cur = self.term.vi_mode_cursor.point;
                        let top = self.term.topmost_line().0;
                        let bot = self.term.bottommost_line().0;
                        let target = cur.line.0.saturating_add(count as i32).clamp(top, bot);
                        let col = cur.column.min(self.term.last_column());
                        self.term.vi_goto_point(Point::new(Line(target), col));
                    }
                    ScrollbackMotion::LineStart => self.term.vi_motion(ViMotion::First),
                    ScrollbackMotion::FirstNonBlank => self.term.vi_motion(ViMotion::FirstOccupied),
                    ScrollbackMotion::LineEnd => self.term.vi_motion(ViMotion::Last),
                    ScrollbackMotion::MatchingBracket => self.term.vi_motion(ViMotion::Bracket),
                    ScrollbackMotion::Left
                    | ScrollbackMotion::Right
                    | ScrollbackMotion::WordForward
                    | ScrollbackMotion::WordBackward
                    | ScrollbackMotion::WordEnd
                    | ScrollbackMotion::BigWordForward
                    | ScrollbackMotion::BigWordBackward
                    | ScrollbackMotion::BigWordEnd
                    | ScrollbackMotion::ParagraphUp
                    | ScrollbackMotion::ParagraphDown => {
                        let vm = match motion {
                            ScrollbackMotion::Left => ViMotion::Left,
                            ScrollbackMotion::Right => ViMotion::Right,
                            ScrollbackMotion::WordForward => ViMotion::SemanticRight,
                            ScrollbackMotion::WordBackward => ViMotion::SemanticLeft,
                            ScrollbackMotion::WordEnd => ViMotion::SemanticRightEnd,
                            ScrollbackMotion::BigWordForward => ViMotion::WordRight,
                            ScrollbackMotion::BigWordBackward => ViMotion::WordLeft,
                            ScrollbackMotion::BigWordEnd => ViMotion::WordRightEnd,
                            ScrollbackMotion::ParagraphUp => ViMotion::ParagraphUp,
                            ScrollbackMotion::ParagraphDown => ViMotion::ParagraphDown,
                            _ => unreachable!(),
                        };
                        for _ in 0..count {
                            self.term.vi_motion(vm);
                        }
                    }
                }
            }
            ScrollbackAction::ScrollPages(n) => self.scroll_pages(n),
            ScrollbackAction::ScrollHalfPages(n) => self.scroll_half_pages(n),
            ScrollbackAction::ScrollViewportLines(delta) => {
                self.term
                    .scroll_display(Scroll::Delta(delta.clamp(-100_000, 100_000)));
                let vp_top = -(self.term.grid().display_offset() as i32);
                let vp_bot = vp_top + self.term.bottommost_line().0;
                let cur_line = self.term.vi_mode_cursor.point.line.0;
                if cur_line < vp_top || cur_line > vp_bot {
                    self.term.vi_mode_cursor.point.line = Line(cur_line.clamp(vp_top, vp_bot));
                    let last_col = self.term.last_column();
                    self.term.vi_mode_cursor.point.column =
                        self.term.vi_mode_cursor.point.column.min(last_col);
                }
                self.sync_vi_selection();
            }
            ScrollbackAction::GotoHistoryTop => {
                self.term.scroll_display(Scroll::Top);
                let top = self.term.topmost_line();
                let col = self.first_non_blank_col(top);
                self.term.vi_goto_point(Point::new(top, col));
            }
            ScrollbackAction::GotoHistoryBottom => {
                self.term.scroll_display(Scroll::Bottom);
                let bot = self.term.bottommost_line();
                let col = self.first_non_blank_col(bot);
                self.term.vi_goto_point(Point::new(bot, col));
            }
            ScrollbackAction::GotoHistoryLine(n) => {
                let top = self.term.topmost_line().0;
                let bot = self.term.bottommost_line().0;
                let target = top
                    .saturating_add(n.saturating_sub(1).min(i32::MAX as u32) as i32)
                    .clamp(top, bot);
                let disp = self.term.grid().display_offset() as i32;
                let screen_lines = self.term.grid().screen_lines() as i32;
                if target < -disp || target >= (-disp + screen_lines) {
                    self.scroll_to_offset(target);
                }
                let line = Line(target);
                let col = self.first_non_blank_col(line);
                self.term.vi_goto_point(Point::new(line, col));
            }
            ScrollbackAction::GotoPoint { line_offset, col } => {
                let top = self.term.topmost_line().0;
                let bot = self.term.bottommost_line().0;
                let target_line = line_offset.clamp(top, bot);
                let disp = self.term.grid().display_offset() as i32;
                let screen_lines = self.term.grid().screen_lines() as i32;
                if target_line < -disp || target_line >= (-disp + screen_lines) {
                    self.scroll_to_offset(target_line);
                }
                let clamped_col = Column((col as usize).min(self.term.last_column().0));
                self.term
                    .vi_goto_point(Point::new(Line(target_line), clamped_col));
            }
            ScrollbackAction::GotoViewportPos { col, row } => {
                let disp = self.term.grid().display_offset() as i32;
                let top = self.term.topmost_line().0;
                let bot = self.term.bottommost_line().0;
                let target_line = (row as i32 - disp).clamp(top, bot);
                let clamped_col = Column((col as usize).min(self.term.last_column().0));
                self.term
                    .vi_goto_point(Point::new(Line(target_line), clamped_col));
            }
            ScrollbackAction::FindChar { kind, ch, count } => {
                let cur = self.term.vi_mode_cursor.point;
                let grid = self.term.grid();
                let line_cells = &grid[cur.line];
                let num_cols = grid.columns();
                let cur_col = cur.column.0;
                let count = count.clamp(1, 1000) as usize;
                let mut target_col: Option<usize> = None;
                match kind {
                    CharFindKind::Forward | CharFindKind::TillForward => {
                        let mut seen = 0usize;
                        for c in (cur_col + 1)..num_cols {
                            let cell = &line_cells[Column(c)];
                            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                                continue;
                            }
                            if cell.c == ch {
                                if kind == CharFindKind::TillForward
                                    && count == 1
                                    && c == cur_col + 1
                                {
                                    continue;
                                }
                                seen += 1;
                                if seen == count {
                                    let mut dest = if kind == CharFindKind::TillForward {
                                        c.saturating_sub(1)
                                    } else {
                                        c
                                    };
                                    if dest > 0
                                        && line_cells[Column(dest)]
                                            .flags
                                            .contains(Flags::WIDE_CHAR_SPACER)
                                    {
                                        dest -= 1;
                                    }
                                    if dest != cur_col {
                                        target_col = Some(dest);
                                    }
                                    break;
                                }
                            }
                        }
                    }
                    CharFindKind::Backward | CharFindKind::TillBackward => {
                        let mut seen = 0usize;
                        for c in (0..cur_col).rev() {
                            let cell = &line_cells[Column(c)];
                            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                                continue;
                            }
                            if cell.c == ch {
                                if kind == CharFindKind::TillBackward
                                    && count == 1
                                    && c + 1 == cur_col
                                {
                                    continue;
                                }
                                seen += 1;
                                if seen == count {
                                    let mut dest = if kind == CharFindKind::TillBackward {
                                        (c + 1).min(num_cols.saturating_sub(1))
                                    } else {
                                        c
                                    };
                                    if dest > 0
                                        && line_cells[Column(dest)]
                                            .flags
                                            .contains(Flags::WIDE_CHAR_SPACER)
                                    {
                                        dest = (dest + 1).min(num_cols.saturating_sub(1));
                                    }
                                    if dest != cur_col {
                                        target_col = Some(dest);
                                    }
                                    break;
                                }
                            }
                        }
                    }
                }
                if let Some(col) = target_col {
                    self.term.vi_mode_cursor.point.column = Column(col);
                    self.sync_vi_selection();
                }
            }
            ScrollbackAction::ToggleSelection(kind) => {
                let target_ty = match kind {
                    ScrollbackSelectionKind::Char => SelectionType::Simple,
                    ScrollbackSelectionKind::Line => SelectionType::Lines,
                    ScrollbackSelectionKind::Block => SelectionType::Block,
                };
                let cursor = self.term.vi_mode_cursor.point;
                match self.term.selection.as_mut() {
                    Some(sel) if sel.ty == target_ty => {
                        self.term.selection = None;
                    }
                    Some(sel) => {
                        sel.ty = target_ty;
                        sel.update(cursor, Side::Left);
                        sel.include_all();
                    }
                    None => {
                        let mut sel = Selection::new(target_ty, cursor, Side::Left);
                        sel.include_all();
                        self.term.selection = Some(sel);
                    }
                }
            }
            ScrollbackAction::ClearSelection => {
                self.term.selection = None;
            }
            ScrollbackAction::SwapSelectionAnchor => {
                let cursor = self.term.vi_mode_cursor.point;
                let (ty, range) = self
                    .term
                    .selection
                    .as_ref()
                    .and_then(|s| s.to_range(&self.term).map(|r| (s.ty, r)))?;
                let opposite = match ty {
                    SelectionType::Simple | SelectionType::Semantic => {
                        if range.start == cursor {
                            range.end
                        } else {
                            range.start
                        }
                    }
                    SelectionType::Lines => {
                        let target_line = if range.start.line == cursor.line {
                            range.end.line
                        } else {
                            range.start.line
                        };
                        Point::new(target_line, cursor.column)
                    }
                    SelectionType::Block => {
                        let target_line = if range.start.line == cursor.line {
                            range.end.line
                        } else {
                            range.start.line
                        };
                        let target_col = if range.start.column == cursor.column {
                            range.end.column
                        } else {
                            range.start.column
                        };
                        Point::new(target_line, target_col)
                    }
                };
                let mut sel = Selection::new(ty, cursor, Side::Left);
                sel.update(opposite, Side::Left);
                sel.include_all();
                self.term.selection = Some(sel);
                self.term.vi_goto_point(opposite);
            }
            ScrollbackAction::YankSelection => {
                let text = self.term.selection_to_string().filter(|s| !s.is_empty());
                self.exit_scrollback_mode();
                return text;
            }
            ScrollbackAction::YankLine => {
                let line = self.term.vi_mode_cursor.point.line;
                let start = self.term.line_search_left(Point::new(line, Column(0)));
                let end = self.term.line_search_right(Point::new(line, Column(0)));
                let raw = self.term.bounds_to_string(start, end);
                let trimmed = raw.trim_end_matches(['\n', ' ']).to_string();
                let text = (!trimmed.is_empty()).then_some(trimmed);
                self.exit_scrollback_mode();
                return text;
            }
        }
        None
    }

    pub fn scroll_to_offset(&mut self, target_line_offset: i32) {
        // Scroll so that `target_line_offset` (0 = live top, negative = history) is visible near middle.
        let half = (self.rows as i64) / 2;
        let desired_offset: i64 = if target_line_offset < 0 {
            (-(target_line_offset as i64) + half).clamp(0, i32::MAX as i64)
        } else {
            0
        };
        if self.in_scrollback_mode() {
            let cur = self.term.grid().display_offset() as i64;
            let delta = (desired_offset - cur).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
            if delta != 0 {
                self.term.scroll_display(Scroll::Delta(delta));
            }
        } else if !self.in_alt_screen() {
            self.scroll_display_offset = desired_offset.clamp(0, self.scrollback.len() as i64) as usize;
        }
    }

    pub fn extract_damage(&mut self, split_id: &SplitId, force_full: bool) -> Option<ServerMsg> {
        let in_vi = self.in_scrollback_mode();
        let display_offset = self.display_offset();
        let history_size = self.history_size();
        let screen_lines = self.term.grid().screen_lines();
        let num_cols = self.term.grid().columns();

        // Determine damaged lines first.
        let mut full = force_full || display_offset > 0 || in_vi;
        let mut partial_lines: Vec<(usize, usize, usize)> = Vec::new();
        if !full {
            match self.term.damage() {
                TermDamage::Full => {
                    full = true;
                }
                TermDamage::Partial(iter) => {
                    for bounds in iter {
                        partial_lines.push((bounds.line, bounds.left, bounds.right));
                    }
                }
            }
        }

        if !full && partial_lines.is_empty() {
            return None;
        }

        let (vt_cursor_point, vt_cursor_shape, sel_range) = {
            let renderable = self.term.renderable_content();
            (
                renderable.cursor.point,
                renderable.cursor.shape,
                renderable.selection,
            )
        };

        let mut dirty_cells = Vec::new();
        let grid = self.term.grid();

        if full {
            let topmost = if in_vi {
                grid.topmost_line().0
            } else {
                -(self.scrollback.len() as i32)
            };
            let bottommost = grid.bottommost_line().0;
            for row in 0..screen_lines {
                let line_idx = row as i32 - display_offset as i32;
                if line_idx < topmost || line_idx > bottommost {
                    continue;
                }
                if line_idx < 0 && !in_vi {
                    let offset_from_bottom = (-line_idx) as usize;
                    if let Some(line) = self.scrollback.get_line_from_end(offset_from_bottom) {
                        for (col, ch, attr) in line.iter_cells() {
                            if col >= num_cols {
                                break;
                            }
                            let fg = map_color(attr.fg);
                            let bg = map_color(attr.bg);
                            let flags = map_flags(attr.flags);
                            // clear_first resets the client SplitGrid to default blank cells.
                            if ch == ' '
                                && fg == CellColor::Default
                                && bg == CellColor::Default
                                && flags == 0
                            {
                                continue;
                            }
                            dirty_cells.push(DirtyCell {
                                col: col as u16,
                                row: row as u16,
                                ch,
                                fg,
                                bg,
                                flags,
                            });
                        }
                    }
                } else {
                    let grid_line = Line(line_idx);
                    let line_cells = &grid[grid_line];
                    for col in 0..num_cols {
                        let cell = &line_cells[Column(col)];
                        let mut flags = map_flags(cell.flags);
                        if let Some(sr) = sel_range {
                            let pt = Point::new(grid_line, Column(col));
                            if sr.contains(pt)
                                || (cell.flags.contains(Flags::WIDE_CHAR)
                                    && col + 1 < num_cols
                                    && sr.contains(Point::new(grid_line, Column(col + 1))))
                            {
                                flags |= FLAG_SELECTED;
                            }
                        }
                        let fg = map_color(cell.fg);
                        let bg = map_color(cell.bg);
                        if cell.c == ' '
                            && fg == CellColor::Default
                            && bg == CellColor::Default
                            && flags == 0
                        {
                            continue;
                        }
                        dirty_cells.push(DirtyCell {
                            col: col as u16,
                            row: row as u16,
                            ch: cell.c,
                            fg,
                            bg,
                            flags,
                        });
                    }
                }
            }
            if !in_vi && display_offset > 0 {
                self.scrollback.clear_cache();
            }
        } else {
            for (row, left, right) in partial_lines {
                if row >= screen_lines {
                    continue;
                }
                let grid_line = Line(row as i32);
                let line_cells = &grid[grid_line];
                let start = left.saturating_sub(1);
                let end = right.saturating_add(1).min(num_cols.saturating_sub(1));
                for col in start..=end {
                    let cell = &line_cells[Column(col)];
                    dirty_cells.push(DirtyCell {
                        col: col as u16,
                        row: row as u16,
                        ch: cell.c,
                        fg: map_color(cell.fg),
                        bg: map_color(cell.bg),
                        flags: map_flags(cell.flags),
                    });
                }
            }
        }

        let cursor_row_i32 = vt_cursor_point.line.0 + display_offset as i32;
        let cursor_visible = vt_cursor_shape != VtCursorShape::Hidden
            && cursor_row_i32 >= 0
            && cursor_row_i32 < screen_lines as i32;
        let cursor = CursorState {
            col: (vt_cursor_point.column.0 as u16).min(self.cols.saturating_sub(1)),
            row: cursor_row_i32.max(0) as u16,
            shape: map_cursor_shape(vt_cursor_shape),
            visible: cursor_visible,
        };

        self.term.reset_damage();

        Some(ServerMsg::GridDamage {
            split_id: split_id.clone(),
            cursor,
            dirty_cells,
            display_offset: display_offset.min(u32::MAX as usize) as u32,
            history_size: history_size.min(u32::MAX as usize) as u32,
            clear_first: full,
        })
    }

    pub fn extract_selection(
        &mut self,
        start_col: u16,
        start_row: i32,
        end_col: u16,
        end_row: i32,
    ) -> String {
        let in_vi = self.in_scrollback_mode() || self.pending_recompact;
        let num_cols = self.term.grid().columns();
        let topmost = if in_vi {
            self.term.grid().topmost_line().0
        } else {
            -(self.scrollback.len() as i32)
        };
        let bottommost = self.term.grid().bottommost_line().0;

        let (sr, sc, er, ec) = if (start_row, start_col) <= (end_row, end_col) {
            (start_row, start_col, end_row, end_col)
        } else {
            (end_row, end_col, start_row, start_col)
        };

        if er < topmost || sr > bottommost || num_cols == 0 {
            return String::new();
        }

        let clamped_sr = sr.max(topmost);
        let clamped_er = er.min(bottommost);
        let max_col = num_cols - 1;

        let mut out = String::new();
        for line_idx in clamped_sr..=clamped_er {
            if line_idx > clamped_sr {
                out.push('\n');
            }
            let c_start = if line_idx == sr {
                (sc as usize).min(max_col)
            } else {
                0
            };
            let c_end = if line_idx == er {
                (ec as usize).min(max_col)
            } else {
                max_col
            };
            if c_start > c_end {
                continue;
            }

            let mut line_str = String::new();
            if line_idx < 0 && !in_vi {
                if let Some(line) = self.scrollback.get_line_from_end((-line_idx) as usize) {
                    for (col, ch, attr) in line.iter_cells() {
                        if col > c_end {
                            break;
                        }
                        if col < c_start || attr.flags.contains(Flags::WIDE_CHAR_SPACER) {
                            continue;
                        }
                        line_str.push(ch);
                    }
                }
            } else {
                let line_cells = &self.term.grid()[Line(line_idx)];
                for col in c_start..=c_end {
                    let cell = &line_cells[Column(col)];
                    if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                        continue;
                    }
                    line_str.push(cell.c);
                }
            }
            out.push_str(line_str.trim_end());
        }
        if !in_vi {
            self.scrollback.clear_cache();
        }
        out
    }

    pub fn snapshot_scrollback(&self, max_lines: usize) -> ScrollbackSnapshot {
        if max_lines == 0 {
            return ScrollbackSnapshot {
                cols: self.cols,
                lines: Vec::new(),
            };
        }

        let in_vi = self.in_scrollback_mode() || self.pending_recompact;
        let grid = self.term.grid();
        let topmost = grid.topmost_line().0;
        let bottommost = grid.bottommost_line().0;
        let num_cols = grid.columns();

        // Find the last line with visible content (characters or non-default background/flags)
        // so trailing blank lines don't accumulate across archive/hydrate cycles.
        let mut last_content: Option<i32> = None;
        for l in (topmost..=bottommost).rev() {
            let row = &grid[Line(l)];
            let has_content = (0..num_cols).any(|c| {
                let cell = &row[Column(c)];
                cell.c != ' '
                    || cell.bg != Color::Named(NamedColor::Background)
                    || !cell.flags.is_empty()
            });
            if has_content {
                last_content = Some(l);
                break;
            }
        }

        let mut live_lines = if let Some(last_line) = last_content {
            let max_i32 = max_lines.min(i32::MAX as usize) as i32;
            let start_line = topmost.max(last_line.saturating_sub(max_i32).saturating_add(1));
            let mut lines = Vec::new();
            for l in start_line..=last_line {
                let row = &grid[Line(l)];
                let mut cells = Vec::with_capacity(num_cols);
                for c in 0..num_cols {
                    let cell = &row[Column(c)];
                    cells.push(SavedCell {
                        ch: cell.c,
                        fg: map_color(cell.fg),
                        bg: map_color(cell.bg),
                        flags: map_flags(cell.flags),
                    });
                }
                lines.push(SavedLine { cells });
            }
            lines
        } else {
            Vec::new()
        };

        if !in_vi && !self.scrollback.is_empty() && live_lines.len() < max_lines {
            let need = max_lines - live_lines.len();
            let total = self.scrollback.len();
            let start = total.saturating_sub(need);
            let mut lines = Vec::with_capacity(need.min(total) + live_lines.len());
            self.scrollback.for_each_range(start, total, |line| {
                let cells = line
                    .iter_cells()
                    .map(|(_, ch, attr)| SavedCell {
                        ch,
                        fg: map_color(attr.fg),
                        bg: map_color(attr.bg),
                        flags: map_flags(attr.flags),
                    })
                    .collect();
                lines.push(SavedLine { cells });
            });
            lines.append(&mut live_lines);
            return ScrollbackSnapshot {
                cols: self.cols,
                lines,
            };
        }

        ScrollbackSnapshot {
            cols: self.cols,
            lines: live_lines,
        }
    }

    pub fn hydrate_scrollback(&mut self, snapshot: &ScrollbackSnapshot) {
        let bytes = snapshot.to_ansi_bytes();
        if bytes.is_empty() {
            return;
        }
        let orig_cols = self.cols;
        let orig_rows = self.rows;
        let replay_cols = snapshot.cols.max(1);
        if replay_cols != orig_cols {
            self.resize(replay_cols, orig_rows);
        }
        self.advance_bytes(&bytes);
        let _ = self.listener.drain();
        if self.cols != orig_cols || self.rows != orig_rows {
            self.resize(orig_cols, orig_rows);
        }
    }

    pub fn search_scrollback(&mut self, query: &str) -> Vec<SearchHit> {
        self.search_scrollback_with_mode(query, SearchMode::Plain)
            .unwrap_or_default()
    }

    pub fn search_scrollback_with_mode(
        &mut self,
        query: &str,
        mode: SearchMode,
    ) -> Result<Vec<SearchHit>, String> {
        let in_vi = self.in_scrollback_mode() || self.pending_recompact;
        let topmost = if in_vi {
            self.term.grid().topmost_line().0
        } else {
            -(self.scrollback.len() as i32)
        };
        let bottommost = self.term.grid().bottommost_line().0;
        let res = match mode {
            SearchMode::Plain => Ok(self.search_plain_range(query, topmost, bottommost)),
            SearchMode::Regex => self.search_regex_range(query, topmost, bottommost),
            SearchMode::Preset(preset) => {
                Ok(self.search_preset_range(preset, query, topmost, bottommost))
            }
        };
        if !self.in_scrollback_mode() {
            self.scrollback.clear_cache();
        }
        res
    }

    /// Searches ONLY the currently visible viewport rows (`Plain`, `Regex`, or `Preset`)
    /// without inspecting scrollback history outside the visible viewport. Works both when at
    /// the bottom (`display_offset == 0`, zero scrollback decompression) and when scrolled up
    /// (via `ScrollViewport` or inside vi scrollback mode).
    pub fn search_visible_screen_with_mode(
        &mut self,
        query: &str,
        mode: SearchMode,
    ) -> Result<Vec<SearchHit>, String> {
        let screen_lines = self.term.grid().screen_lines() as i32;
        if screen_lines <= 0 {
            return Ok(Vec::new());
        }
        let in_vi = self.in_scrollback_mode() || self.pending_recompact;
        let history_topmost = if in_vi {
            self.term.grid().topmost_line().0
        } else {
            -(self.scrollback.len() as i32)
        };
        let bottommost = self.term.grid().bottommost_line().0;
        let vp_top = (-(self.display_offset() as i32)).max(history_topmost);
        let vp_bot = (vp_top + screen_lines - 1).min(bottommost);
        let res = match mode {
            SearchMode::Plain => Ok(self.search_plain_range(query, vp_top, vp_bot)),
            SearchMode::Regex => self.search_regex_range(query, vp_top, vp_bot),
            SearchMode::Preset(preset) => {
                Ok(self.search_preset_range(preset, query, vp_top, vp_bot))
            }
        };
        if !self.in_scrollback_mode() && vp_top < 0 {
            self.scrollback.clear_cache();
        }
        res
    }

    /// Case-insensitive plain-text search over the currently visible screen rows only.
    /// Returns `(row, start_col, end_col, preview, matched_text)` in top-to-bottom order
    /// (at most one hit per row, capped at `max_hits`).
    /// When `display_offset == 0`, reads only `self.term.grid()` with zero scrollback decompression.
    pub fn search_visible_screen(
        &mut self,
        query: &str,
        max_hits: usize,
    ) -> Vec<(u16, u16, u16, String, String)> {
        if query.is_empty() || max_hits == 0 {
            return Vec::new();
        }
        let needle = query.to_lowercase();
        let in_vi = self.in_scrollback_mode() || self.pending_recompact;
        let num_cols = self.term.grid().columns();
        let screen_lines = self.term.grid().screen_lines() as i32;
        let start_l = -(self.display_offset() as i32);
        let end_l = start_l + screen_lines;
        let mut hits = Vec::new();
        let mut line_chars: Vec<(char, u16, bool)> = Vec::with_capacity(num_cols);

        for (row_idx, l) in (start_l..end_l).enumerate() {
            Self::read_row_chars(
                &self.term,
                &mut self.scrollback,
                in_vi,
                l,
                num_cols,
                &mut line_chars,
            );
            while line_chars.last().is_some_and(|(ch, _, _)| ch.is_whitespace()) {
                line_chars.pop();
            }
            if line_chars.is_empty() {
                continue;
            }

            let trimmed: String = line_chars.iter().map(|(ch, _, _)| *ch).collect();
            let mut lower = String::with_capacity(trimmed.len());
            let mut char_cols: Vec<(usize, u16, bool, usize)> = Vec::with_capacity(line_chars.len());
            let mut orig_byte_offsets: Vec<usize> = Vec::with_capacity(line_chars.len() + 1);
            let mut cur_orig = 0usize;
            for (idx, &(ch, col, is_wide)) in line_chars.iter().enumerate() {
                orig_byte_offsets.push(cur_orig);
                cur_orig += ch.len_utf8();
                for lc in ch.to_lowercase() {
                    let byte_idx = lower.len();
                    lower.push(lc);
                    char_cols.push((byte_idx, col, is_wide, idx));
                }
            }
            orig_byte_offsets.push(cur_orig);

            if let Some(byte_pos) = lower.find(&needle) {
                let end_byte = byte_pos + needle.len();
                let start_idx = char_cols
                    .binary_search_by_key(&byte_pos, |&(b, _, _, _)| b)
                    .unwrap_or_else(|i| i.saturating_sub(1));
                let end_idx = char_cols
                    .partition_point(|&(b, _, _, _)| b < end_byte)
                    .saturating_sub(1);

                let (start_col, orig_start_ci) = char_cols
                    .get(start_idx)
                    .map(|&(_, c, _, ci)| (c, ci))
                    .unwrap_or((0, 0));
                let (end_col, orig_end_ci) = char_cols
                    .get(end_idx)
                    .map(|&(_, c, wide, ci)| (c.saturating_add(if wide { 2 } else { 1 }), ci))
                    .unwrap_or_else(|| (start_col.saturating_add(1), orig_start_ci));

                let orig_b0 = orig_byte_offsets.get(orig_start_ci).copied().unwrap_or(0);
                let orig_b1 = orig_byte_offsets
                    .get(orig_end_ci + 1)
                    .copied()
                    .unwrap_or(trimmed.len());
                let matched_text = trimmed.get(orig_b0..orig_b1).unwrap_or("").to_string();

                let preview = window_preview_around_match(&trimmed, orig_start_ci, MAX_PREVIEW_CHARS);
                hits.push((row_idx as u16, start_col, end_col, preview, matched_text));
                if hits.len() >= max_hits {
                    break;
                }
            }
        }

        if !self.in_scrollback_mode() && start_l < 0 {
            self.scrollback.clear_cache();
        }
        hits
    }

    fn read_row_chars(
        term: &Term<TermulEventListener>,
        scrollback: &mut CompactScrollback,
        in_vi: bool,
        line_idx: i32,
        num_cols: usize,
        out: &mut Vec<(char, u16, bool)>,
    ) {
        out.clear();
        if line_idx < 0 && !in_vi {
            if let Some(line) = scrollback.get_line_from_end((-line_idx) as usize) {
                for (c, ch, attr) in line.iter_cells() {
                    if c >= num_cols {
                        break;
                    }
                    if attr.flags.contains(Flags::WIDE_CHAR_SPACER) {
                        continue;
                    }
                    out.push((ch, c as u16, attr.flags.contains(Flags::WIDE_CHAR)));
                }
            }
        } else {
            let row = &term.grid()[Line(line_idx)];
            for c in 0..num_cols {
                let cell = &row[Column(c)];
                if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    continue;
                }
                out.push((cell.c, c as u16, cell.flags.contains(Flags::WIDE_CHAR)));
            }
        }
    }

    fn search_plain_range(
        &mut self,
        query: &str,
        topmost: i32,
        bottommost: i32,
    ) -> Vec<SearchHit> {
        if query.is_empty() || topmost > bottommost {
            return Vec::new();
        }
        let needle = query.to_lowercase();
        let in_vi = self.in_scrollback_mode() || self.pending_recompact;
        let num_cols = self.term.grid().columns();
        let mut hits = Vec::new();
        let mut line_chars: Vec<(char, u16, bool)> = Vec::with_capacity(num_cols);

        // Scan newest-to-oldest so capping at MAX_SEARCH_HITS preserves the most recent matches,
        // then reverse to return matches in chronological (oldest -> newest) order.
        'lines: for l in (topmost..=bottommost).rev() {
            Self::read_row_chars(
                &self.term,
                &mut self.scrollback,
                in_vi,
                l,
                num_cols,
                &mut line_chars,
            );

            // Trim trailing spaces while preserving original column indices.
            while line_chars.last().is_some_and(|(ch, _, _)| ch.is_whitespace()) {
                line_chars.pop();
            }
            if line_chars.is_empty() {
                continue;
            }

            let trimmed: String = line_chars.iter().map(|(ch, _, _)| *ch).collect();

            // Build lowercased string alongside a byte-offset -> (col, is_wide, orig_char_idx) map
            // so Unicode case-folding expansions (e.g. 'İ' -> "i\u{0307}") stay column-accurate.
            let mut lower = String::with_capacity(trimmed.len());
            let mut char_cols: Vec<(usize, u16, bool, usize)> = Vec::with_capacity(line_chars.len());
            let mut orig_byte_offsets: Vec<usize> = Vec::with_capacity(line_chars.len() + 1);
            let mut cur_orig = 0usize;
            for (idx, &(ch, col, is_wide)) in line_chars.iter().enumerate() {
                orig_byte_offsets.push(cur_orig);
                cur_orig += ch.len_utf8();
                for lc in ch.to_lowercase() {
                    let byte_idx = lower.len();
                    lower.push(lc);
                    char_cols.push((byte_idx, col, is_wide, idx));
                }
            }
            orig_byte_offsets.push(cur_orig);

            let mut line_hits = Vec::new();
            let mut search_from = 0usize;
            while let Some(byte_pos) = lower[search_from..].find(&needle) {
                let abs_byte = search_from + byte_pos;
                let end_byte = abs_byte + needle.len();

                let start_idx = char_cols
                    .binary_search_by_key(&abs_byte, |&(b, _, _, _)| b)
                    .unwrap_or_else(|i| i.saturating_sub(1));
                let end_idx = char_cols
                    .partition_point(|&(b, _, _, _)| b < end_byte)
                    .saturating_sub(1);

                let (start_col, orig_start_ci) = char_cols
                    .get(start_idx)
                    .map(|&(_, c, _, ci)| (c, ci))
                    .unwrap_or((0, 0));
                let (end_col, orig_end_ci) = char_cols
                    .get(end_idx)
                    .map(|&(_, c, wide, ci)| (c.saturating_add(if wide { 2 } else { 1 }), ci))
                    .unwrap_or_else(|| (start_col.saturating_add(1), orig_start_ci));

                let orig_b0 = orig_byte_offsets.get(orig_start_ci).copied().unwrap_or(0);
                let orig_b1 = orig_byte_offsets
                    .get(orig_end_ci + 1)
                    .copied()
                    .unwrap_or(trimmed.len());
                let matched_text = trimmed.get(orig_b0..orig_b1).unwrap_or("").to_string();

                line_hits.push(SearchHit {
                    line_offset: l,
                    start_col,
                    end_col,
                    preview: truncate_preview(&trimmed, MAX_PREVIEW_CHARS),
                    matched_text,
                });

                search_from = end_byte.max(abs_byte + 1);
                if search_from >= lower.len() {
                    break;
                }
            }

            // Push hits on this line in reverse so overall reverse puts them left-to-right.
            for hit in line_hits.into_iter().rev() {
                hits.push(hit);
                if hits.len() >= MAX_SEARCH_HITS {
                    break 'lines;
                }
            }
        }

        hits.reverse();
        hits
    }

    fn search_regex_range(
        &mut self,
        query: &str,
        topmost: i32,
        bottommost: i32,
    ) -> Result<Vec<SearchHit>, String> {
        if query.is_empty() || topmost > bottommost {
            return Ok(Vec::new());
        }
        let case_insensitive = !query.chars().any(|c| c.is_uppercase());
        let re = compile_regex(query, case_insensitive)?;
        Ok(self.search_with_regex_range(&re, None, false, topmost, bottommost))
    }

    fn search_preset_range(
        &mut self,
        preset: SearchPreset,
        query: &str,
        topmost: i32,
        bottommost: i32,
    ) -> Vec<SearchHit> {
        if topmost > bottommost {
            return Vec::new();
        }
        let re = preset_regex(preset);
        let filter_lower = (!query.trim().is_empty()).then(|| query.trim().to_lowercase());
        self.search_with_regex_range(
            re,
            filter_lower.as_deref(),
            matches!(preset, SearchPreset::Url),
            topmost,
            bottommost,
        )
    }

    fn search_with_regex_range(
        &mut self,
        re: &Regex,
        filter_lower: Option<&str>,
        trim_url_punct: bool,
        topmost: i32,
        bottommost: i32,
    ) -> Vec<SearchHit> {
        if topmost > bottommost {
            return Vec::new();
        }
        let in_vi = self.in_scrollback_mode() || self.pending_recompact;
        let num_cols = self.term.grid().columns();
        let mut hits = Vec::new();
        let mut line_chars: Vec<(char, u16, bool)> = Vec::with_capacity(num_cols);

        'lines: for l in (topmost..=bottommost).rev() {
            Self::read_row_chars(
                &self.term,
                &mut self.scrollback,
                in_vi,
                l,
                num_cols,
                &mut line_chars,
            );
            while line_chars.last().is_some_and(|(ch, _, _)| ch.is_whitespace()) {
                line_chars.pop();
            }
            if line_chars.is_empty() {
                continue;
            }

            let mut trimmed = String::with_capacity(line_chars.len());
            let mut char_cols: Vec<(usize, u16, bool)> = Vec::with_capacity(line_chars.len());
            for &(ch, col, is_wide) in &line_chars {
                let byte_idx = trimmed.len();
                trimmed.push(ch);
                char_cols.push((byte_idx, col, is_wide));
            }

            let mut line_hits = Vec::new();
            for m in re.find_iter(trimmed.as_str()) {
                let abs_byte = m.start();
                let mut end_byte = m.end();
                if end_byte <= abs_byte {
                    continue;
                }
                if trim_url_punct {
                    let slice = &trimmed[abs_byte..end_byte];
                    let clean = trim_trailing_url_punct(slice);
                    end_byte = abs_byte + clean.len();
                    if end_byte <= abs_byte {
                        continue;
                    }
                }
                let matched_text = trimmed[abs_byte..end_byte].to_string();
                if let Some(f) = filter_lower {
                    if !matched_text.to_lowercase().contains(f) {
                        continue;
                    }
                }

                let start_idx = char_cols
                    .binary_search_by_key(&abs_byte, |&(b, _, _)| b)
                    .unwrap_or_else(|i| i.saturating_sub(1));
                let end_idx = char_cols
                    .partition_point(|&(b, _, _)| b < end_byte)
                    .saturating_sub(1);

                let start_col = char_cols.get(start_idx).map(|&(_, c, _)| c).unwrap_or(0);
                let end_col = char_cols
                    .get(end_idx)
                    .map(|&(_, c, wide)| c.saturating_add(if wide { 2 } else { 1 }))
                    .unwrap_or_else(|| start_col.saturating_add(1));

                line_hits.push(SearchHit {
                    line_offset: l,
                    start_col,
                    end_col,
                    preview: truncate_preview(&trimmed, MAX_PREVIEW_CHARS),
                    matched_text,
                });
            }

            for hit in line_hits.into_iter().rev() {
                hits.push(hit);
                if hits.len() >= MAX_SEARCH_HITS {
                    break 'lines;
                }
            }
        }

        hits.reverse();
        hits
    }

    /// Extracts file paths and URLs from the most recent `max_lines` logical lines (newest-first,
    /// joining soft-wrapped grid rows) for the interactive `PathPicker` overlay.
    pub fn extract_pane_items(&mut self, cwd: &Path, max_lines: usize) -> Vec<ExtractedItem> {
        const MAX_EXTRACTED_ITEMS: usize = 200;

        let url_re = preset_regex(SearchPreset::Url);
        let path_re = preset_regex(SearchPreset::FilePath);
        let bare_file_re = bare_file_regex();

        let in_vi = self.in_scrollback_mode() || self.pending_recompact;
        let num_cols = self.term.grid().columns();
        if num_cols == 0 {
            return Vec::new();
        }
        let topmost = if in_vi {
            self.term.grid().topmost_line().0
        } else {
            -(self.scrollback.len() as i32)
        };
        let bottommost = self.term.grid().bottommost_line().0;

        let start_row = topmost.max(bottommost.saturating_sub(max_lines.min(i32::MAX as usize) as i32));
        let mut logical_lines: Vec<String> = Vec::new();
        let mut current = String::new();
        let mut row_text = String::with_capacity(num_cols);
        let mut continuing_wrap = false;

        for l in start_row..=bottommost {
            row_text.clear();
            let last_cell_wrapped = if l < 0 && !in_vi {
                if let Some(line) = self.scrollback.get_line_from_end((-l) as usize) {
                    let wrapped = line.is_wrapped();
                    for (c, ch, attr) in line.iter_cells() {
                        if c >= num_cols {
                            break;
                        }
                        if attr.flags.contains(Flags::WIDE_CHAR_SPACER) {
                            continue;
                        }
                        row_text.push(ch);
                    }
                    wrapped
                } else {
                    false
                }
            } else {
                let row = &self.term.grid()[Line(l)];
                let wrapped = row[Column(num_cols - 1)]
                    .flags
                    .contains(Flags::WRAPLINE);
                for c in 0..num_cols {
                    let cell = &row[Column(c)];
                    if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                        continue;
                    }
                    row_text.push(cell.c);
                }
                wrapped
            };
            if last_cell_wrapped {
                if !continuing_wrap {
                    current.clear();
                }
                current.push_str(&row_text);
                continuing_wrap = true;
            } else {
                let trimmed_row = row_text.trim_end();
                if continuing_wrap {
                    current.push_str(trimmed_row);
                    if !current.trim().is_empty() {
                        logical_lines.push(std::mem::take(&mut current));
                    } else {
                        current.clear();
                    }
                    continuing_wrap = false;
                } else if !trimmed_row.trim().is_empty() {
                    logical_lines.push(trimmed_row.to_string());
                }
            }
        }
        if continuing_wrap && !current.trim().is_empty() {
            logical_lines.push(current);
        }
        if !in_vi {
            self.scrollback.clear_cache();
        }

        let mut seen: HashSet<(bool, String)> = HashSet::new();
        let mut out: Vec<ExtractedItem> = Vec::new();
        let home_dir = ccore::host_info::home_dir();

        for line in logical_lines.into_iter().rev() {
            let ctx = truncate_preview(line.trim(), 100);
            let mut url_ranges: Vec<(usize, usize)> = Vec::new();

            // 1. URLs
            for m in url_re.find_iter(line.as_str()) {
                let raw = trim_trailing_url_punct(&line[m.start()..m.end()]);
                if raw.is_empty() {
                    continue;
                }
                url_ranges.push((m.start(), m.start() + raw.len()));
                let target = if raw.starts_with("www.") {
                    format!("https://{raw}")
                } else {
                    raw.to_string()
                };
                if seen.insert((true, raw.to_string())) {
                    out.push(ExtractedItem {
                        kind: ExtractedItemKind::Url,
                        display: raw.to_string(),
                        target,
                        line: None,
                        exists: true,
                        context: ctx.clone(),
                    });
                    if out.len() >= MAX_EXTRACTED_ITEMS {
                        return out;
                    }
                }
            }

            let overlaps_url = |s: usize, e: usize| -> bool {
                url_ranges.iter().any(|&(us, ue)| s < ue && us < e)
            };

            // 2. Slash-containing paths (optionally with :line[:col])
            for m in path_re.find_iter(line.as_str()) {
                if overlaps_url(m.start(), m.end()) {
                    continue;
                }
                let raw = line[m.start()..m.end()]
                    .trim_matches(|c: char| matches!(c, '\'' | '"' | '`' | '(' | ')' | '[' | ']' | '<' | '>' | ',' | ';'));
                if raw.is_empty() {
                    continue;
                }
                if let Some(item) = build_file_item(raw, cwd, home_dir.as_deref(), &ctx, false) {
                    if seen.insert((false, item.display.clone())) {
                        out.push(item);
                        if out.len() >= MAX_EXTRACTED_ITEMS {
                            return out;
                        }
                    }
                }
            }

            // 3. Bare filenames (only included when they actually exist in `cwd`)
            for m in bare_file_re.find_iter(line.as_str()) {
                if overlaps_url(m.start(), m.end()) {
                    continue;
                }
                let raw = &line[m.start()..m.end()];
                if let Some(item) = build_file_item(raw, cwd, home_dir.as_deref(), &ctx, true) {
                    if seen.insert((false, item.display.clone())) {
                        out.push(item);
                        if out.len() >= MAX_EXTRACTED_ITEMS {
                            return out;
                        }
                    }
                }
            }
        }

        out
    }
}

fn preset_regex(preset: SearchPreset) -> &'static Regex {
    static URL_RE: OnceLock<Regex> = OnceLock::new();
    static PATH_RE: OnceLock<Regex> = OnceLock::new();
    static HASH_RE: OnceLock<Regex> = OnceLock::new();
    static IP_RE: OnceLock<Regex> = OnceLock::new();
    static DIGIT_RE: OnceLock<Regex> = OnceLock::new();

    match preset {
        SearchPreset::Url => URL_RE.get_or_init(|| {
            compile_regex(r#"https?://[^\s<>"'\]\)\}]+|www\.[^\s<>"'\]\)\}]+"#, false)
                .expect("url regex")
        }),
        SearchPreset::FilePath => PATH_RE.get_or_init(|| {
            compile_regex(
                r#"(?:~|\.\.?|/)?(?:[A-Za-z0-9._-]+/)+[A-Za-z0-9._-]+(?::\d+(?::\d+)?)?"#,
                false,
            )
            .expect("path regex")
        }),
        SearchPreset::GitHash => HASH_RE.get_or_init(|| {
            compile_regex(r"\b[0-9a-f]{7,40}\b", false).expect("git hash regex")
        }),
        SearchPreset::IpAddress => IP_RE.get_or_init(|| {
            compile_regex(r"\b(?:\d{1,3}\.){3}\d{1,3}(?::\d+)?\b", false).expect("ip regex")
        }),
        SearchPreset::Digit => {
            DIGIT_RE.get_or_init(|| compile_regex(r"\b\d{4,}\b", false).expect("digit regex"))
        }
    }
}

fn bare_file_regex() -> &'static Regex {
    static BARE_FILE_RE: OnceLock<Regex> = OnceLock::new();
    BARE_FILE_RE.get_or_init(|| {
        compile_regex(
            r#"\b[A-Za-z0-9_-]+\.[A-Za-z0-9]{1,10}(?::\d+(?::\d+)?)?\b"#,
            false,
        )
        .expect("bare file regex")
    })
}

fn compile_regex(pattern: &str, case_insensitive: bool) -> Result<Regex, String> {
    Regex::builder()
        .configure(RegexMetaConfig::new().nfa_size_limit(Some(2 * 1024 * 1024)))
        .syntax(RegexSyntaxConfig::new().case_insensitive(case_insensitive))
        .build(pattern)
        .map_err(|e| e.to_string())
}

fn trim_trailing_url_punct(s: &str) -> &str {
    let mut out = s;
    while let Some(last) = out.chars().next_back() {
        let strip = match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '"' => true,
            ')' => out.chars().filter(|&c| c == ')').count() > out.chars().filter(|&c| c == '(').count(),
            ']' => out.chars().filter(|&c| c == ']').count() > out.chars().filter(|&c| c == '[').count(),
            '}' => out.chars().filter(|&c| c == '}').count() > out.chars().filter(|&c| c == '{').count(),
            _ => false,
        };
        if strip {
            out = &out[..out.len() - last.len_utf8()];
        } else {
            break;
        }
    }
    out
}

fn split_path_and_line(raw: &str) -> (&str, Option<u32>) {
    // Handle `path:line:col` or `path:line`
    if let Some((head, tail)) = raw.rsplit_once(':') {
        if let Ok(num) = tail.parse::<u32>() {
            if let Some((head2, tail2)) = head.rsplit_once(':') {
                if let Ok(line_num) = tail2.parse::<u32>() {
                    return (head2, Some(line_num));
                }
            }
            return (head, Some(num));
        }
    }
    (raw, None)
}

fn build_file_item(
    raw: &str,
    cwd: &Path,
    home_dir: Option<&Path>,
    context: &str,
    require_exists: bool,
) -> Option<ExtractedItem> {
    let (base, line) = split_path_and_line(raw);
    if base.is_empty() {
        return None;
    }
    let resolved = if let Some(rest) = base.strip_prefix("~/") {
        home_dir.map(|h| h.join(rest)).unwrap_or_else(|| PathBuf::from(base))
    } else if base.starts_with('/') {
        PathBuf::from(base)
    } else {
        cwd.join(base)
    };
    let exists = ccore::host_info::path_exists_metadata_only(&resolved);
    if require_exists && !exists {
        return None;
    }
    Some(ExtractedItem {
        kind: ExtractedItemKind::FilePath,
        display: raw.to_string(),
        target: resolved.to_string_lossy().into_owned(),
        line,
        exists,
        context: context.to_string(),
    })
}

fn truncate_preview(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{truncated}…")
    } else {
        truncated
    }
}

fn window_preview_around_match(s: &str, match_char_idx: usize, max_chars: usize) -> String {
    let total_chars = s.chars().count();
    if total_chars <= max_chars || match_char_idx <= 36 {
        return truncate_preview(s, max_chars);
    }
    let start_char = match_char_idx.saturating_sub(12);
    let budget = max_chars.saturating_sub(1);
    let mut iter = s.chars().skip(start_char);
    let slice: String = iter.by_ref().take(budget).collect();
    if iter.next().is_some() {
        format!("…{slice}…")
    } else {
        format!("…{slice}")
    }
}

fn map_color(color: Color) -> CellColor {
    match color {
        Color::Named(named) => match named {
            NamedColor::Black | NamedColor::DimBlack => CellColor::Indexed(0),
            NamedColor::Red | NamedColor::DimRed => CellColor::Indexed(1),
            NamedColor::Green | NamedColor::DimGreen => CellColor::Indexed(2),
            NamedColor::Yellow | NamedColor::DimYellow => CellColor::Indexed(3),
            NamedColor::Blue | NamedColor::DimBlue => CellColor::Indexed(4),
            NamedColor::Magenta | NamedColor::DimMagenta => CellColor::Indexed(5),
            NamedColor::Cyan | NamedColor::DimCyan => CellColor::Indexed(6),
            NamedColor::White | NamedColor::DimWhite => CellColor::Indexed(7),
            NamedColor::BrightBlack => CellColor::Indexed(8),
            NamedColor::BrightRed => CellColor::Indexed(9),
            NamedColor::BrightGreen => CellColor::Indexed(10),
            NamedColor::BrightYellow => CellColor::Indexed(11),
            NamedColor::BrightBlue => CellColor::Indexed(12),
            NamedColor::BrightMagenta => CellColor::Indexed(13),
            NamedColor::BrightCyan => CellColor::Indexed(14),
            NamedColor::BrightWhite => CellColor::Indexed(15),
            NamedColor::Foreground
            | NamedColor::Background
            | NamedColor::Cursor
            | NamedColor::BrightForeground
            | NamedColor::DimForeground => CellColor::Default,
        },
        Color::Indexed(idx) => CellColor::Indexed(idx),
        Color::Spec(rgb) => CellColor::Rgb(rgb.r, rgb.g, rgb.b),
    }
}

fn map_flags(flags: Flags) -> u16 {
    let mut out = 0u16;
    if flags.contains(Flags::BOLD) {
        out |= FLAG_BOLD;
    }
    if flags.contains(Flags::ITALIC) {
        out |= FLAG_ITALIC;
    }
    if flags.intersects(Flags::ALL_UNDERLINES) {
        out |= FLAG_UNDERLINE;
    }
    if flags.contains(Flags::DIM) {
        out |= FLAG_DIM;
    }
    if flags.contains(Flags::INVERSE) {
        out |= FLAG_INVERSE;
    }
    if flags.contains(Flags::STRIKEOUT) {
        out |= FLAG_STRIKETHROUGH;
    }
    if flags.contains(Flags::WIDE_CHAR) {
        out |= FLAG_WIDE_CHAR;
    }
    if flags.contains(Flags::WIDE_CHAR_SPACER) {
        out |= FLAG_WIDE_CHAR_SPACER;
    }
    out
}

fn map_cursor_shape(shape: VtCursorShape) -> CursorShape {
    match shape {
        VtCursorShape::Block | VtCursorShape::HollowBlock => CursorShape::Block,
        VtCursorShape::Underline => CursorShape::Underline,
        VtCursorShape::Beam => CursorShape::Beam,
        VtCursorShape::Hidden => CursorShape::Hidden,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc7_streaming_and_hostname_validation() {
        let mut scanner = Osc7Scanner::default();
        assert_eq!(scanner.feed(b"hello \x1b]7;file://local"), None);
        let p = scanner.feed(b"host/Users/me/my%20repo\x07world");
        assert_eq!(p, Some(PathBuf::from("/Users/me/my repo")));

        let p2 = scanner.feed(b"\x1b]7;file:///tmp\x1b\\");
        assert_eq!(p2, Some(PathBuf::from("/tmp")));

        // Remote SSH hostname must be ignored so local CWD is not overwritten.
        let remote = scanner.feed(b"\x1b]7;file://prod-server-99.example.com/var/log\x07");
        assert_eq!(remote, None);

        // NUL byte in percent-encoded path must be rejected.
        let nul = scanner.feed(b"\x1b]7;file://localhost/tmp/bad%00path\x07");
        assert_eq!(nul, None);
    }

    #[test]
    fn scrollback_snapshot_hydrate_and_search() {
        let mut vt = VtSplit::new(40, 5, 100);
        for i in 0..20 {
            vt.process_bytes(format!("line_{i:02} hello world\r\n").as_bytes());
        }
        let hits = vt.search_scrollback("line_03");
        assert_eq!(hits.len(), 1);
        assert!(hits[0].line_offset < 0);

        let snap = vt.snapshot_scrollback(100);
        let mut vt2 = VtSplit::new(40, 5, 100);
        vt2.hydrate_scrollback(&snap);
        let hits2 = vt2.search_scrollback("line_03");
        assert_eq!(hits2.len(), 1);
    }

    #[test]
    fn named_color_mapping_does_not_truncate_u16() {
        assert_eq!(map_color(Color::Named(NamedColor::Foreground)), CellColor::Default);
        assert_eq!(map_color(Color::Named(NamedColor::Background)), CellColor::Default);
        assert_eq!(map_color(Color::Named(NamedColor::Cursor)), CellColor::Default);
        assert_eq!(map_color(Color::Named(NamedColor::BrightForeground)), CellColor::Default);
        assert_eq!(map_color(Color::Named(NamedColor::DimForeground)), CellColor::Default);
        assert_eq!(map_color(Color::Named(NamedColor::DimRed)), CellColor::Indexed(1));
        assert_eq!(map_color(Color::Named(NamedColor::DimWhite)), CellColor::Indexed(7));
        assert_eq!(map_color(Color::Named(NamedColor::BrightBlue)), CellColor::Indexed(12));
    }

    #[test]
    fn search_scrollback_caps_hits_and_handles_unicode_and_wide_chars() {
        let mut vt = VtSplit::new(80, 10, 5000);
        for _ in 0..500 {
            vt.process_bytes(b"a a a a a a a a a a\r\n");
        }
        let hits = vt.search_scrollback("a");
        assert_eq!(hits.len(), MAX_SEARCH_HITS);

        let mut vt_uni = VtSplit::new(40, 5, 100);
        // 'İ' expands to 2 chars under to_lowercase(), and '漢' is 2 cells wide.
        vt_uni.process_bytes("İfoo漢\r\n".as_bytes());
        let h_foo = vt_uni.search_scrollback("foo");
        assert_eq!(h_foo.len(), 1);
        assert_eq!(h_foo[0].start_col, 1);
        assert_eq!(h_foo[0].end_col, 4);

        let h_wide = vt_uni.search_scrollback("漢");
        assert_eq!(h_wide.len(), 1);
        assert_eq!(h_wide[0].start_col, 4);
        assert_eq!(h_wide[0].end_col, 6);
    }

    #[test]
    fn scroll_to_offset_handles_i32_min_and_alt_screen_detection() {
        let mut vt = VtSplit::new(40, 5, 100);
        vt.scroll_to_offset(i32::MIN);
        assert!(!vt.in_alt_screen());
        vt.process_bytes(b"\x1b[?1049h");
        assert!(vt.in_alt_screen());
        vt.process_bytes(b"\x1b[?1049l");
        assert!(!vt.in_alt_screen());
    }

    #[test]
    fn bracketed_paste_mouse_mode_and_scroll_bottom() {
        let mut vt = VtSplit::new(40, 5, 100);
        assert!(!vt.bracketed_paste_enabled());
        assert_eq!(vt.mouse_mode(), MouseMode::None);

        vt.process_bytes(b"\x1b[?2004h");
        assert!(vt.bracketed_paste_enabled());
        vt.process_bytes(b"\x1b[?2004l");
        assert!(!vt.bracketed_paste_enabled());

        let ev = vt.process_bytes(b"\x1b[?1000h\x1b[?1006h");
        assert!(ev.mouse_mode_changed);
        assert_eq!(vt.mouse_mode(), MouseMode::Sgr);

        let ev2 = vt.process_bytes(b"\x1b[?1000l");
        assert!(ev2.mouse_mode_changed);
        assert_eq!(vt.mouse_mode(), MouseMode::None);

        for i in 0..15 {
            vt.process_bytes(format!("line {i}\r\n").as_bytes());
        }
        vt.scroll_display(5);
        assert!(vt.scroll_to_bottom());
        assert!(!vt.scroll_to_bottom());
    }

    #[test]
    fn scrollback_mode_navigation_find_selection_and_yank() {
        let mut vt = VtSplit::new(40, 5, 200);
        for i in 0..30 {
            vt.process_bytes(format!("  row_{i:02} alpha beta (gamma)\r\n").as_bytes());
        }
        assert!(vt.history_size() >= 25);

        // Enter with scroll_page_up=true scrolls up 1 page (5 lines) and activates VI mode.
        vt.apply_scrollback_action(ScrollbackAction::Enter {
            scroll_page_up: true,
        });
        assert!(vt.in_scrollback_mode());
        assert_eq!(vt.display_offset(), 5);

        // PageUp / PageDown / HalfPageUp / HalfPageDown
        vt.apply_scrollback_action(ScrollbackAction::ScrollPages(1));
        assert_eq!(vt.display_offset(), 10);
        vt.apply_scrollback_action(ScrollbackAction::ScrollHalfPages(-1));
        assert_eq!(vt.display_offset(), 8);

        // GotoHistoryTop & GotoHistoryLine
        vt.apply_scrollback_action(ScrollbackAction::GotoHistoryTop);
        assert_eq!(vt.display_offset(), vt.history_size());
        vt.apply_scrollback_action(ScrollbackAction::GotoHistoryLine(1));
        // Row 0 is "  row_00 ..."; first non-blank is col 2 ('r').
        let dmg_top = vt.extract_damage(&SplitId::from("s1"), true).unwrap();
        if let ServerMsg::GridDamage {
            cursor,
            history_size,
            ..
        } = dmg_top
        {
            assert_eq!(cursor.col, 2);
            assert_eq!(history_size as usize, vt.history_size());
        } else {
            panic!("expected GridDamage");
        }

        // ScreenTop / ScreenMiddle / ScreenBottom including 1x1 safety
        vt.apply_scrollback_action(ScrollbackAction::Motion {
            motion: ScrollbackMotion::ScreenMiddle,
            count: 1,
        });
        vt.apply_scrollback_action(ScrollbackAction::Motion {
            motion: ScrollbackMotion::ScreenBottom,
            count: 1,
        });
        vt.apply_scrollback_action(ScrollbackAction::Motion {
            motion: ScrollbackMotion::ScreenTop,
            count: 1,
        });

        // Word & char find (`f`, `t`, `F`, `T`, counts)
        vt.apply_scrollback_action(ScrollbackAction::Motion {
            motion: ScrollbackMotion::LineStart,
            count: 1,
        });
        vt.apply_scrollback_action(ScrollbackAction::FindChar {
            kind: CharFindKind::Forward,
            ch: 'a',
            count: 2,
        });
        let dmg_f = vt.extract_damage(&SplitId::from("s1"), true).unwrap();
        if let ServerMsg::GridDamage { cursor, .. } = dmg_f {
            // "  row_00 alpha beta (gamma)": 1st 'a' is col 9, 2nd 'a' is col 13.
            assert_eq!(cursor.col, 13);
        }
        vt.apply_scrollback_action(ScrollbackAction::FindChar {
            kind: CharFindKind::TillForward,
            ch: '(',
            count: 1,
        });
        let dmg_t = vt.extract_damage(&SplitId::from("s1"), true).unwrap();
        if let ServerMsg::GridDamage { cursor, .. } = dmg_t {
            // '(' is at col 20 -> TillForward lands at col 19 (' ').
            assert_eq!(cursor.col, 19);
        }
        // Matching bracket '%' on '(' jumps to ')'
        vt.apply_scrollback_action(ScrollbackAction::Motion {
            motion: ScrollbackMotion::Right,
            count: 1,
        });
        vt.apply_scrollback_action(ScrollbackAction::Motion {
            motion: ScrollbackMotion::MatchingBracket,
            count: 1,
        });
        let dmg_pct = vt.extract_damage(&SplitId::from("s1"), true).unwrap();
        if let ServerMsg::GridDamage { cursor, .. } = dmg_pct {
            assert_eq!(cursor.col, 26);
        }

        // ToggleSelection(Char) -> Move -> FLAG_SELECTED emitted -> SwapSelectionAnchor -> YankSelection
        vt.apply_scrollback_action(ScrollbackAction::Motion {
            motion: ScrollbackMotion::LineStart,
            count: 1,
        });
        vt.apply_scrollback_action(ScrollbackAction::Motion {
            motion: ScrollbackMotion::FirstNonBlank,
            count: 1,
        });
        vt.apply_scrollback_action(ScrollbackAction::ToggleSelection(
            ScrollbackSelectionKind::Char,
        ));
        vt.apply_scrollback_action(ScrollbackAction::Motion {
            motion: ScrollbackMotion::Right,
            count: 5,
        });
        let dmg_sel = vt.extract_damage(&SplitId::from("s1"), true).unwrap();
        if let ServerMsg::GridDamage { dirty_cells, .. } = dmg_sel {
            assert!(dirty_cells.iter().any(|c| (c.flags & FLAG_SELECTED) != 0));
        }
        vt.apply_scrollback_action(ScrollbackAction::SwapSelectionAnchor);
        let yanked = vt.apply_scrollback_action(ScrollbackAction::YankSelection);
        assert_eq!(yanked.as_deref(), Some("row_00"));
        assert!(!vt.in_scrollback_mode());
        assert_eq!(vt.display_offset(), 0);

        // Re-enter at current viewport (scroll_page_up=false), go to line 2, YankLine
        vt.apply_scrollback_action(ScrollbackAction::Enter {
            scroll_page_up: false,
        });
        assert_eq!(vt.display_offset(), 0);
        vt.apply_scrollback_action(ScrollbackAction::GotoHistoryLine(2));
        let line_yanked = vt.apply_scrollback_action(ScrollbackAction::YankLine);
        assert_eq!(line_yanked.as_deref(), Some("  row_01 alpha beta (gamma)"));
        assert!(!vt.in_scrollback_mode());
        assert_eq!(vt.display_offset(), 0);

        // 1x1 terminal ScreenMiddle must never panic
        let mut tiny = VtSplit::new(1, 1, 10);
        tiny.process_bytes(b"a\r\nb\r\n");
        tiny.apply_scrollback_action(ScrollbackAction::Enter {
            scroll_page_up: false,
        });
        tiny.apply_scrollback_action(ScrollbackAction::Motion {
            motion: ScrollbackMotion::ScreenMiddle,
            count: 1,
        });
    }

    #[test]
    fn scrollback_page_scroll_preserves_cursor_viewport_row() {
        let mut vt = VtSplit::new(40, 10, 100);
        for i in 0..40 {
            vt.process_bytes(format!("line_{i:02}\r\n").as_bytes());
        }
        assert!(vt.history_size() >= 30);

        vt.apply_scrollback_action(ScrollbackAction::Enter {
            scroll_page_up: false,
        });
        vt.apply_scrollback_action(ScrollbackAction::Motion {
            motion: ScrollbackMotion::ScreenMiddle,
            count: 1,
        });
        let cursor_row = |vt: &mut VtSplit| match vt.extract_damage(&SplitId::from("s1"), true) {
            Some(ServerMsg::GridDamage { cursor, .. }) => cursor.row,
            other => panic!("expected GridDamage, got {other:?}"),
        };
        assert_eq!(cursor_row(&mut vt), 4);

        vt.apply_scrollback_action(ScrollbackAction::ScrollPages(1));
        assert_eq!(vt.display_offset(), 10);
        assert_eq!(cursor_row(&mut vt), 4);

        vt.apply_scrollback_action(ScrollbackAction::ScrollHalfPages(1));
        assert_eq!(vt.display_offset(), 15);
        assert_eq!(cursor_row(&mut vt), 4);

        vt.apply_scrollback_action(ScrollbackAction::ScrollHalfPages(-1));
        assert_eq!(vt.display_offset(), 10);
        assert_eq!(cursor_row(&mut vt), 4);

        vt.apply_scrollback_action(ScrollbackAction::ScrollPages(-1));
        assert_eq!(vt.display_offset(), 0);
        assert_eq!(cursor_row(&mut vt), 4);

        vt.apply_scrollback_action(ScrollbackAction::GotoHistoryTop);
        vt.apply_scrollback_action(ScrollbackAction::Motion {
            motion: ScrollbackMotion::ScreenMiddle,
            count: 1,
        });
        assert_eq!(cursor_row(&mut vt), 4);
        vt.apply_scrollback_action(ScrollbackAction::ScrollPages(1));
        assert_eq!(vt.display_offset(), vt.history_size());
        assert_eq!(cursor_row(&mut vt), 0);
    }

    #[test]
    fn extract_selection_spans_scrollback_and_live_screen() {
        let mut vt = VtSplit::new(40, 4, 100);
        for i in 0..8 {
            vt.process_bytes(format!("line_{i:02}_abcdef\r\n").as_bytes());
        }
        // History holds line_00..line_04 (grid lines -5..=-1); live screen holds line_05.. (0..=3).
        vt.scroll_display(3);

        // Span from scrollback line -2 col 5 ("03_abcdef") across line -1 onto live line 0 col 6 ("line_05").
        let spanned = vt.extract_selection(5, -2, 6, 0);
        assert_eq!(spanned, "03_abcdef\nline_04_abcdef\nline_05");

        // Reversed start/end arguments produce the same text.
        assert_eq!(vt.extract_selection(6, 0, 5, -2), spanned);

        // Purely inside scrollback history.
        assert_eq!(
            vt.extract_selection(0, -4, 6, -3),
            "line_01_abcdef\nline_02"
        );

        // Out-of-bounds start clamps cleanly to topmost line with full first available row.
        let topmost = -(vt.history_size() as i32);
        let clamped = vt.extract_selection(5, topmost - 10, 6, topmost);
        assert_eq!(clamped, "line_00");

        // Completely out-of-range returns empty string.
        assert_eq!(vt.extract_selection(0, topmost - 5, 5, topmost - 1), "");
        assert_eq!(vt.extract_selection(0, 10, 5, 12), "");
    }

    #[test]
    fn osc_pane_title_capture_reset_and_sanitization() {
        let mut vt = VtSplit::new(80, 10, 50);
        let ev1 = vt.process_bytes(b"\x1b]2;nvim\x07\x0b");
        assert_eq!(ev1.pane_title, Some(Some("nvim".to_string())));

        let ev2 = vt.process_bytes(b"\x1b]0;  fish /tmp \x07");
        assert_eq!(ev2.pane_title, Some(Some("fish /tmp".to_string())));

        let ev_empty = vt.process_bytes(b"\x1b]2;   \x07");
        assert_eq!(ev_empty.pane_title, Some(None));
    }

    #[test]
    fn regex_and_preset_scrollback_search_and_item_extraction() {
        let dir = std::env::temp_dir().join(format!("termul-vt-extract-{}", SplitId::new()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let existing_file = dir.join("src").join("main.rs");
        std::fs::write(&existing_file, "fn main() {}\n").unwrap();
        let bare_file = dir.join("Cargo.toml");
        std::fs::write(&bare_file, "[package]\n").unwrap();

        let mut vt = VtSplit::new(80, 12, 200);
        vt.process_bytes(b"Visit https://example.com/docs?q=1.\r\n");
        vt.process_bytes(b"commit deadbeef123456 on 192.168.1.42:8080\r\n");
        vt.process_bytes(b"error in src/main.rs:42:7 and Cargo.toml:3\r\n");
        vt.process_bytes(b"port 8080 and id 123456\r\n");
        vt.process_bytes("İfooBar漢\r\n".as_bytes());

        // Plain preserves original matched_text case
        let plain_hits = vt
            .search_scrollback_with_mode("foobar", SearchMode::Plain)
            .unwrap();
        assert_eq!(plain_hits.len(), 1);
        assert_eq!(plain_hits[0].matched_text, "fooBar");

        // Regex smart-case & error handling
        let rx_hits = vt
            .search_scrollback_with_mode(r"commit\s+[0-9a-f]{7,}", SearchMode::Regex)
            .unwrap();
        assert_eq!(rx_hits.len(), 1);
        assert_eq!(rx_hits[0].matched_text, "commit deadbeef123456");

        let rx_case_sens = vt
            .search_scrollback_with_mode("foobar", SearchMode::Regex)
            .unwrap();
        assert_eq!(rx_case_sens.len(), 1);
        let rx_upper_miss = vt
            .search_scrollback_with_mode("FOOBAR", SearchMode::Regex)
            .unwrap();
        assert!(rx_upper_miss.is_empty());

        let rx_err = vt
            .search_scrollback_with_mode("[unclosed", SearchMode::Regex)
            .unwrap_err();
        assert!(!rx_err.is_empty());

        // All 5 presets
        let urls = vt
            .search_scrollback_with_mode("", SearchMode::Preset(SearchPreset::Url))
            .unwrap();
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0].matched_text, "https://example.com/docs?q=1");

        let paths = vt
            .search_scrollback_with_mode("", SearchMode::Preset(SearchPreset::FilePath))
            .unwrap();
        assert!(paths.iter().any(|h| h.matched_text == "src/main.rs:42:7"));

        let hashes = vt
            .search_scrollback_with_mode("", SearchMode::Preset(SearchPreset::GitHash))
            .unwrap();
        assert!(hashes.iter().any(|h| h.matched_text == "deadbeef123456"));

        let ips = vt
            .search_scrollback_with_mode("", SearchMode::Preset(SearchPreset::IpAddress))
            .unwrap();
        assert!(ips.iter().any(|h| h.matched_text == "192.168.1.42:8080"));

        let digits = vt
            .search_scrollback_with_mode("1234", SearchMode::Preset(SearchPreset::Digit))
            .unwrap();
        assert_eq!(digits.len(), 1);
        assert_eq!(digits[0].matched_text, "123456");

        // Item extraction (PathPicker)
        let items = vt.extract_pane_items(&dir, 100);
        assert!(items.iter().any(|i| {
            i.kind == ExtractedItemKind::Url && i.target == "https://example.com/docs?q=1"
        }));
        assert!(items.iter().any(|i| {
            i.kind == ExtractedItemKind::FilePath
                && i.display == "src/main.rs:42:7"
                && i.line == Some(42)
                && i.exists
        }));
        assert!(items.iter().any(|i| {
            i.kind == ExtractedItemKind::FilePath
                && i.display == "Cargo.toml:3"
                && i.line == Some(3)
                && i.exists
        }));

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn collect_all_lines(vt: &mut VtSplit) -> Vec<String> {
        let h = vt.history_size();
        let rows = vt.rows as usize;
        let cols = vt.cols as usize;
        let mut out = Vec::with_capacity(h + rows);
        let in_vi = vt.in_scrollback_mode() || vt.pending_recompact;
        if in_vi {
            let grid = vt.term.grid();
            for l in grid.topmost_line().0..=grid.bottommost_line().0 {
                let row = &grid[Line(l)];
                let mut s = String::with_capacity(cols);
                for c in 0..cols {
                    s.push(row[Column(c)].c);
                }
                out.push(s.trim_end().to_string());
            }
        } else {
            vt.scrollback.for_each_range(0, vt.scrollback.len(), |line| {
                out.push(line.text.trim_end().to_string());
            });
            let grid = vt.term.grid();
            for r in 0..rows {
                let row = &grid[Line(r as i32)];
                let mut s = String::with_capacity(cols);
                for c in 0..cols {
                    s.push(row[Column(c)].c);
                }
                out.push(s.trim_end().to_string());
            }
        }
        out
    }

    #[test]
    fn zero_history_live_term_captures_scrollback_colors_and_wrapline() {
        let mut vt = VtSplit::new(40, 5, 1000);
        for i in 0..298 {
            vt.process_bytes(format!("line_{i:03}\r\n").as_bytes());
        }
        vt.process_bytes(b"\x1b[31mRED_TAG\x1b[0m\r\n");
        let long_line = "W".repeat(100);
        vt.process_bytes(format!("{long_line}\r\n").as_bytes());

        // Live alacritty grid MUST stay at 0 history rows at all times outside vi-mode.
        assert_eq!(vt.term.grid().history_size(), 0);
        assert!(vt.history_size() >= 295);

        // Scroll display and verify extract_damage renders straight from CompactScrollback.
        vt.scroll_display(10);
        assert_eq!(vt.display_offset(), 10);
        let dmg = vt.extract_damage(&SplitId::from("s1"), false).unwrap();
        if let ServerMsg::GridDamage {
            display_offset,
            history_size,
            clear_first,
            dirty_cells,
            ..
        } = dmg
        {
            assert_eq!(display_offset, 10);
            assert_eq!(history_size as usize, vt.history_size());
            assert!(clear_first);
            assert!(!dirty_cells.is_empty());
        } else {
            panic!("expected GridDamage");
        }
        assert_eq!(vt.term.grid().history_size(), 0);
        assert!(vt.scroll_to_bottom());

        // Snapshot works without touching live grid history.
        let snap = vt.snapshot_scrollback(1000);
        assert_eq!(vt.term.grid().history_size(), 0);
        assert!(snap.lines.len() >= 295);

        // Enter vi-mode hydrates history; exit recompacts back to 0 live history.
        let before = collect_all_lines(&mut vt);
        vt.enter_scrollback_mode(false);
        assert!(vt.in_scrollback_mode());
        assert_eq!(vt.term.grid().history_size(), vt.history_size());
        let in_vi_lines = collect_all_lines(&mut vt);
        assert_eq!(in_vi_lines, before);

        // Verify red foreground color and WRAPLINE survived hydrate into vi-mode.
        let grid = vt.term.grid();
        let mut found_red = false;
        let mut found_wrap = false;
        for l in grid.topmost_line().0..=grid.bottommost_line().0 {
            let row = &grid[Line(l)];
            if row[Column(0)].c == 'R' && row[Column(1)].c == 'E' && row[Column(2)].c == 'D' {
                assert_eq!(row[Column(0)].fg, Color::Named(NamedColor::Red));
                found_red = true;
            }
            if row[Column(0)].c == 'W' && row[Column(39)].flags.contains(Flags::WRAPLINE) {
                found_wrap = true;
            }
        }
        assert!(found_red, "expected RED_TAG color to survive CompactScrollback -> vi-mode");
        assert!(found_wrap, "expected WRAPLINE flag to survive CompactScrollback -> vi-mode");

        vt.exit_scrollback_mode();
        assert!(!vt.in_scrollback_mode());
        assert_eq!(vt.term.grid().history_size(), 0);
        assert_eq!(collect_all_lines(&mut vt), before);
    }

    #[test]
    fn scroll_capture_respects_regions_delete_lines_and_clear_modes() {
        let mut vt = VtSplit::new(40, 5, 500);
        for i in 0..5 {
            vt.process_bytes(format!("r{i}\r\n").as_bytes());
        }
        let h_before = vt.history_size();

        // Scrolling inside a sub-region that does NOT start at line 1 must not pollute history.
        vt.process_bytes(b"\x1b[2;5r\x1b[5;1Hsub1\r\nsub2\r\nsub3\r\n");
        assert_eq!(vt.history_size(), h_before);
        // Reset scrolling region to full screen.
        vt.process_bytes(b"\x1b[r");

        // Deleting a line at row 1 (Line(0)) pushes it into scrollback.
        vt.process_bytes(b"\x1b[1;1HTOP_DEL\x1b[1M");
        assert!(vt.history_size() == h_before + 1);
        assert_eq!(vt.search_scrollback("TOP_DEL").len(), 1);

        // ClearMode::All (ED 2) pushes non-empty screen lines into scrollback.
        vt.process_bytes(b"\x1b[1;1HSAVED_BY_ED2\x1b[2J");
        assert_eq!(vt.search_scrollback("SAVED_BY_ED2").len(), 1);
        assert_eq!(vt.term.grid().history_size(), 0);

        // ClearMode::Saved (ED 3) clears scrollback history.
        vt.process_bytes(b"\x1b[3J");
        assert_eq!(vt.history_size(), 0);
        assert!(vt.search_scrollback("SAVED_BY_ED2").is_empty());
    }

    #[test]
    fn resize_rows_and_cols_preserve_scrollback_with_zero_live_history() {
        let mut vt = VtSplit::new(40, 5, 500);
        for i in 0..20 {
            vt.process_bytes(format!("line_{i:02}\r\n").as_bytes());
        }
        let before_count = vt.history_size();
        assert!(before_count >= 15);

        // Grow rows pulls history onto screen.
        vt.resize(40, 10);
        assert_eq!(vt.history_size(), before_count.saturating_sub(5));
        assert_eq!(vt.term.grid().history_size(), 0);
        assert_eq!(vt.search_scrollback("line_00").len(), 1);

        // Shrink rows pushes overflow back into scrollback.
        vt.resize(40, 5);
        assert_eq!(vt.term.grid().history_size(), 0);
        assert_eq!(vt.search_scrollback("line_00").len(), 1);

        // Add a long wrapped line and resize cols narrow then wide.
        let long_line = "Z".repeat(60);
        vt.process_bytes(format!("{long_line}\r\n").as_bytes());
        vt.resize(20, 5);
        assert_eq!(vt.term.grid().history_size(), 0);
        vt.resize(80, 5);
        assert_eq!(vt.term.grid().history_size(), 0);
        assert_eq!(vt.search_scrollback(&long_line).len(), 1);
    }

    #[test]
    fn alt_screen_does_not_pollute_scrollback_and_search_keeps_zero_live_history() {
        let mut vt = VtSplit::new(40, 5, 500);
        for i in 0..150 {
            vt.process_bytes(format!("prim_{i:03}\r\n").as_bytes());
        }
        let h_prim = vt.history_size();
        assert!(h_prim >= 145);

        vt.process_bytes(b"\x1b[?1049h");
        for i in 0..30 {
            vt.process_bytes(format!("alt_{i:03}\r\n").as_bytes());
        }
        assert_eq!(vt.history_size(), 0);
        vt.process_bytes(b"\x1b[?1049l");

        assert_eq!(vt.history_size(), h_prim);
        assert_eq!(vt.term.grid().history_size(), 0);
        assert!(vt.search_scrollback("alt_005").is_empty());
        assert_eq!(vt.search_scrollback("prim_010").len(), 1);
        assert_eq!(vt.term.grid().history_size(), 0);
    }

    #[test]
    fn search_visible_screen_is_viewport_only_and_windows_far_right_matches() {
        let mut vt = VtSplit::new(320, 6, 500);
        // Push scrolled-off line containing needle
        for i in 0..20 {
            vt.process_bytes(format!("OLD_NEEDLE_{i:02}\r\n").as_bytes());
        }
        vt.process_bytes(b"\x1b[2J\x1b[H");
        vt.process_bytes(b"first row hello world\r\n");
        let padding = "x".repeat(260);
        vt.process_bytes(format!("{padding}FAR_NEEDLE_OK\r\n").as_bytes());
        vt.process_bytes(b"third row Needle case\r\n");

        // At display_offset == 0, history must NOT be searched or cached
        assert_eq!(vt.term.grid().history_size(), 0);
        let hits = vt.search_visible_screen("needle", 10);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].0, 1);
        assert_eq!(hits[0].4, "FAR_NEEDLE_OK"[4..10]);
        assert!(hits[0].3.starts_with('…'));
        assert!(hits[0].3.contains("FAR_NEEDLE_OK"));
        assert_eq!(hits[1].0, 2);
        assert_eq!(hits[1].4, "Needle");
    }

    #[test]
    fn scroll_viewport_lines_clamps_vi_cursor_into_visible_viewport() {
        let mut vt = VtSplit::new(40, 5, 500);
        for i in 0..40 {
            vt.process_bytes(format!("line_{i:03}\r\n").as_bytes());
        }
        vt.apply_scrollback_action(ScrollbackAction::Enter {
            scroll_page_up: false,
        });
        // Start at bottom, scroll up 20 lines -> cursor must stay inside viewport
        vt.apply_scrollback_action(ScrollbackAction::ScrollViewportLines(20));
        let disp = vt.term.grid().display_offset() as i32;
        let vp_top = -disp;
        let vp_bot = vp_top + vt.term.bottommost_line().0;
        let cur = vt.term.vi_mode_cursor.point.line.0;
        assert!(
            cur >= vp_top && cur <= vp_bot,
            "cursor {cur} outside viewport [{vp_top}, {vp_bot}]"
        );
        // Scroll back down to bottom -> cursor must stay inside bottom viewport
        vt.apply_scrollback_action(ScrollbackAction::ScrollViewportLines(-20));
        let disp2 = vt.term.grid().display_offset() as i32;
        let vp_top2 = -disp2;
        let vp_bot2 = vp_top2 + vt.term.bottommost_line().0;
        let cur2 = vt.term.vi_mode_cursor.point.line.0;
        assert!(cur2 >= vp_top2 && cur2 <= vp_bot2);
    }

    #[test]
    fn search_visible_screen_with_mode_excludes_scrollback_for_all_modes() {
        let mut vt = VtSplit::new(60, 4, 500);
        // Push old history with plain, regex, and URL tokens
        for i in 0..20 {
            vt.process_bytes(
                format!("OLD_HIST_{i:02} https://old.example.com/{i}\r\n").as_bytes(),
            );
        }
        vt.process_bytes(b"\x1b[2J\x1b[H");
        vt.process_bytes(b"LIVE_ONE https://live.example.com\r\n");
        vt.process_bytes(b"LIVE_TWO 12345\r\n");

        // At display_offset == 0, history must NOT be searched or cached
        assert_eq!(vt.term.grid().history_size(), 0);
        let plain = vt
            .search_visible_screen_with_mode("old_hist", SearchMode::Plain)
            .unwrap();
        assert!(plain.is_empty());
        let plain_live = vt
            .search_visible_screen_with_mode("live_two", SearchMode::Plain)
            .unwrap();
        assert_eq!(plain_live.len(), 1);
        assert_eq!(plain_live[0].line_offset, 1);

        let rx = vt
            .search_visible_screen_with_mode(r"OLD_HIST_\d+", SearchMode::Regex)
            .unwrap();
        assert!(rx.is_empty());
        let rx_live = vt
            .search_visible_screen_with_mode(r"LIVE_[A-Z]+", SearchMode::Regex)
            .unwrap();
        assert_eq!(rx_live.len(), 2);

        let urls = vt
            .search_visible_screen_with_mode("", SearchMode::Preset(SearchPreset::Url))
            .unwrap();
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0].matched_text, "https://live.example.com");

        assert!(vt
            .search_visible_screen_with_mode("[unclosed", SearchMode::Regex)
            .is_err());
        assert_eq!(vt.term.grid().history_size(), 0);
    }

    #[test]
    fn search_visible_screen_with_mode_works_when_scrolled_up_in_normal_and_vi_modes() {
        let mut vt = VtSplit::new(50, 4, 500);
        for i in 0..20 {
            vt.process_bytes(format!("ROW_{i:02}\r\n").as_bytes());
        }
        // Bottom rows are roughly ROW_17..ROW_19 + blank; scroll up 10 lines (non-vi).
        vt.scroll_display(10);
        assert_eq!(vt.display_offset(), 10);
        let hits = vt
            .search_visible_screen_with_mode(r"ROW_\d+", SearchMode::Regex)
            .unwrap();
        assert_eq!(hits.len(), 4);
        assert!(hits.iter().all(|h| h.line_offset < 0));
        assert!(vt
            .search_visible_screen_with_mode("ROW_00", SearchMode::Plain)
            .unwrap()
            .is_empty());
        assert!(vt
            .search_visible_screen_with_mode("ROW_19", SearchMode::Plain)
            .unwrap()
            .is_empty());
        // Check exact window matches what is scrolled into view.
        let top_hit = hits[0].matched_text.clone();
        let bot_hit = hits[3].matched_text.clone();
        assert_ne!(top_hit, "ROW_19");
        assert_ne!(bot_hit, "ROW_00");

        // Now enter vi scrollback mode (which preserves display_offset == 10) and verify visible-only search again.
        vt.enter_scrollback_mode(false);
        assert!(vt.in_scrollback_mode());
        let vi_hits = vt
            .search_visible_screen_with_mode(r"ROW_\d+", SearchMode::Regex)
            .unwrap();
        assert_eq!(vi_hits.len(), 4);
        assert_eq!(vi_hits[0].matched_text, top_hit);
        assert_eq!(vi_hits[3].matched_text, bot_hit);

        // Scrolling up further inside vi mode shifts the visible-only search window upward.
        vt.apply_scrollback_action(ScrollbackAction::ScrollViewportLines(3));
        let vi_hits_up = vt
            .search_visible_screen_with_mode(r"ROW_\d+", SearchMode::Regex)
            .unwrap();
        assert_eq!(vi_hits_up.len(), 4);
        assert_eq!(vi_hits_up[0].matched_text, "ROW_04");
        assert_eq!(vi_hits_up[3].matched_text, "ROW_07");
    }

    #[test]
    fn sync_output_scanner_tracks_csi_2026_across_chunks_and_times_out() {
        let mut vt = VtSplit::new(40, 10, 100);
        let now = std::time::Instant::now();
        assert_eq!(vt.sync_update_deadline(now), None);

        // Begin synchronized output
        vt.process_bytes(b"\x1b[?2026h\x1b[2K");
        let dl = vt
            .sync_update_deadline(now)
            .expect("expected active sync deadline");

        // End synchronized output
        vt.process_bytes(b"recalled command\x1b[?2026l");
        assert_eq!(vt.sync_update_deadline(now), None);

        // Split sequence across two chunks
        vt.process_bytes(b"\x1b[?20");
        assert_eq!(vt.sync_update_deadline(now), None);
        vt.process_bytes(b"26h");
        assert!(vt.sync_update_deadline(now).is_some());

        // Multi-param disable
        vt.process_bytes(b"\x1b[?25;2026l");
        assert_eq!(vt.sync_update_deadline(now), None);

        // Multi-param enable and timeout safety clear
        vt.process_bytes(b"\x1b[?25;2026h");
        let dl2 = vt
            .sync_update_deadline(std::time::Instant::now())
            .expect("expected active sync deadline after multi-param enable");
        assert_eq!(
            vt.sync_update_deadline(dl2 + std::time::Duration::from_millis(1)),
            None
        );
        // Subsequent check stays cleared even with earlier timestamp
        assert_eq!(vt.sync_update_deadline(dl), None);
    }

    #[test]
    fn partial_damage_expands_wide_char_neighbors() {
        let mut vt = VtSplit::new(20, 4, 100);
        vt.process_bytes("中a".as_bytes());
        let _ = vt.extract_damage(&SplitId::from("s1"), true);

        // Overwrite col 0 ('中') with 'x'; partial damage must expand to col 1
        // so the client SplitGrid clears FLAG_WIDE_CHAR_SPACER on col 1.
        vt.process_bytes(b"\r");
        vt.process_bytes(b"x");
        match vt.extract_damage(&SplitId::from("s1"), false) {
            Some(ServerMsg::GridDamage {
                dirty_cells,
                clear_first,
                ..
            }) => {
                assert!(!clear_first);
                let col1 = dirty_cells
                    .iter()
                    .find(|d| d.row == 0 && d.col == 1)
                    .expect("expected neighbor col 1 in expanded partial damage");
                assert_eq!(col1.flags & FLAG_WIDE_CHAR_SPACER, 0);
            }
            other => panic!("expected partial GridDamage, got {other:?}"),
        }
    }
}
