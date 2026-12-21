use alacritty_terminal::grid::Row;
use alacritty_terminal::index::Column;
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::vte::ansi::{Color, NamedColor, Rgb};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use zstd::bulk::{Compressor, Decompressor};

/// Number of scrollback lines compressed together into one planar+RLE+zstd chunk.
pub(crate) const CHUNK_LINES: usize = 128;

const MAX_SCRATCH_CAP: usize = 256 * 1024;
const MAX_PALETTE_ENTRIES: usize = 65_000;

thread_local! {
    static COMPRESSOR: RefCell<Option<Compressor<'static>>> = const { RefCell::new(None) };
    static DECOMPRESSOR: RefCell<Option<Decompressor<'static>>> = const { RefCell::new(None) };
    static RAW_SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn with_compressor<R>(f: impl FnOnce(&mut Compressor<'static>) -> R) -> Option<R> {
    COMPRESSOR.with(|slot| {
        let mut guard = slot.borrow_mut();
        if guard.is_none() {
            *guard = Some(Compressor::new(1).ok()?);
        }
        Some(f(guard.as_mut()?))
    })
}

fn with_decompressor<R>(f: impl FnOnce(&mut Decompressor<'static>) -> R) -> Option<R> {
    DECOMPRESSOR.with(|slot| {
        let mut guard = slot.borrow_mut();
        if guard.is_none() {
            *guard = Some(Decompressor::new().ok()?);
        }
        Some(f(guard.as_mut()?))
    })
}

fn with_raw_scratch<R>(f: impl FnOnce(&mut Vec<u8>) -> R) -> R {
    RAW_SCRATCH.with(|slot| {
        let mut buf = slot.borrow_mut();
        buf.clear();
        let out = f(&mut buf);
        if buf.capacity() > MAX_SCRATCH_CAP {
            buf.shrink_to(64 * 1024);
        }
        out
    })
}

/// Visual attributes for a scrollback cell.
///
/// Cell `extra` metadata (zero-width combining characters, hyperlinks, and underline color)
/// is intentionally omitted in compact scrollback to keep memory usage minimal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CellAttr {
    pub fg: Color,
    pub bg: Color,
    pub flags: Flags,
}

impl Default for CellAttr {
    fn default() -> Self {
        Self {
            fg: Color::Named(NamedColor::Foreground),
            bg: Color::Named(NamedColor::Background),
            flags: Flags::empty(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AttrRun {
    pub len: u16,
    pub attr: CellAttr,
}

/// Trimmed UTF-8 text + run-length encoded style attributes for one scrollback row.
///
/// Blank lines keep `text` and `attrs` empty (zero heap allocation).
#[derive(Debug, Clone, Default)]
pub(crate) struct CompactLine {
    pub text: String,
    pub cell_count: u16,
    pub attrs: Vec<AttrRun>,
}

impl CompactLine {
    pub fn from_grid_row(row: &Row<Cell>, num_cols: usize) -> Self {
        let mut end = num_cols.min(row.len());
        while end > 0 {
            let cell = &row[Column(end - 1)];
            if cell.c == ' '
                && cell.fg == Color::Named(NamedColor::Foreground)
                && cell.bg == Color::Named(NamedColor::Background)
                && cell.flags.is_empty()
            {
                end -= 1;
            } else {
                break;
            }
        }
        let end = end.min(u16::MAX as usize);
        if end == 0 {
            return Self::default();
        }

        let mut text = String::with_capacity(end);
        let mut attrs: Vec<AttrRun> = Vec::with_capacity(1);
        for c in 0..end {
            let cell = &row[Column(c)];
            text.push(cell.c);
            let attr = CellAttr {
                fg: cell.fg,
                bg: cell.bg,
                flags: cell.flags,
            };
            if let Some(last) = attrs.last_mut() {
                if last.attr == attr && last.len < u16::MAX {
                    last.len += 1;
                    continue;
                }
            }
            attrs.push(AttrRun { len: 1, attr });
        }
        Self {
            text,
            cell_count: end as u16,
            attrs,
        }
    }

    pub fn from_cells(cells: &[(char, CellAttr)]) -> Self {
        let default = CellAttr::default();
        let mut end = cells.len();
        while end > 0 {
            let (ch, attr) = cells[end - 1];
            if ch == ' ' && attr == default {
                end -= 1;
            } else {
                break;
            }
        }
        let end = end.min(u16::MAX as usize);
        if end == 0 {
            return Self::default();
        }

        let mut text = String::with_capacity(end);
        let mut attrs: Vec<AttrRun> = Vec::with_capacity(1);
        for &(ch, attr) in &cells[..end] {
            text.push(ch);
            if let Some(last) = attrs.last_mut() {
                if last.attr == attr && last.len < u16::MAX {
                    last.len += 1;
                    continue;
                }
            }
            attrs.push(AttrRun { len: 1, attr });
        }
        Self {
            text,
            cell_count: end as u16,
            attrs,
        }
    }

    pub fn is_wrapped(&self) -> bool {
        self.attrs
            .last()
            .is_some_and(|r| r.attr.flags.contains(Flags::WRAPLINE))
    }

    pub fn iter_cells(&self) -> CompactCellIter<'_> {
        CompactCellIter {
            chars: self.text.chars(),
            runs: self.attrs.as_slice(),
            run_idx: 0,
            run_rem: self.attrs.first().map_or(0, |r| r.len),
            col: 0,
            total: self.cell_count as usize,
        }
    }

    pub fn to_grid_row(&self, cols: usize) -> Row<Cell> {
        let row_cols = cols.max(1);
        let mut row = Row::new(row_cols);
        for (col, ch, attr) in self.iter_cells() {
            if col >= row_cols {
                break;
            }
            row[Column(col)] = Cell {
                c: ch,
                fg: attr.fg,
                bg: attr.bg,
                flags: attr.flags,
                extra: None,
            };
        }
        row
    }
}

pub(crate) struct CompactCellIter<'a> {
    chars: std::str::Chars<'a>,
    runs: &'a [AttrRun],
    run_idx: usize,
    run_rem: u16,
    col: usize,
    total: usize,
}

impl Iterator for CompactCellIter<'_> {
    type Item = (usize, char, CellAttr);

    fn next(&mut self) -> Option<Self::Item> {
        if self.col >= self.total {
            return None;
        }
        let ch = self.chars.next()?;
        while self.run_rem == 0 {
            self.run_idx += 1;
            if self.run_idx >= self.runs.len() {
                break;
            }
            self.run_rem = self.runs[self.run_idx].len;
        }
        let attr = if self.run_idx < self.runs.len() {
            self.run_rem -= 1;
            self.runs[self.run_idx].attr
        } else {
            CellAttr::default()
        };
        let col = self.col;
        self.col += 1;
        Some((col, ch, attr))
    }
}

struct CompressedChunk {
    seq: u64,
    lines: usize,
    raw_len: usize,
    blob: Vec<u8>,
}

fn color_key(color: Color) -> u32 {
    match color {
        Color::Named(n) => n as u32,
        Color::Spec(rgb) => {
            (1 << 24) | ((rgb.r as u32) << 16) | ((rgb.g as u32) << 8) | (rgb.b as u32)
        }
        Color::Indexed(i) => (2 << 24) | (i as u32),
    }
}

fn named_color_from_u16(v: u16) -> NamedColor {
    match v {
        0 => NamedColor::Black,
        1 => NamedColor::Red,
        2 => NamedColor::Green,
        3 => NamedColor::Yellow,
        4 => NamedColor::Blue,
        5 => NamedColor::Magenta,
        6 => NamedColor::Cyan,
        7 => NamedColor::White,
        8 => NamedColor::BrightBlack,
        9 => NamedColor::BrightRed,
        10 => NamedColor::BrightGreen,
        11 => NamedColor::BrightYellow,
        12 => NamedColor::BrightBlue,
        13 => NamedColor::BrightMagenta,
        14 => NamedColor::BrightCyan,
        15 => NamedColor::BrightWhite,
        256 => NamedColor::Foreground,
        257 => NamedColor::Background,
        258 => NamedColor::Cursor,
        259 => NamedColor::DimBlack,
        260 => NamedColor::DimRed,
        261 => NamedColor::DimGreen,
        262 => NamedColor::DimYellow,
        263 => NamedColor::DimBlue,
        264 => NamedColor::DimMagenta,
        265 => NamedColor::DimCyan,
        266 => NamedColor::DimWhite,
        267 => NamedColor::BrightForeground,
        268 => NamedColor::DimForeground,
        _ => NamedColor::Foreground,
    }
}

fn intern_color(
    color: Color,
    palette: &mut Vec<Color>,
    map: &mut HashMap<u32, u16>,
    allow_fallback: bool,
) -> Option<u16> {
    let key = color_key(color);
    if let Some(&idx) = map.get(&key) {
        return Some(idx);
    }
    if palette.len() >= MAX_PALETTE_ENTRIES {
        return if allow_fallback { Some(0) } else { None };
    }
    let idx = palette.len() as u16;
    palette.push(color);
    map.insert(key, idx);
    Some(idx)
}

fn encode_chunk_inner(
    lines: &[CompactLine],
    seq: u64,
    allow_fallback: bool,
) -> Option<CompressedChunk> {
    let line_count = u16::try_from(lines.len()).ok()?;
    with_raw_scratch(|raw| {
        // 1. Line count
        raw.extend_from_slice(&line_count.to_le_bytes());

        // 2. Per-line metadata plane
        for line in lines {
            raw.extend_from_slice(&line.cell_count.to_le_bytes());
            let text_len = u32::try_from(line.text.len()).ok()?;
            raw.extend_from_slice(&text_len.to_le_bytes());
            let run_count = u16::try_from(line.attrs.len()).ok()?;
            raw.extend_from_slice(&run_count.to_le_bytes());
        }

        // 3. Concatenated UTF-8 text plane (highly compressible by zstd)
        for line in lines {
            if !line.text.is_empty() {
                raw.extend_from_slice(line.text.as_bytes());
            }
        }

        // 4. Interned color palette (intern first into temp vec so we can write palette before runs)
        let mut palette = Vec::new();
        let mut map = HashMap::new();
        if allow_fallback {
            // Ensure index 0 is valid Foreground for overflow fallback.
            let _ = intern_color(
                Color::Named(NamedColor::Foreground),
                &mut palette,
                &mut map,
                true,
            );
        }

        let mut encoded_runs: Vec<(u16, u16, u16, u16)> = Vec::new();
        for line in lines {
            for run in &line.attrs {
                let fg_idx = intern_color(run.attr.fg, &mut palette, &mut map, allow_fallback)?;
                let bg_idx = intern_color(run.attr.bg, &mut palette, &mut map, allow_fallback)?;
                encoded_runs.push((run.len, fg_idx, bg_idx, run.attr.flags.bits()));
            }
        }

        let palette_len = u16::try_from(palette.len()).ok()?;
        raw.extend_from_slice(&palette_len.to_le_bytes());
        for color in &palette {
            match *color {
                Color::Named(n) => {
                    raw.push(0);
                    raw.extend_from_slice(&(n as u16).to_le_bytes());
                }
                Color::Indexed(i) => {
                    raw.push(1);
                    raw.push(i);
                }
                Color::Spec(rgb) => {
                    raw.push(2);
                    raw.push(rgb.r);
                    raw.push(rgb.g);
                    raw.push(rgb.b);
                }
            }
        }

        // 5. All attribute runs plane
        for (len, fg_idx, bg_idx, flags_bits) in encoded_runs {
            raw.extend_from_slice(&len.to_le_bytes());
            raw.extend_from_slice(&fg_idx.to_le_bytes());
            raw.extend_from_slice(&bg_idx.to_le_bytes());
            raw.extend_from_slice(&flags_bits.to_le_bytes());
        }

        let raw_len = raw.len();
        let blob = with_compressor(|comp| comp.compress(raw).ok())??;
        Some(CompressedChunk {
            seq,
            lines: lines.len(),
            raw_len,
            blob,
        })
    })
}

fn read_u8(data: &[u8], pos: &mut usize) -> Option<u8> {
    let b = *data.get(*pos)?;
    *pos += 1;
    Some(b)
}

fn read_u16(data: &[u8], pos: &mut usize) -> Option<u16> {
    let bytes = data.get(*pos..*pos + 2)?;
    *pos += 2;
    Some(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn read_u32(data: &[u8], pos: &mut usize) -> Option<u32> {
    let bytes = data.get(*pos..*pos + 4)?;
    *pos += 4;
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn decode_chunk(chunk: &CompressedChunk) -> Vec<CompactLine> {
    with_raw_scratch(|raw| {
        raw.reserve(chunk.raw_len);
        let ok = with_decompressor(|dec| dec.decompress_to_buffer(&chunk.blob, raw).ok())
            .flatten()
            .is_some();
        if !ok {
            return vec![CompactLine::default(); chunk.lines];
        }
        decode_raw_chunk(raw).unwrap_or_else(|| vec![CompactLine::default(); chunk.lines])
    })
}

fn decode_raw_chunk(data: &[u8]) -> Option<Vec<CompactLine>> {
    let mut pos = 0usize;
    let line_count = read_u16(data, &mut pos)? as usize;

    let mut metas = Vec::with_capacity(line_count);
    for _ in 0..line_count {
        let cell_count = read_u16(data, &mut pos)?;
        let text_len = read_u32(data, &mut pos)? as usize;
        let run_count = read_u16(data, &mut pos)? as usize;
        metas.push((cell_count, text_len, run_count));
    }

    let mut texts = Vec::with_capacity(line_count);
    for &(_, text_len, _) in &metas {
        if text_len == 0 {
            texts.push(String::new());
        } else {
            let slice = data.get(pos..pos + text_len)?;
            pos += text_len;
            texts.push(std::str::from_utf8(slice).ok()?.to_string());
        }
    }

    let palette_len = read_u16(data, &mut pos)? as usize;
    let mut palette = Vec::with_capacity(palette_len);
    for _ in 0..palette_len {
        let tag = read_u8(data, &mut pos)?;
        let color = match tag {
            0 => Color::Named(named_color_from_u16(read_u16(data, &mut pos)?)),
            1 => Color::Indexed(read_u8(data, &mut pos)?),
            2 => {
                let r = read_u8(data, &mut pos)?;
                let g = read_u8(data, &mut pos)?;
                let b = read_u8(data, &mut pos)?;
                Color::Spec(Rgb { r, g, b })
            }
            _ => return None,
        };
        palette.push(color);
    }

    let mut out = Vec::with_capacity(line_count);
    for ((cell_count, _, run_count), text) in metas.into_iter().zip(texts) {
        let mut attrs = if run_count > 0 {
            Vec::with_capacity(run_count)
        } else {
            Vec::new()
        };
        for _ in 0..run_count {
            let len = read_u16(data, &mut pos)?;
            let fg_idx = read_u16(data, &mut pos)? as usize;
            let bg_idx = read_u16(data, &mut pos)? as usize;
            let flags_bits = read_u16(data, &mut pos)?;
            let fg = palette
                .get(fg_idx)
                .copied()
                .unwrap_or(Color::Named(NamedColor::Foreground));
            let bg = palette
                .get(bg_idx)
                .copied()
                .unwrap_or(Color::Named(NamedColor::Background));
            let flags = Flags::from_bits_truncate(flags_bits);
            attrs.push(AttrRun {
                len,
                attr: CellAttr { fg, bg, flags },
            });
        }
        out.push(CompactLine {
            text,
            cell_count,
            attrs,
        });
    }
    Some(out)
}

/// Chunked, streaming planar+RLE+zstd scrollback ring buffer.
///
/// Recent lines live uncompressed in `hot` (up to `CHUNK_LINES`). Once full, `hot` is
/// compressed into an immutable chunk and pushed onto `chunks`. One recently accessed
/// chunk is cached for fast scrolling/searching without inflating alacritty's live grid.
pub(crate) struct CompactScrollback {
    max_lines: usize,
    chunks: VecDeque<CompressedChunk>,
    chunk_lines_total: usize,
    dropped_from_front: usize,
    hot: Vec<CompactLine>,
    next_seq: u64,
    cache: Option<(u64, Vec<CompactLine>)>,
}

impl CompactScrollback {
    pub fn new(max_lines: usize) -> Self {
        Self {
            max_lines,
            chunks: VecDeque::new(),
            chunk_lines_total: 0,
            dropped_from_front: 0,
            hot: Vec::new(),
            next_seq: 1,
            cache: None,
        }
    }

    pub fn len(&self) -> usize {
        self.chunk_lines_total
            .saturating_sub(self.dropped_from_front)
            .saturating_add(self.hot.len())
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn clear(&mut self) {
        self.chunks.clear();
        self.chunk_lines_total = 0;
        self.dropped_from_front = 0;
        self.hot.clear();
        self.cache = None;
    }

    pub fn clear_cache(&mut self) {
        self.cache = None;
    }

    pub fn push_row(&mut self, row: &Row<Cell>, cols: usize) {
        if self.max_lines == 0 {
            return;
        }
        self.push_line(CompactLine::from_grid_row(row, cols));
    }

    pub fn push_line(&mut self, line: CompactLine) {
        if self.max_lines == 0 {
            return;
        }
        self.hot.push(line);
        if self.hot.len() >= CHUNK_LINES {
            self.flush_hot();
        }
        self.enforce_cap();
    }

    fn alloc_seq(&mut self) -> u64 {
        let s = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        s
    }

    fn push_compressed_slice(&mut self, slice: &[CompactLine]) {
        if slice.is_empty() {
            return;
        }
        let seq = self.alloc_seq();
        if let Some(chunk) = encode_chunk_inner(slice, seq, slice.len() == 1) {
            self.chunk_lines_total += chunk.lines;
            self.chunks.push_back(chunk);
        } else if slice.len() > 1 {
            let mid = slice.len() / 2;
            self.push_compressed_slice(&slice[..mid]);
            self.push_compressed_slice(&slice[mid..]);
        }
    }

    fn flush_hot(&mut self) {
        if self.hot.is_empty() {
            return;
        }
        let batch = std::mem::take(&mut self.hot);
        self.push_compressed_slice(&batch);
    }

    fn enforce_cap(&mut self) {
        while self.len() > self.max_lines {
            let excess = self.len() - self.max_lines;
            if let Some(front) = self.chunks.front() {
                let remaining_in_front = front.lines.saturating_sub(self.dropped_from_front);
                if excess >= remaining_in_front {
                    let popped = self.chunks.pop_front().unwrap();
                    self.chunk_lines_total = self.chunk_lines_total.saturating_sub(popped.lines);
                    self.dropped_from_front = 0;
                    if self.cache.as_ref().is_some_and(|(s, _)| *s == popped.seq) {
                        self.cache = None;
                    }
                } else {
                    self.dropped_from_front += excess;
                    break;
                }
            } else {
                let drain_n = excess.min(self.hot.len());
                self.hot.drain(0..drain_n);
                break;
            }
        }
    }

    pub fn pop_newest(&mut self) -> Option<CompactLine> {
        if let Some(line) = self.hot.pop() {
            return Some(line);
        }
        let chunk = self.chunks.pop_back()?;
        let mut lines = if self.cache.as_ref().is_some_and(|(s, _)| *s == chunk.seq) {
            self.cache.take().unwrap().1
        } else {
            decode_chunk(&chunk)
        };
        self.chunk_lines_total = self.chunk_lines_total.saturating_sub(chunk.lines);
        if self.chunks.is_empty() && self.dropped_from_front > 0 {
            let drop_n = self.dropped_from_front.min(lines.len());
            lines.drain(0..drop_n);
            self.dropped_from_front = 0;
        }
        self.hot = lines;
        self.hot.pop()
    }

    /// Returns the line at logical index `idx` (`0` = oldest retained, `len() - 1` = newest).
    pub fn get_line(&mut self, idx: usize) -> Option<&CompactLine> {
        let chunk_live = self.chunk_lines_total.saturating_sub(self.dropped_from_front);
        if idx >= chunk_live {
            return self.hot.get(idx - chunk_live);
        }

        let mut raw_idx = self.dropped_from_front + idx;
        let mut target_seq = None;
        let mut in_chunk = 0usize;
        let mut target_chunk_idx = 0usize;
        for (ci, chunk) in self.chunks.iter().enumerate() {
            if raw_idx < chunk.lines {
                target_seq = Some(chunk.seq);
                in_chunk = raw_idx;
                target_chunk_idx = ci;
                break;
            }
            raw_idx -= chunk.lines;
        }
        let seq = target_seq?;
        let need_decode = self.cache.as_ref().is_none_or(|(s, _)| *s != seq);
        if need_decode {
            let decoded = decode_chunk(&self.chunks[target_chunk_idx]);
            self.cache = Some((seq, decoded));
        }
        self.cache.as_ref()?.1.get(in_chunk)
    }

    /// Returns the line at `offset_from_bottom` (`1` = most recent history line `Line(-1)`,
    /// `len()` = oldest retained line).
    pub fn get_line_from_end(&mut self, offset_from_bottom: usize) -> Option<&CompactLine> {
        let total = self.len();
        if offset_from_bottom == 0 || offset_from_bottom > total {
            return None;
        }
        self.get_line(total - offset_from_bottom)
    }

    /// Streams logical lines in `start_idx..end_idx` without mutating the chunk cache.
    pub fn for_each_range(
        &self,
        start_idx: usize,
        end_idx: usize,
        mut f: impl FnMut(&CompactLine),
    ) {
        let total = self.len();
        let start = start_idx.min(total);
        let end = end_idx.min(total);
        if start >= end {
            return;
        }

        let chunk_live = self.chunk_lines_total.saturating_sub(self.dropped_from_front);
        if start < chunk_live {
            let want_end_in_chunks = end.min(chunk_live);
            let mut logical_pos = 0usize;
            for (ci, chunk) in self.chunks.iter().enumerate() {
                let skip_front = if ci == 0 { self.dropped_from_front } else { 0 };
                let live_in_chunk = chunk.lines.saturating_sub(skip_front);
                let chunk_start = logical_pos;
                let chunk_end = logical_pos + live_in_chunk;
                logical_pos = chunk_end;

                if chunk_end <= start {
                    continue;
                }
                if chunk_start >= want_end_in_chunks {
                    break;
                }

                let local_start = start.saturating_sub(chunk_start) + skip_front;
                let local_end = want_end_in_chunks.min(chunk_end) - chunk_start + skip_front;
                if let Some((cached_seq, cached_lines)) = &self.cache {
                    if *cached_seq == chunk.seq {
                        for line in &cached_lines[local_start.min(cached_lines.len())..local_end.min(cached_lines.len())] {
                            f(line);
                        }
                        continue;
                    }
                }
                let decoded = decode_chunk(chunk);
                for line in &decoded[local_start.min(decoded.len())..local_end.min(decoded.len())] {
                    f(line);
                }
            }
        }

        if end > chunk_live {
            let hot_start = start.saturating_sub(chunk_live);
            let hot_end = (end - chunk_live).min(self.hot.len());
            for line in &self.hot[hot_start..hot_end] {
                f(line);
            }
        }
    }

    /// Reflows all retained scrollback lines to `new_cols`, respecting `WRAPLINE` and wide chars.
    pub fn reflow(&mut self, new_cols: usize) {
        let new_cols = new_cols.max(1);
        if self.is_empty() {
            return;
        }

        let old_chunks = std::mem::take(&mut self.chunks);
        let old_dropped = self.dropped_from_front;
        let old_hot = std::mem::take(&mut self.hot);
        self.chunk_lines_total = 0;
        self.dropped_from_front = 0;
        self.cache = None;

        let mut next = CompactScrollback::new(self.max_lines);
        let mut logical: Vec<(char, CellAttr)> = Vec::new();
        let mut continuing_wrap = false;

        let mut process_line = |line: CompactLine| {
            let wrapped = line.is_wrapped();
            if !continuing_wrap {
                logical.clear();
            }
            for (_, ch, mut attr) in line.iter_cells() {
                if wrapped {
                    attr.flags.remove(Flags::WRAPLINE);
                }
                logical.push((ch, attr));
            }
            if wrapped {
                if logical
                    .last()
                    .is_some_and(|(_, a)| a.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER))
                {
                    logical.pop();
                }
                continuing_wrap = true;
                return;
            }
            continuing_wrap = false;
            emit_reflowed_logical(&logical, new_cols, &mut next);
            logical.clear();
        };

        for (ci, chunk) in old_chunks.into_iter().enumerate() {
            let mut lines = decode_chunk(&chunk);
            if ci == 0 && old_dropped > 0 {
                let d = old_dropped.min(lines.len());
                lines.drain(0..d);
            }
            for line in lines {
                process_line(line);
            }
        }
        for line in old_hot {
            process_line(line);
        }
        if continuing_wrap && !logical.is_empty() {
            emit_reflowed_logical(&logical, new_cols, &mut next);
        }

        *self = next;
    }

    #[cfg(test)]
    pub fn approx_compressed_bytes(&self) -> usize {
        self.chunks.iter().map(|c| c.blob.len()).sum()
    }
}

fn emit_reflowed_logical(
    logical: &[(char, CellAttr)],
    new_cols: usize,
    out: &mut CompactScrollback,
) {
    if logical.is_empty() {
        out.push_line(CompactLine::default());
        return;
    }
    if logical.len() <= new_cols {
        out.push_line(CompactLine::from_cells(logical));
        return;
    }

    let mut pos = 0usize;
    let mut row_buf: Vec<(char, CellAttr)> = Vec::with_capacity(new_cols);
    while pos < logical.len() {
        let rem = logical.len() - pos;
        if rem <= new_cols {
            out.push_line(CompactLine::from_cells(&logical[pos..]));
            break;
        }
        let end = pos + new_cols;
        row_buf.clear();
        if new_cols >= 2 && logical[end - 1].1.flags.contains(Flags::WIDE_CHAR) {
            row_buf.extend_from_slice(&logical[pos..end - 1]);
            row_buf.push((
                ' ',
                CellAttr {
                    fg: Color::Named(NamedColor::Foreground),
                    bg: Color::Named(NamedColor::Background),
                    flags: Flags::LEADING_WIDE_CHAR_SPACER | Flags::WRAPLINE,
                },
            ));
            pos = end - 1;
        } else {
            row_buf.extend_from_slice(&logical[pos..end]);
            if let Some((_, attr)) = row_buf.last_mut() {
                attr.flags.insert(Flags::WRAPLINE);
            }
            pos = end;
        }
        out.push_line(CompactLine::from_cells(&row_buf));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_line(s: &str, fg: Color, bg: Color, flags: Flags) -> CompactLine {
        let cells: Vec<(char, CellAttr)> = s
            .chars()
            .map(|ch| (ch, CellAttr { fg, bg, flags }))
            .collect();
        CompactLine::from_cells(&cells)
    }

    #[test]
    fn chunking_cap_pop_and_for_each_roundtrip() {
        let mut sb = CompactScrollback::new(300);
        for i in 0..450 {
            let fg = match i % 3 {
                0 => Color::Named(NamedColor::Red),
                1 => Color::Indexed((i % 256) as u8),
                _ => Color::Spec(Rgb {
                    r: (i % 255) as u8,
                    g: 120,
                    b: 200,
                }),
            };
            let flags = if i % 5 == 0 {
                Flags::BOLD | Flags::ITALIC
            } else {
                Flags::empty()
            };
            sb.push_line(mk_line(
                &format!("row_{i:04} hello world"),
                fg,
                Color::Named(NamedColor::Background),
                flags,
            ));
        }

        assert_eq!(sb.len(), 300);
        assert_eq!(sb.get_line(0).unwrap().text, "row_0150 hello world");
        assert_eq!(sb.get_line(299).unwrap().text, "row_0449 hello world");
        assert_eq!(
            sb.get_line_from_end(1).unwrap().text,
            "row_0449 hello world"
        );
        assert_eq!(
            sb.get_line_from_end(300).unwrap().text,
            "row_0150 hello world"
        );
        assert!(sb.get_line_from_end(301).is_none());

        // Check color/flag fidelity across chunk boundaries
        let l0 = sb.get_line(0).unwrap();
        let (_, _, a0) = l0.iter_cells().next().unwrap();
        assert_eq!(a0.fg, Color::Named(NamedColor::Red));
        assert!(a0.flags.contains(Flags::BOLD | Flags::ITALIC));

        let l1 = sb.get_line(1).unwrap();
        let (_, _, a1) = l1.iter_cells().next().unwrap();
        assert_eq!(a1.fg, Color::Indexed(151));

        let l2 = sb.get_line(2).unwrap();
        let (_, _, a2) = l2.iter_cells().next().unwrap();
        assert_eq!(a2.fg, Color::Spec(Rgb { r: 152, g: 120, b: 200 }));

        // Streaming range across chunk boundary and into hot tail
        let mut collected = Vec::new();
        sb.for_each_range(120, 290, |line| collected.push(line.text.clone()));
        assert_eq!(collected.len(), 170);
        assert_eq!(collected[0], "row_0270 hello world");
        assert_eq!(collected[169], "row_0439 hello world");

        // Pop newest spans across chunk boundaries and honors dropped_from_front
        let mut popped = Vec::new();
        while let Some(line) = sb.pop_newest() {
            popped.push(line.text);
        }
        assert_eq!(popped.len(), 300);
        assert_eq!(popped[0], "row_0449 hello world");
        assert_eq!(popped[299], "row_0150 hello world");
        assert!(sb.is_empty());
    }

    #[test]
    fn reflow_wraps_unwraps_and_preserves_wide_chars() {
        let mut sb = CompactScrollback::new(100);
        let mut long = Vec::new();
        for ch in "0123456789abcdefghij".chars() {
            long.push((ch, CellAttr::default()));
        }
        sb.push_line(CompactLine::from_cells(&long));
        sb.push_line(mk_line(
            "tail",
            Color::Named(NamedColor::Foreground),
            Color::Named(NamedColor::Background),
            Flags::empty(),
        ));

        // Shrink 20 -> 8: splits into 8, 8 (wrapped), 4 + "tail"
        sb.reflow(8);
        assert_eq!(sb.len(), 4);
        assert_eq!(sb.get_line(0).unwrap().text, "01234567");
        assert!(sb.get_line(0).unwrap().is_wrapped());
        assert_eq!(sb.get_line(1).unwrap().text, "89abcdef");
        assert!(sb.get_line(1).unwrap().is_wrapped());
        assert_eq!(sb.get_line(2).unwrap().text, "ghij");
        assert!(!sb.get_line(2).unwrap().is_wrapped());
        assert_eq!(sb.get_line(3).unwrap().text, "tail");

        // Grow back 8 -> 20: re-joins wrapped lines
        sb.reflow(20);
        assert_eq!(sb.len(), 2);
        assert_eq!(sb.get_line(0).unwrap().text, "0123456789abcdefghij");
        assert!(!sb.get_line(0).unwrap().is_wrapped());
        assert_eq!(sb.get_line(1).unwrap().text, "tail");

        // Wide char at odd column boundary must move cleanly onto next row
        let mut sb_w = CompactScrollback::new(100);
        let mut wc = vec![
            ('a', CellAttr::default()),
            ('b', CellAttr::default()),
            (
                '漢',
                CellAttr {
                    flags: Flags::WIDE_CHAR,
                    ..CellAttr::default()
                },
            ),
            (
                ' ',
                CellAttr {
                    flags: Flags::WIDE_CHAR_SPACER,
                    ..CellAttr::default()
                },
            ),
            ('z', CellAttr::default()),
        ];
        sb_w.push_line(CompactLine::from_cells(&wc));
        sb_w.reflow(3);
        assert_eq!(sb_w.len(), 2);
        assert!(sb_w.get_line(0).unwrap().is_wrapped());
        assert!(sb_w
            .get_line(0)
            .unwrap()
            .iter_cells()
            .last()
            .unwrap()
            .2
            .flags
            .contains(Flags::LEADING_WIDE_CHAR_SPACER));
        assert_eq!(sb_w.get_line(1).unwrap().text, "漢 z");
        wc.clear();
    }

    #[test]
    fn blank_lines_do_not_allocate_and_compression_shrinks_10k_lines() {
        let mut sb = CompactScrollback::new(10_000);
        let blank = CompactLine::default();
        assert_eq!(blank.text.capacity(), 0);
        assert_eq!(blank.attrs.capacity(), 0);

        for i in 0..10_000 {
            let line = format!("line {i} some longer text to fill the columns xxxxxxxxxxxxxxxxxxxxxxxxxxxxxx");
            sb.push_line(mk_line(
                &line,
                Color::Named(NamedColor::Foreground),
                Color::Named(NamedColor::Background),
                Flags::empty(),
            ));
        }
        assert_eq!(sb.len(), 10_000);
        let compressed = sb.approx_compressed_bytes();
        // 10k x ~80-byte lines compressed planar+RLE+zstd should be well under 500 KB (vs 42 MB alacritty grid!)
        assert!(
            compressed < 500 * 1024,
            "expected < 500 KB compressed for 10k lines, got {compressed} bytes"
        );
    }
}
