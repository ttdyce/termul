use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config as TermConfig, Term, TermDamage, TermMode};
use alacritty_terminal::vte::ansi::{Color, CursorShape as VtCursorShape, NamedColor, Processor};
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use termul_core::SplitId;
use termul_proto::{
    CellColor, CursorShape, CursorState, DirtyCell, MouseMode, SearchHit, ServerMsg, FLAG_BOLD,
    FLAG_DIM, FLAG_INVERSE, FLAG_ITALIC, FLAG_STRIKETHROUGH, FLAG_UNDERLINE, FLAG_WIDE_CHAR,
    FLAG_WIDE_CHAR_SPACER,
};
use termul_store::{SavedCell, SavedLine, ScrollbackSnapshot};

/// Maximum number of `SearchHit`s returned by a single scrollback search so responses
/// always stay well below `termul_proto::framing::MAX_FRAME_BYTES`.
pub const MAX_SEARCH_HITS: usize = 2_000;
const MAX_PREVIEW_CHARS: usize = 240;

#[derive(Debug, Default)]
pub struct VtOutputEvents {
    pub osc7_cwd: Option<PathBuf>,
    pub clipboard_text: Option<String>,
    pub pty_replies: Vec<Vec<u8>>,
    pub dirty: bool,
    pub mouse_mode_changed: bool,
}

#[derive(Clone, Default)]
struct ListenerState {
    clipboard_store: Option<String>,
    pty_replies: Vec<Vec<u8>>,
}

#[derive(Clone, Default)]
pub struct TermulEventListener {
    inner: Arc<Mutex<ListenerState>>,
}

impl TermulEventListener {
    fn drain(&self) -> (Option<String>, Vec<Vec<u8>>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let clip = guard.clipboard_store.take();
        let replies = std::mem::take(&mut guard.pty_replies);
        (clip, replies)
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
    static HOSTNAME: OnceLock<String> = OnceLock::new();
    HOSTNAME.get_or_init(|| {
        let mut buf = [0u8; 256];
        let rc = unsafe {
            libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len() - 1)
        };
        if rc == 0 {
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            String::from_utf8_lossy(&buf[..end]).trim().to_string()
        } else {
            String::new()
        }
    })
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

pub struct VtSplit {
    term: Term<TermulEventListener>,
    listener: TermulEventListener,
    processor: Processor,
    osc7: Osc7Scanner,
    pub cols: u16,
    pub rows: u16,
}

impl VtSplit {
    pub fn new(cols: u16, rows: u16, scrollback_lines: usize) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let listener = TermulEventListener::default();
        let cfg = TermConfig {
            scrolling_history: scrollback_lines,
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
            cols,
            rows,
        }
    }

