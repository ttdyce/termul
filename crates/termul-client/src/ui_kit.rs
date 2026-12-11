use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Widget};
use termul_core::{NerdFontsMode, Rgb, Theme};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GlyphTier {
    Nerd,
    Unicode,
    Ascii,
}

#[derive(Clone, Copy, Debug)]
pub struct Glyphs {
    pub tier: GlyphTier,
    pub cap_l: &'static str,
    pub cap_r: &'static str,
    pub window: &'static str,
    pub pin: &'static str,
    pub star: &'static str,
    pub archive: &'static str,
    pub ssh: &'static str,
    pub warn: &'static str,
    pub split: &'static str,
    pub zoom: &'static str,
    pub prompt: &'static str,
    pub search: &'static str,
    pub scroll_up: &'static str,
    pub dot_on: &'static str,
    pub dot_off: &'static str,
    pub sel_bar: &'static str,
    pub enter: &'static str,
    pub shift_enter: &'static str,
    pub up_down: &'static str,
    pub sep: &'static str,
    pub prefix: &'static str,
    pub rounded: bool,
}

impl Glyphs {
    pub fn for_tier(tier: GlyphTier) -> Self {
        match tier {
            GlyphTier::Nerd => Self {
                tier,
                cap_l: "\u{e0b6}",
                cap_r: "\u{e0b4}",
                window: "\u{f2d0}",
                pin: "\u{f08d}",
                star: "\u{f005}",
                archive: "\u{f187}",
                ssh: "⇄",
                warn: "\u{f071}",
                split: "\u{f0db}",
                zoom: "\u{f065}",
                prompt: "❯",
                search: "\u{f002}",
                scroll_up: "\u{f062}",
                dot_on: "●",
                dot_off: "○",
                sel_bar: "▌",
                enter: "↵",
                shift_enter: "⇧↵",
                up_down: "↑↓",
                sep: "│",
                prefix: "\u{f11c}",
                rounded: true,
            },
            GlyphTier::Unicode => Self {
                tier,
                cap_l: "",
                cap_r: "",
                window: "",
                pin: "◆",
                star: "★",
                archive: "▤",
                ssh: "⇄",
                warn: "▲",
                split: "⊞",
                zoom: "",
                prompt: "❯",
                search: "",
                scroll_up: "↑",
                dot_on: "●",
                dot_off: "○",
                sel_bar: "▌",
                enter: "↵",
                shift_enter: "⇧↵",
                up_down: "↑↓",
                sep: "│",
                prefix: "",
                rounded: true,
            },
            GlyphTier::Ascii => Self {
                tier,
                cap_l: "",
                cap_r: "",
                window: "",
                pin: "^",
                star: "*",
                archive: "A",
                ssh: "SSH",
                warn: "!",
                split: "+",
                zoom: "",
                prompt: ">",
                search: "",
                scroll_up: "^",
                dot_on: "*",
                dot_off: "o",
                sel_bar: ">",
                enter: "Enter",
                shift_enter: "S-Enter",
                up_down: "Up/Dn",
                sep: "|",
                prefix: "",
                rounded: false,
            },
        }
    }

    pub fn resolve(mode: NerdFontsMode) -> Self {
        match mode {
            NerdFontsMode::True => Self::for_tier(GlyphTier::Nerd),
            NerdFontsMode::False => Self::for_tier(GlyphTier::Ascii),
            NerdFontsMode::Auto => {
                let term_prog = std::env::var("TERM_PROGRAM")
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let term = std::env::var("TERM")
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let is_nerd = term_prog.contains("ghostty")
                    || term_prog.contains("wezterm")
                    || term.contains("kitty")
                    || term.contains("ghostty")
                    || std::env::var_os("KITTY_WINDOW_ID").is_some_and(|v| !v.is_empty());
                if is_nerd {
                    return Self::for_tier(GlyphTier::Nerd);
                }

                let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
                    .iter()
                    .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
                    .unwrap_or_default()
                    .to_ascii_uppercase();
                if locale.contains("UTF-8") || locale.contains("UTF8") {
                    Self::for_tier(GlyphTier::Unicode)
                } else {
                    Self::for_tier(GlyphTier::Ascii)
                }
            }
        }
    }
}

pub(crate) fn icon_prefix(g: &str) -> String {
    if g.is_empty() {
        String::new()
    } else {
        format!("{g} ")
    }
}

pub(crate) fn rgb(c: Rgb) -> Color {
    Color::Rgb(c.0, c.1, c.2)
}

pub(crate) fn put_str(
    buf: &mut Buffer,
    start_x: u16,
    y: u16,
    text: &str,
    style: Style,
    max_x: u16,
) {
    let _ = put_str_end(buf, start_x, y, text, style, max_x);
}

pub(crate) fn put_str_end(
    buf: &mut Buffer,
    start_x: u16,
    y: u16,
    text: &str,
    style: Style,
    max_x: u16,
) -> u16 {
    let max_x = max_x.min(buf.area.right());
    if y >= buf.area.bottom() || y < buf.area.y || start_x >= max_x {
        return start_x.min(max_x);
    }

    // If starting on the trailing spacer of a pre-existing wide char, blank its leading half
    // so the wide glyph does not visually bleed over `start_x`.
    if start_x > buf.area.x && buf.cell((start_x, y)).is_some_and(|c| c.skip) {
        if let Some(prev) = buf.cell_mut((start_x - 1, y)) {
            prev.set_skip(false);
            prev.set_symbol(" ");
        }
    }

    let mut x = start_x;
    for raw_ch in text.chars() {
        let ch = if raw_ch.is_control() { ' ' } else { raw_ch };
        let cw = match UnicodeWidthChar::width(ch) {
            Some(0) => continue, // Skip zero-width combining marks / variation selectors to avoid cursor drift
            Some(w) => w as u16,
            None => 1,
        };
        if x.saturating_add(cw) > max_x {
            break;
        }
        if let Some(cell) = buf.cell_mut((x, y)) {
            cell.set_skip(false);
            let mut tmp = [0u8; 4];
            cell.set_symbol(ch.encode_utf8(&mut tmp));
            cell.set_style(style);
        }
        if cw == 2 && x + 1 < max_x {
            if let Some(spacer) = buf.cell_mut((x + 1, y)) {
                spacer.set_symbol(" ");
                spacer.set_style(style);
                spacer.set_skip(true);
            }
        }
        x = x.saturating_add(cw);
    }

    // If we stopped right after overwriting the leading cell of an old wide char,
    // clear the orphaned trailing spacer so it doesn't leave stale screen fragments.
    if x < buf.area.right() && buf.cell((x, y)).is_some_and(|c| c.skip) {
        if let Some(orphaned) = buf.cell_mut((x, y)) {
            orphaned.set_skip(false);
            orphaned.set_symbol(" ");
        }
    }
    x
}

/// Truncates `s` on UTF-8 char boundaries so its Unicode display width is at most `max_width`.
pub(crate) fn truncate_to_width(s: &str, max_width: usize) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    for ch in s.chars() {
        let ch = if ch.is_control() { ' ' } else { ch };
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + cw > max_width {
            break;
        }
        out.push(ch);
        used += cw;
    }
    out
}

/// Truncates `s` to fit within `max_cols` display columns, appending `…` when truncated.
pub(crate) fn truncate_width(s: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    let clean: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if clean.width() <= max_cols {
        return clean;
    }
    let mut out = truncate_to_width(&clean, max_cols.saturating_sub(1));
    out.push('…');
    out
}

pub(crate) fn fill_row(buf: &mut Buffer, x: u16, y: u16, w: u16, style: Style) {
    if y < buf.area.y || y >= buf.area.bottom() || x >= buf.area.right() || w == 0 {
        return;
    }
    let start_x = x.max(buf.area.x);
    let end_x = x.saturating_add(w).min(buf.area.right());
    for cx in start_x..end_x {
        if let Some(cell) = buf.cell_mut((cx, y)) {
            cell.set_skip(false);
            cell.set_symbol(" ");
            cell.set_style(style);
        }
    }
}

pub(crate) fn put_spans(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    spans: &[(String, Style)],
    max_x: u16,
) -> u16 {
    let mut cx = x;
    for (text, style) in spans {
        if cx >= max_x {
            break;
        }
        cx = put_str_end(buf, cx, y, text, *style, max_x);
    }
    cx
}

pub(crate) fn spans_width(spans: &[(String, Style)]) -> u16 {
    let total: usize = spans.iter().map(|(t, _)| t.width()).sum();
    total.min(u16::MAX as usize) as u16
}