    pub fn process_bytes(&mut self, bytes: &[u8]) -> VtOutputEvents {
        let prev_mouse = self.mouse_mode();
        let osc7_cwd = self.osc7.feed(bytes);
        self.processor.advance(&mut self.term, bytes);
        let (clipboard_text, pty_replies) = self.listener.drain();
        let mouse_mode_changed = prev_mouse != self.mouse_mode();
        VtOutputEvents {
            osc7_cwd,
            clipboard_text,
            pty_replies,
            dirty: !bytes.is_empty(),
            mouse_mode_changed,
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
        if self.term.grid().display_offset() > 0 {
            self.term.scroll_display(Scroll::Bottom);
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
        self.cols = cols;
        self.rows = rows;
        self.term.resize(TermSize {
            cols: cols as usize,
            rows: rows as usize,
        });
    }

    pub fn scroll_display(&mut self, delta: i32) {
        if delta != 0 {
            self.term.scroll_display(Scroll::Delta(delta));
        }
    }

    pub fn scroll_to_offset(&mut self, target_line_offset: i32) {
        // Scroll so that `target_line_offset` (0 = live top, negative = history) is visible near middle.
        let half = (self.rows as i64) / 2;
        let desired_offset: i64 = if target_line_offset < 0 {
            (-(target_line_offset as i64) + half).clamp(0, i32::MAX as i64)
        } else {
            0
        };
        let cur = self.term.grid().display_offset() as i64;
        let delta = (desired_offset - cur).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        if delta != 0 {
            self.term.scroll_display(Scroll::Delta(delta));
        }
    }

    pub fn extract_damage(&mut self, split_id: &SplitId, force_full: bool) -> Option<ServerMsg> {
        let display_offset = self.term.grid().display_offset();
        let screen_lines = self.term.grid().screen_lines();
        let num_cols = self.term.grid().columns();

        // Determine damaged lines first.
        let mut full = force_full || display_offset > 0;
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

        let mut dirty_cells = Vec::new();
        let grid = self.term.grid();

        if full {
            dirty_cells.reserve(screen_lines * num_cols);
            for row in 0..screen_lines {
                let grid_line = Line(row as i32 - display_offset as i32);
                if grid_line < grid.topmost_line() || grid_line > grid.bottommost_line() {
                    continue;
                }
                let line_cells = &grid[grid_line];
                for col in 0..num_cols {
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
        } else {
            for (row, left, right) in partial_lines {
                if row >= screen_lines {
                    continue;
                }
                let grid_line = Line(row as i32);
                let line_cells = &grid[grid_line];
                let end = right.min(num_cols.saturating_sub(1));
                for col in left..=end {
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

        let renderable = self.term.renderable_content();
        let vt_cursor = renderable.cursor;
        let cursor_row_i32 = vt_cursor.point.line.0 + display_offset as i32;
        let cursor_visible = vt_cursor.shape != VtCursorShape::Hidden
            && cursor_row_i32 >= 0
            && cursor_row_i32 < screen_lines as i32;
        let cursor = CursorState {
            col: (vt_cursor.point.column.0 as u16).min(self.cols.saturating_sub(1)),
            row: cursor_row_i32.max(0) as u16,
            shape: map_cursor_shape(vt_cursor.shape),
            visible: cursor_visible,
        };

        self.term.reset_damage();

        Some(ServerMsg::GridDamage {
            split_id: split_id.clone(),
            cursor,
            dirty_cells,
            display_offset: display_offset.min(u32::MAX as usize) as u32,
            clear_first: full,
        })
    }

    pub fn extract_selection(
        &self,
        start_col: u16,
        start_row: u16,
        end_col: u16,
        end_row: u16,
    ) -> String {
        let grid = self.term.grid();
        let display_offset = grid.display_offset() as i32;
        let num_cols = grid.columns();
        let screen_lines = grid.screen_lines();

        let (sr, sc, er, ec) = if (start_row, start_col) <= (end_row, end_col) {
            (start_row, start_col, end_row, end_col)
        } else {
            (end_row, end_col, start_row, start_col)
        };

        let mut out = String::new();
        for row in sr..=er {
            if row as usize >= screen_lines {
                break;
            }
            if row > sr {
                out.push('\n');
            }
            let c_start = if row == sr { sc as usize } else { 0 };
            let c_end = if row == er {
                (ec as usize).min(num_cols.saturating_sub(1))
            } else {
                num_cols.saturating_sub(1)
            };

            let grid_line = Line(row as i32 - display_offset);
            if grid_line < grid.topmost_line() || grid_line > grid.bottommost_line() {
                continue;
            }
            let line_cells = &grid[grid_line];
            let mut line_str = String::new();
            for col in c_start..=c_end {
                let cell = &line_cells[Column(col)];
                if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    continue;
                }
                line_str.push(cell.c);
            }
            out.push_str(line_str.trim_end());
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

        let Some(last_line) = last_content else {
            return ScrollbackSnapshot {
                cols: self.cols,
                lines: Vec::new(),
            };
        };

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

        ScrollbackSnapshot {
            cols: self.cols,
            lines,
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
        self.processor.advance(&mut self.term, &bytes);
        if self.cols != orig_cols || self.rows != orig_rows {
            self.resize(orig_cols, orig_rows);
        }
    }

    pub fn search_scrollback(&self, query: &str) -> Vec<SearchHit> {
        if query.is_empty() {
            return Vec::new();
        }
        let needle = query.to_lowercase();
        let grid = self.term.grid();
        let topmost = grid.topmost_line().0;
        let bottommost = grid.bottommost_line().0;
        let num_cols = grid.columns();
        let mut hits = Vec::new();

        // Scan newest-to-oldest so capping at MAX_SEARCH_HITS preserves the most recent matches,
        // then reverse to return matches in chronological (oldest -> newest) order.
        'lines: for l in (topmost..=bottommost).rev() {
            let row = &grid[Line(l)];
            let mut line_chars: Vec<(char, u16, bool)> = Vec::with_capacity(num_cols);
            for c in 0..num_cols {
                let cell = &row[Column(c)];
                if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    continue;
                }
                line_chars.push((cell.c, c as u16, cell.flags.contains(Flags::WIDE_CHAR)));
            }

            // Trim trailing spaces while preserving original column indices.
            while line_chars.last().is_some_and(|(ch, _, _)| ch.is_whitespace()) {
                line_chars.pop();
            }
            if line_chars.is_empty() {
                continue;
            }

            let trimmed: String = line_chars.iter().map(|(ch, _, _)| *ch).collect();

            // Build lowercased string alongside a byte-offset -> (col, is_wide) map
            // so Unicode case-folding expansions (e.g. 'İ' -> "i\u{0307}") stay column-accurate.
            let mut lower = String::with_capacity(trimmed.len());
            let mut char_cols: Vec<(usize, u16, bool)> = Vec::with_capacity(line_chars.len());
            for &(ch, col, is_wide) in &line_chars {
                for lc in ch.to_lowercase() {
                    let byte_idx = lower.len();
                    lower.push(lc);
                    char_cols.push((byte_idx, col, is_wide));
                }
            }

            let mut line_hits = Vec::new();
            let mut search_from = 0usize;
            while let Some(byte_pos) = lower[search_from..].find(&needle) {
                let abs_byte = search_from + byte_pos;
                let end_byte = abs_byte + needle.len();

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
}