pub(crate) fn hint_spans(theme: &Theme, hints: &[(&str, &str)]) -> Vec<(String, Style)> {
    let mut out = Vec::new();
    let key_style = Style::default()
        .fg(rgb(theme.bar_fg))
        .add_modifier(Modifier::BOLD);
    let label_style = Style::default().fg(rgb(theme.muted));
    for (i, (key, label)) in hints.iter().enumerate() {
        if i > 0 {
            out.push(("  ".to_string(), label_style));
        }
        out.push(((*key).to_string(), key_style));
        if !label.is_empty() {
            out.push((format!(" {label}"), label_style));
        }
    }
    out
}

pub(crate) fn draw_shadow(buf: &mut Buffer, modal: Rect, area: Rect, theme: &Theme) {
    if modal.width == 0
        || modal.height == 0
        || modal.width >= area.width
        || modal.height >= area.height
    {
        return;
    }
    let shadow_bg = rgb(theme.shadow);
    let shadow_fg = rgb(theme.muted);

    let bottom_y = modal.bottom();
    if bottom_y < area.bottom() {
        let start_x = modal.x.saturating_add(1);
        let end_x = modal.right().min(area.right().saturating_sub(1));
        for sx in start_x..=end_x {
            if let Some(cell) = buf.cell_mut((sx, bottom_y)) {
                cell.set_bg(shadow_bg);
                cell.set_fg(shadow_fg);
            }
        }
    }

    let right_x = modal.right();
    if right_x < area.right() {
        let start_y = modal.y.saturating_add(1);
        let end_y = modal.bottom().min(area.bottom().saturating_sub(1));
        for sy in start_y..=end_y {
            if let Some(cell) = buf.cell_mut((right_x, sy)) {
                cell.set_bg(shadow_bg);
                cell.set_fg(shadow_fg);
            }
        }
    }
}

pub(crate) fn modal_rect(area: Rect, want_w: u16, want_h: u16, upper_third: bool) -> Rect {
    let mut w = want_w.min(area.width.saturating_sub(4));
    if w < 20 {
        w = area.width;
    }
    let mut h = want_h.min(area.height.saturating_sub(2));
    if h < 5 {
        h = area.height;
    }
    let x = area.x.saturating_add(area.width.saturating_sub(w) / 2);
    let div = if upper_third { 3 } else { 2 };
    let y = area.y.saturating_add(area.height.saturating_sub(h) / div);
    Rect::new(x, y, w, h).intersection(area)
}

pub(crate) struct ModalSpec<'a> {
    pub title: &'a str,
    pub icon: &'a str,
    pub badge: Option<String>,
    pub border: Rgb,
    pub input: Option<(&'a str, &'a str)>,
    pub hints: &'a [(&'a str, &'a str)],
}

pub(crate) struct ModalLayout {
    pub body: Rect,
    pub cursor: Option<(u16, u16)>,
}

pub(crate) fn draw_modal(
    buf: &mut Buffer,
    area: Rect,
    modal: Rect,
    theme: &Theme,
    glyphs: &Glyphs,
    spec: &ModalSpec<'_>,
) -> ModalLayout {
    if modal.width == 0 || modal.height == 0 {
        return ModalLayout {
            body: Rect::default(),
            cursor: None,
        };
    }

    draw_shadow(buf, modal, area, theme);
    Clear.render(modal, buf);

    let border_type = if glyphs.rounded {
        BorderType::Rounded
    } else {
        BorderType::Plain
    };
    let border_style = Style::default()
        .fg(rgb(spec.border))
        .bg(rgb(theme.overlay_bg));
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_type(border_type)
        .border_style(border_style)
        .style(
            Style::default()
                .bg(rgb(theme.overlay_bg))
                .fg(rgb(theme.bar_fg)),
        );

    let title_str = format!(" {}{} ", icon_prefix(spec.icon), spec.title);
    block = block.title_top(Line::from(Span::styled(
        title_str,
        Style::default()
            .fg(rgb(spec.border))
            .bg(rgb(theme.overlay_bg))
            .add_modifier(Modifier::BOLD),
    )));

    if let Some(ref badge) = spec.badge {
        block = block.title_top(
            Line::from(Span::styled(
                format!(" {badge} "),
                Style::default()
                    .fg(rgb(theme.muted))
                    .bg(rgb(theme.overlay_bg)),
            ))
            .right_aligned(),
        );
    }

    if !spec.hints.is_empty() {
        let mut r_spans = Vec::new();
        let pad_st = Style::default()
            .fg(rgb(theme.muted))
            .bg(rgb(theme.overlay_bg));
        r_spans.push(Span::styled(" ", pad_st));
        for (text, st) in hint_spans(theme, spec.hints) {
            r_spans.push(Span::styled(text, st.bg(rgb(theme.overlay_bg))));
        }
        r_spans.push(Span::styled(" ", pad_st));
        block = block.title_bottom(Line::from(r_spans).centered());
    }

    let inner = block.inner(modal);
    block.render(modal, buf);

    if let Some((query, placeholder)) = spec.input {
        if inner.height >= 1 && inner.width > 0 {
            let prompt_x = inner.x.saturating_add(1);
            let prompt_text = format!("{} ", glyphs.prompt);
            let prompt_style = Style::default()
                .fg(rgb(theme.accent))
                .bg(rgb(theme.overlay_bg))
                .add_modifier(Modifier::BOLD);
            let text_x = put_str_end(buf, prompt_x, inner.y, &prompt_text, prompt_style, inner.right());
            if query.is_empty() {
                put_str(
                    buf,
                    text_x,
                    inner.y,
                    placeholder,
                    Style::default()
                        .fg(rgb(theme.muted))
                        .bg(rgb(theme.overlay_bg))
                        .add_modifier(Modifier::ITALIC),
                    inner.right(),
                );
            } else {
                put_str(
                    buf,
                    text_x,
                    inner.y,
                    query,
                    Style::default()
                        .fg(rgb(theme.bar_fg))
                        .bg(rgb(theme.overlay_bg)),
                    inner.right(),
                );
            }

            let cx = inner
                .x
                .saturating_add(1)
                .saturating_add(glyphs.prompt.width() as u16)
                .saturating_add(1)
                .saturating_add(query.width() as u16)
                .min(inner.right().saturating_sub(1))
                .min(area.width.saturating_sub(1))
                .max(inner.x);

            if inner.height >= 2 {
                let sep_y = inner.y.saturating_add(1);
                let (l_sym, m_sym, r_sym) = if glyphs.tier == GlyphTier::Ascii {
                    ("+", "-", "+")
                } else {
                    ("├", "─", "┤")
                };
                if let Some(c) = buf.cell_mut((modal.x, sep_y)) {
                    c.set_skip(false);
                    c.set_symbol(l_sym);
                    c.set_style(border_style);
                }
                for sx in modal.x.saturating_add(1)..modal.right().saturating_sub(1) {
                    if let Some(c) = buf.cell_mut((sx, sep_y)) {
                        c.set_skip(false);
                        c.set_symbol(m_sym);
                        c.set_style(border_style);
                    }
                }
                let rx = modal.right().saturating_sub(1);
                if rx > modal.x {
                    if let Some(c) = buf.cell_mut((rx, sep_y)) {
                        c.set_skip(false);
                        c.set_symbol(r_sym);
                        c.set_style(border_style);
                    }
                }
            }

            let body_y = inner.y.saturating_add(2).min(inner.bottom());
            let body_h = inner.height.saturating_sub(2);
            ModalLayout {
                body: Rect::new(inner.x, body_y, inner.width, body_h),
                cursor: Some((cx, inner.y)),
            }
        } else {
            ModalLayout {
                body: Rect::new(inner.x, inner.y, 0, 0),
                cursor: None,
            }
        }
    } else {
        ModalLayout {
            body: inner,
            cursor: None,
        }
    }
}

pub(crate) fn draw_list_row(
    buf: &mut Buffer,
    row: Rect,
    theme: &Theme,
    glyphs: &Glyphs,
    selected: bool,
    left: &[(String, Style)],
    right: &[(String, Style)],
) {
    if row.height == 0 || row.width == 0 {
        return;
    }
    let row_bg = if selected {
        theme.selection_bg
    } else {
        theme.overlay_bg
    };
    let row_bg_color = rgb(row_bg);
    fill_row(
        buf,
        row.x,
        row.y,
        row.width,
        Style::default().fg(rgb(theme.bar_fg)).bg(row_bg_color),
    );

    if selected {
        put_str(
            buf,
            row.x,
            row.y,
            glyphs.sel_bar,
            Style::default().fg(rgb(theme.accent)).bg(row_bg_color),
            row.right(),
        );
    }

    let left_x = row.x.saturating_add(2);
    if left_x >= row.right() {
        return;
    }

    let right_end = row.right().saturating_sub(1);
    let right_w = spans_width(right);
    let avail_total = right_end.saturating_sub(left_x);
    let show_right = !right.is_empty() && avail_total > right_w.saturating_add(3);

    let left_max_x = if show_right {
        right_end.saturating_sub(right_w).saturating_sub(2)
    } else {
        row.right()
    };

    let mut cx = left_x;
    for (idx, (text, style)) in left.iter().enumerate() {
        if cx >= left_max_x {
            break;
        }
        let mut st = *style;
        if st.bg.is_none() {
            st = st.bg(row_bg_color);
        }
        if selected && idx == 0 {
            st = st.add_modifier(Modifier::BOLD);
        }
        let rem = left_max_x.saturating_sub(cx) as usize;
        if text.width() > rem {
            let truncated = truncate_width(text, rem);
            put_str(buf, cx, row.y, &truncated, st, left_max_x);
            break;
        } else {
            cx = put_str_end(buf, cx, row.y, text, st, left_max_x);
        }
    }

    if show_right {
        let mut rx = right_end.saturating_sub(right_w);
        for (text, style) in right {
            if rx >= right_end {
                break;
            }
            let mut st = *style;
            if st.bg.is_none() {
                st = st.bg(row_bg_color);
            }
            rx = put_str_end(buf, rx, row.y, text, st, right_end);
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_scrollbar(
    buf: &mut Buffer,
    x: u16,
    body: Rect,
    total: usize,
    start: usize,
    visible: usize,
    theme: &Theme,
    glyphs: &Glyphs,
) {
    if total <= visible || visible == 0 || body.height == 0 || x >= buf.area.right() {
        return;
    }
    let vis = (body.height as usize).min(visible);
    if vis == 0 {
        return;
    }
    let thumb_len = (vis * vis / total).max(1).min(vis);
    let thumb_start = (start * vis / total).min(vis.saturating_sub(thumb_len));
    let sym = if glyphs.tier == GlyphTier::Ascii {
        "#"
    } else {
        "┃"
    };
    let st = Style::default()
        .fg(rgb(theme.accent))
        .bg(rgb(theme.overlay_bg));
    for i in 0..thumb_len {
        let py = body.y.saturating_add((thumb_start + i) as u16);
        if py >= body.bottom() || py >= buf.area.bottom() {
            break;
        }
        if let Some(cell) = buf.cell_mut((x, py)) {
            cell.set_skip(false);
            cell.set_symbol(sym);
            cell.set_style(st);
        }
    }
}

pub(crate) fn chip_width(spans: &[(String, Style)], glyphs: &Glyphs) -> u16 {
    let cap_w = if glyphs.tier == GlyphTier::Nerd {
        glyphs.cap_l.width() + glyphs.cap_r.width()
    } else {
        0
    };
    let inner_w = spans_width(spans) as usize + 2;
    (cap_w + inner_w).min(u16::MAX as usize) as u16
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn chip(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    spans: &[(String, Style)],
    bg: Rgb,
    bar_bg: Rgb,
    glyphs: &Glyphs,
    max_x: u16,
) -> u16 {
    let bg_color = rgb(bg);
    let bar_bg_color = rgb(bar_bg);
    let mut all = Vec::with_capacity(spans.len() + 4);
    if glyphs.tier == GlyphTier::Nerd && !glyphs.cap_l.is_empty() {
        all.push((
            glyphs.cap_l.to_string(),
            Style::default().fg(bg_color).bg(bar_bg_color),
        ));
    }
    all.push((" ".to_string(), Style::default().bg(bg_color)));
    for (text, style) in spans {
        let mut st = *style;
        if st.bg.is_none() {
            st = st.bg(bg_color);
        }
        all.push((text.clone(), st));
    }
    all.push((" ".to_string(), Style::default().bg(bg_color)));
    if glyphs.tier == GlyphTier::Nerd && !glyphs.cap_r.is_empty() {
        all.push((
            glyphs.cap_r.to_string(),
            Style::default().fg(bg_color).bg(bar_bg_color),
        ));
    }
    put_spans(buf, x, y, &all, max_x)
}
