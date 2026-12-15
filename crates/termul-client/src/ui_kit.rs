use crate::overlays::TextInput;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Widget};
use termul_core::{glob_match, Axis, Config, NerdFontsMode, Rgb, Theme, ThemeColor};
use termul_proto::PreviewNode;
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
    pub notch: &'static str,
    pub workspace: &'static str,
    pub pin: &'static str,
    pub star: &'static str,
    pub archive: &'static str,
    pub ssh: &'static str,
    pub warn: &'static str,
    pub zoom: &'static str,
    pub search: &'static str,
    pub prompt: &'static str,
    pub scroll_up: &'static str,
    pub dot_on: &'static str,
    pub dot_off: &'static str,
    pub bullet: &'static str,
    pub sep: &'static str,
    pub h_rule: &'static str,
    pub focus_l: &'static str,
    pub focus_r: &'static str,
    pub focus_u: &'static str,
    pub focus_d: &'static str,
    pub arrow_ne: &'static str,
    pub swatch: &'static str,
    pub chev_l: &'static str,
    pub chev_r: &'static str,
    pub enter: &'static str,
    pub shift_enter: &'static str,
    pub up_down: &'static str,
    pub pill_l: &'static str,
    pub pill_r: &'static str,
    pub rounded: bool,
}

impl Glyphs {
    pub fn for_tier(tier: GlyphTier) -> Self {
        match tier {
            GlyphTier::Nerd => Self {
                tier,
                notch: "▎",
                workspace: "◇",
                pin: "◆",
                star: "★",
                archive: "\u{f187}",
                ssh: "⇄",
                warn: "▲",
                zoom: "⤢",
                search: "\u{f002}",
                prompt: "❯",
                scroll_up: "↑",
                dot_on: "●",
                dot_off: "○",
                bullet: "·",
                sep: "│",
                h_rule: "─",
                focus_l: "◂",
                focus_r: "▸",
                focus_u: "▴",
                focus_d: "▾",
                arrow_ne: "↗",
                swatch: "▪",
                chev_l: "‹",
                chev_r: "›",
                enter: "↵",
                shift_enter: "⇧↵",
                up_down: "↑↓",
                pill_l: "\u{e0b6}",
                pill_r: "\u{e0b4}",
                rounded: true,
            },
            GlyphTier::Unicode => Self {
                tier,
                notch: "▎",
                workspace: "◇",
                pin: "◆",
                star: "★",
                archive: "▤",
                ssh: "⇄",
                warn: "▲",
                zoom: "⤢",
                search: "⌕",
                prompt: "❯",
                scroll_up: "↑",
                dot_on: "●",
                dot_off: "○",
                bullet: "·",
                sep: "│",
                h_rule: "─",
                focus_l: "◂",
                focus_r: "▸",
                focus_u: "▴",
                focus_d: "▾",
                arrow_ne: "↗",
                swatch: "▪",
                chev_l: "‹",
                chev_r: "›",
                enter: "↵",
                shift_enter: "⇧↵",
                up_down: "↑↓",
                pill_l: "",
                pill_r: "",
                rounded: true,
            },
            GlyphTier::Ascii => Self {
                tier,
                notch: ">",
                workspace: "@",
                pin: "^",
                star: "*",
                archive: "A",
                ssh: "SSH",
                warn: "!",
                zoom: "Z",
                search: "/",
                prompt: ">",
                scroll_up: "^",
                dot_on: "*",
                dot_off: "o",
                bullet: ".",
                sep: "|",
                h_rule: "-",
                focus_l: "<",
                focus_r: ">",
                focus_u: "^",
                focus_d: "v",
                arrow_ne: "->",
                swatch: "#",
                chev_l: "<",
                chev_r: ">",
                enter: "Enter",
                shift_enter: "S-Enter",
                up_down: "Up/Dn",
                pill_l: "",
                pill_r: "",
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

pub(crate) fn theme_color(c: ThemeColor) -> Color {
    match c {
        ThemeColor::Reset => Color::Reset,
        ThemeColor::Indexed(i) => Color::Indexed(i),
        ThemeColor::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

pub(crate) fn blend_rgb(src: Rgb, dst: Rgb, weight: u8) -> Rgb {
    let w = weight as u16;
    let inv = 255u16 - w;
    Rgb(
        ((src.0 as u16 * inv + dst.0 as u16 * w) / 255) as u8,
        ((src.1 as u16 * inv + dst.1 as u16 * w) / 255) as u8,
        ((src.2 as u16 * inv + dst.2 as u16 * w) / 255) as u8,
    )
}

pub(crate) fn dim_color_toward(
    c: Color,
    target: Option<Rgb>,
    weight: u8,
    fallback_subtle: ThemeColor,
) -> Color {
    match (c, target) {
        (Color::Rgb(r, g, b), Some(dst)) => {
            let b = blend_rgb(Rgb(r, g, b), dst, weight);
            Color::Rgb(b.0, b.1, b.2)
        }
        (Color::Reset, Some(_)) => theme_color(fallback_subtle),
        (other, _) => other,
    }
}

/// Optical backdrop scrim behind floating modals: attenuates underlying RGB colors
/// toward `theme.scrim_base` and applies `Modifier::DIM` so overlays float cleanly.
pub(crate) fn apply_backdrop_scrim(buf: &mut Buffer, area: Rect, theme: &Theme) {
    let bounds = area.intersection(buf.area);
    if bounds.width == 0 || bounds.height == 0 {
        return;
    }
    for y in bounds.y..bounds.bottom() {
        for x in bounds.x..bounds.right() {
            let Some(cell) = buf.cell_mut((x, y)) else {
                continue;
            };
            if cell.skip {
                continue;
            }
            if let Some(base) = theme.scrim_base {
                let fg = match cell.fg {
                    Color::Rgb(r, g, b) => {
                        let b = blend_rgb(Rgb(r, g, b), base, 140);
                        Color::Rgb(b.0, b.1, b.2)
                    }
                    Color::Reset | Color::Indexed(_) => theme_color(theme.fg_subtle),
                    other => other,
                };
                let bg = match cell.bg {
                    Color::Rgb(r, g, b) => {
                        let b = blend_rgb(Rgb(r, g, b), base, 115);
                        Color::Rgb(b.0, b.1, b.2)
                    }
                    other => other,
                };
                cell.set_fg(fg);
                cell.set_bg(bg);
            }
            let mut m = cell.modifier;
            m.remove(Modifier::BOLD);
            m.insert(Modifier::DIM);
            cell.modifier = m;
        }
    }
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

pub(crate) fn fill_rect(buf: &mut Buffer, rect: Rect, style: Style) {
    let bounds = rect.intersection(buf.area);
    for ry in bounds.y..bounds.bottom() {
        fill_row(buf, bounds.x, ry, bounds.width, style);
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
        .fg(theme_color(theme.fg_muted))
        .add_modifier(Modifier::BOLD);
    let label_style = Style::default().fg(theme_color(theme.fg_subtle));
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

/// Splits `text` into contiguous runs highlighting char positions present in `indices`.
pub(crate) fn highlight_spans(
    text: &str,
    indices: &[u32],
    base: Style,
    matched: Style,
) -> Vec<(String, Style)> {
    if text.is_empty() {
        return Vec::new();
    }
    if indices.is_empty() {
        return vec![(text.to_string(), base)];
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut cur_hit: Option<bool> = None;
    for (i, ch) in text.chars().enumerate() {
        let is_hit = indices.binary_search(&(i as u32)).is_ok();
        match cur_hit {
            Some(prev) if prev == is_hit => cur.push(ch),
            Some(prev) => {
                out.push((std::mem::take(&mut cur), if prev { matched } else { base }));
                cur.push(ch);
                cur_hit = Some(is_hit);
            }
            None => {
                cur.push(ch);
                cur_hit = Some(is_hit);
            }
        }
    }
    if !cur.is_empty() {
        let is_hit = cur_hit.unwrap_or(false);
        out.push((cur, if is_hit { matched } else { base }));
    }
    out
}

pub(crate) fn rounded_pill_width(
    spans: &[(String, Style)],
    pill_bg: ThemeColor,
    glyphs: &Glyphs,
) -> u16 {
    let cap_w = if !glyphs.pill_l.is_empty() && pill_bg != ThemeColor::Reset {
        glyphs.pill_l.width() + glyphs.pill_r.width()
    } else {
        2
    };
    (spans_width(spans) as usize + cap_w).min(u16::MAX as usize) as u16
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_rounded_pill(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    spans: &[(String, Style)],
    pill_bg: ThemeColor,
    outer_bg: ThemeColor,
    glyphs: &Glyphs,
    max_x: u16,
) -> u16 {
    let bg_color = theme_color(pill_bg);
    let outer_color = theme_color(outer_bg);
    let use_caps = !glyphs.pill_l.is_empty() && pill_bg != ThemeColor::Reset;
    let mut all = Vec::with_capacity(spans.len() + 2);
    if use_caps {
        let cap_st = Style::default().fg(bg_color).bg(outer_color);
        all.push((glyphs.pill_l.to_string(), cap_st));
        for (text, style) in spans {
            let mut st = *style;
            if st.bg.is_none() {
                st = st.bg(bg_color);
            }
            all.push((text.clone(), st));
        }
        all.push((glyphs.pill_r.to_string(), cap_st));
    } else {
        all.push((" ".to_string(), Style::default().bg(bg_color)));
        for (text, style) in spans {
            let mut st = *style;
            if st.bg.is_none() {
                st = st.bg(bg_color);
            }
            all.push((text.clone(), st));
        }
        all.push((" ".to_string(), Style::default().bg(bg_color)));
    }
    put_spans(buf, x, y, &all, max_x)
}

pub(crate) fn draw_tag(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    spans: &[(String, Style)],
    bg: ThemeColor,
    max_x: u16,
) -> u16 {
    let bg_color = theme_color(bg);
    let mut all = Vec::with_capacity(spans.len() + 2);
    all.push((" ".to_string(), Style::default().bg(bg_color)));
    for (text, style) in spans {
        let mut st = *style;
        if st.bg.is_none() {
            st = st.bg(bg_color);
        }
        all.push((text.clone(), st));
    }
    all.push((" ".to_string(), Style::default().bg(bg_color)));
    put_spans(buf, x, y, &all, max_x)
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
    pub danger: bool,
    pub input: Option<(&'a TextInput, &'a str)>,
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

    apply_backdrop_scrim(buf, area, theme);
    Clear.render(modal, buf);

    let use_borderless = theme.borderless_modals && modal.width >= 10 && modal.height >= 5;
    if use_borderless {
        draw_borderless_modal(buf, area, modal, theme, glyphs, spec)
    } else {
        draw_framed_modal(buf, area, modal, theme, glyphs, spec)
    }
}

fn draw_borderless_modal(
    buf: &mut Buffer,
    area: Rect,
    modal: Rect,
    theme: &Theme,
    glyphs: &Glyphs,
    spec: &ModalSpec<'_>,
) -> ModalLayout {
    let overlay_bg = theme_color(theme.overlay_bg);
    fill_rect(
        buf,
        modal,
        Style::default().bg(overlay_bg).fg(theme_color(theme.fg)),
    );

    if spec.danger {
        let danger_style = Style::default()
            .fg(theme_color(theme.danger))
            .bg(overlay_bg);
        for ry in modal.y..modal.bottom() {
            put_str(buf, modal.x, ry, glyphs.notch, danger_style, modal.right());
        }
    }

    let pad_x: u16 = if modal.width >= 28 { 2 } else { 1 };
    let inner_x = modal.x.saturating_add(pad_x).min(modal.right());
    let inner_right = modal.right().saturating_sub(pad_x).max(inner_x);
    let inner_w = inner_right.saturating_sub(inner_x);

    // Header row: inset 1 row from top when tall enough
    let header_y = if modal.height >= 7 {
        modal.y.saturating_add(1)
    } else {
        modal.y
    };

    let title_fg = if spec.danger {
        theme_color(theme.danger)
    } else {
        theme_color(theme.fg_muted)
    };
    let title_str = format!("{}{}", icon_prefix(spec.icon), spec.title);
    let badge_w = spec.badge.as_ref().map_or(0, |b| b.width() as u16);
    let title_max_x = if badge_w > 0 && inner_w > badge_w + 2 {
        inner_right.saturating_sub(badge_w + 2)
    } else {
        inner_right
    };
    put_str(
        buf,
        inner_x,
        header_y,
        &truncate_width(&title_str, title_max_x.saturating_sub(inner_x) as usize),
        Style::default()
            .fg(title_fg)
            .bg(overlay_bg)
            .add_modifier(Modifier::BOLD),
        title_max_x,
    );
    if let Some(ref badge) = spec.badge {
        if inner_w > badge_w + 1 {
            let bx = inner_right.saturating_sub(badge_w);
            put_str(
                buf,
                bx,
                header_y,
                badge,
                Style::default()
                    .fg(theme_color(theme.fg_subtle))
                    .bg(overlay_bg),
                inner_right,
            );
        }
    }

    // Footer bar on bottom row when hints exist and modal has enough height
    let has_footer = !spec.hints.is_empty() && modal.height >= 5;
    let body_bottom = if has_footer {
        let footer_y = modal.bottom().saturating_sub(1);
        let footer_bg = theme_color(theme.bar_bg);
        fill_row(buf, modal.x, footer_y, modal.width, Style::default().bg(footer_bg));
        if spec.danger {
            put_str(
                buf,
                modal.x,
                footer_y,
                glyphs.notch,
                Style::default()
                    .fg(theme_color(theme.danger))
                    .bg(footer_bg),
                modal.right(),
            );
        }
        let h_spans: Vec<(String, Style)> = hint_spans(theme, spec.hints)
            .into_iter()
            .map(|(t, s)| (t, s.bg(footer_bg)))
            .collect();
        put_spans(buf, inner_x, footer_y, &h_spans, inner_right);
        footer_y
    } else if modal.height >= 7 {
        modal.bottom().saturating_sub(1)
    } else {
        modal.bottom()
    };

    if let Some((input, placeholder)) = spec.input {
        let input_y = header_y.saturating_add(1).min(body_bottom);
        if input_y < body_bottom && inner_w > 0 {
            let input_bg = theme_color(theme.surface_alt);
            fill_row(buf, inner_x, input_y, inner_w, Style::default().bg(input_bg));
            let prompt_text = format!(" {} ", glyphs.prompt);
            let prompt_style = Style::default()
                .fg(theme_color(theme.accent))
                .bg(input_bg)
                .add_modifier(Modifier::BOLD);
            let text_x = put_str_end(buf, inner_x, input_y, &prompt_text, prompt_style, inner_right);
            let avail_cols = inner_right.saturating_sub(text_x).saturating_sub(1).max(1) as usize;
            let (visible, cursor_col) = input.visible_window(avail_cols);
            if input.is_empty() {
                put_str(
                    buf,
                    text_x,
                    input_y,
                    placeholder,
                    Style::default()
                        .fg(theme_color(theme.fg_subtle))
                        .bg(input_bg)
                        .add_modifier(Modifier::ITALIC),
                    inner_right,
                );
            } else {
                put_str(
                    buf,
                    text_x,
                    input_y,
                    &visible,
                    Style::default().fg(theme_color(theme.fg)).bg(input_bg),
                    inner_right,
                );
            }

            let cx = text_x
                .saturating_add(cursor_col)
                .min(inner_right.saturating_sub(1).max(inner_x))
                .min(area.right().saturating_sub(1))
                .max(inner_x);

            let mut body_y = input_y.saturating_add(1);
            if body_bottom.saturating_sub(body_y) >= 3 {
                // Breathing gap between input and list
                body_y = body_y.saturating_add(1);
            }
            let body_h = body_bottom.saturating_sub(body_y);
            ModalLayout {
                body: Rect::new(inner_x, body_y, inner_w, body_h),
                cursor: Some((cx, input_y)),
            }
        } else {
            ModalLayout {
                body: Rect::new(inner_x, header_y, 0, 0),
                cursor: None,
            }
        }
    } else {
        let mut body_y = header_y.saturating_add(1);
        if body_bottom.saturating_sub(body_y) >= 4 {
            body_y = body_y.saturating_add(1);
        }
        let body_h = body_bottom.saturating_sub(body_y);
        ModalLayout {
            body: Rect::new(inner_x, body_y, inner_w, body_h),
            cursor: None,
        }
    }
}

fn draw_framed_modal(
    buf: &mut Buffer,
    area: Rect,
    modal: Rect,
    theme: &Theme,
    glyphs: &Glyphs,
    spec: &ModalSpec<'_>,
) -> ModalLayout {
    let border_type = if glyphs.rounded {
        BorderType::Rounded
    } else {
        BorderType::Plain
    };
    let border_rgb = if spec.danger {
        theme.danger
    } else {
        theme.overlay_border
    };
    let overlay_bg = theme_color(theme.overlay_bg);
    let border_style = Style::default()
        .fg(theme_color(border_rgb))
        .bg(overlay_bg);
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_type(border_type)
        .border_style(border_style)
        .style(Style::default().bg(overlay_bg).fg(theme_color(theme.fg)));

    let title_str = format!(" {}{} ", icon_prefix(spec.icon), spec.title);
    block = block.title_top(Line::from(Span::styled(
        title_str,
        Style::default()
            .fg(theme_color(if spec.danger {
                theme.danger
            } else {
                theme.fg_muted
            }))
            .bg(overlay_bg)
            .add_modifier(Modifier::BOLD),
    )));

    if let Some(ref badge) = spec.badge {
        block = block.title_top(
            Line::from(Span::styled(
                format!(" {badge} "),
                Style::default()
                    .fg(theme_color(theme.fg_subtle))
                    .bg(overlay_bg),
            ))
            .right_aligned(),
        );
    }

    if !spec.hints.is_empty() {
        let mut r_spans = Vec::new();
        let pad_st = Style::default()
            .fg(theme_color(theme.fg_subtle))
            .bg(overlay_bg);
        r_spans.push(Span::styled(" ", pad_st));
        for (text, st) in hint_spans(theme, spec.hints) {
            r_spans.push(Span::styled(text, st.bg(overlay_bg)));
        }
        r_spans.push(Span::styled(" ", pad_st));
        block = block.title_bottom(Line::from(r_spans).centered());
    }

    let inner = block.inner(modal);
    block.render(modal, buf);

    if let Some((input, placeholder)) = spec.input {
        if inner.height >= 1 && inner.width > 0 {
            let prompt_x = inner.x.saturating_add(1).min(inner.right());
            let prompt_text = format!("{} ", glyphs.prompt);
            let prompt_style = Style::default()
                .fg(theme_color(theme.accent))
                .bg(overlay_bg)
                .add_modifier(Modifier::BOLD);
            let text_x =
                put_str_end(buf, prompt_x, inner.y, &prompt_text, prompt_style, inner.right());
            let avail_cols = inner.right().saturating_sub(text_x).saturating_sub(1).max(1) as usize;
            let (visible, cursor_col) = input.visible_window(avail_cols);
            if input.is_empty() {
                put_str(
                    buf,
                    text_x,
                    inner.y,
                    placeholder,
                    Style::default()
                        .fg(theme_color(theme.fg_subtle))
                        .bg(overlay_bg)
                        .add_modifier(Modifier::ITALIC),
                    inner.right(),
                );
            } else {
                put_str(
                    buf,
                    text_x,
                    inner.y,
                    &visible,
                    Style::default().fg(theme_color(theme.fg)).bg(overlay_bg),
                    inner.right(),
                );
            }

            let cx = text_x
                .saturating_add(cursor_col)
                .min(inner.right().saturating_sub(1).max(inner.x))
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

pub(crate) fn draw_section_header(
    buf: &mut Buffer,
    row: Rect,
    label: &str,
    theme: &Theme,
    glyphs: &Glyphs,
) {
    if row.height == 0 || row.width == 0 {
        return;
    }
    let bg = theme_color(theme.overlay_bg);
    fill_row(buf, row.x, row.y, row.width, Style::default().bg(bg));
    let start_x = row.x.saturating_add(2);
    if start_x >= row.right() {
        return;
    }
    let end_x = put_str_end(
        buf,
        start_x,
        row.y,
        label,
        Style::default()
            .fg(theme_color(theme.fg_subtle))
            .bg(bg)
            .add_modifier(Modifier::BOLD),
        row.right(),
    );
    let rem_start = end_x.saturating_add(1);
    let rem_end = row.right().saturating_sub(1);
    if rem_start < rem_end {
        let rule_style = Style::default()
            .fg(theme_color(theme.border_inactive))
            .bg(bg);
        for rx in rem_start..rem_end {
            put_str(buf, rx, row.y, glyphs.h_rule, rule_style, rem_end);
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
    let row_bg_color = theme_color(row_bg);
    let default_fg = if selected {
        theme_color(theme.selection_fg)
    } else {
        theme_color(theme.fg)
    };
    fill_row(
        buf,
        row.x,
        row.y,
        row.width,
        Style::default().fg(default_fg).bg(row_bg_color),
    );

    if selected {
        put_str(
            buf,
            row.x,
            row.y,
            glyphs.notch,
            Style::default()
                .fg(theme_color(theme.accent))
                .bg(row_bg_color),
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

    let adaptive_selected = selected && theme.selection_bg == ThemeColor::Reset;
    let mut cx = left_x;
    for (text, style) in left {
        if cx >= left_max_x {
            break;
        }
        let mut st = *style;
        if st.bg.is_none() {
            st = st.bg(row_bg_color);
        }
        if adaptive_selected {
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
        .fg(theme_color(theme.fg_subtle))
        .bg(theme_color(theme.overlay_bg));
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

pub(crate) fn ssh_color_for_alias(alias: &str, config: &Config, theme: &Theme) -> ThemeColor {
    for rule in &config.ssh.styles {
        if glob_match(&rule.pattern, alias) {
            return match rule.color.to_ascii_lowercase().as_str() {
                "red" => theme.danger,
                "yellow" | "amber" => theme.warning,
                "cyan" | "blue" => theme.info,
                _ => theme.info,
            };
        }
    }
    theme.info
}

pub(crate) fn ssh_tint_for_alias(
    alias: &str,
    config: &Config,
    theme: &Theme,
) -> (ThemeColor, ThemeColor) {
    for rule in &config.ssh.styles {
        if glob_match(&rule.pattern, alias) {
            return match rule.color.to_ascii_lowercase().as_str() {
                "red" => (theme.danger, theme.danger_bg),
                "yellow" | "amber" => (theme.warning, theme.warning_bg),
                "cyan" | "blue" => (theme.info, theme.info_bg),
                _ => (theme.info, theme.info_bg),
            };
        }
    }
    (theme.info, theme.info_bg)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_preview_card(
    buf: &mut Buffer,
    rect: Rect,
    title: &str,
    subtitle: &str,
    badge: Option<(&str, ThemeColor, ThemeColor)>,
    tree: Option<&PreviewNode>,
    config: &Config,
    theme: &Theme,
    glyphs: &Glyphs,
) {
    if rect.width < 18 || rect.height < 6 {
        return;
    }
    let bg = theme_color(theme.overlay_bg);
    let div_style = Style::default()
        .fg(theme_color(theme.border_inactive))
        .bg(bg);
    for ry in rect.y..rect.bottom() {
        put_str(buf, rect.x, ry, glyphs.sep, div_style, rect.right());
    }

    let ix = rect.x.saturating_add(2);
    let ir = rect.right().saturating_sub(1);
    if ix >= ir {
        return;
    }
    let iw = ir.saturating_sub(ix);

    // Row 0: title
    let mut y = rect.y;
    put_str(
        buf,
        ix,
        y,
        &truncate_width(title, iw as usize),
        Style::default()
            .fg(theme_color(theme.fg))
            .bg(bg)
            .add_modifier(Modifier::BOLD),
        ir,
    );
    y = y.saturating_add(1);

    // Row 1: badge + subtitle
    if y < rect.bottom() {
        let mut sx = ix;
        if let Some((btext, bfg, bbg)) = badge {
            let bspans = [(
                btext.to_string(),
                Style::default()
                    .fg(theme_color(bfg))
                    .bg(theme_color(bbg))
                    .add_modifier(Modifier::BOLD),
            )];
            sx = draw_tag(buf, sx, y, &bspans, bbg, ir);
            sx = sx.saturating_add(1);
        }
        if sx < ir && !subtitle.is_empty() {
            put_str(
                buf,
                sx,
                y,
                &truncate_width(subtitle, ir.saturating_sub(sx) as usize),
                Style::default()
                    .fg(theme_color(theme.fg_muted))
                    .bg(bg),
                ir,
            );
        }
        y = y.saturating_add(1);
    }

    // Blank breathing row before diagram
    y = y.saturating_add(1);
    if y >= rect.bottom() {
        return;
    }

    if let Some(node) = tree {
        let mut leaves = Vec::new();
        collect_preview_leaves(node, &mut leaves);

        let diag_h = rect
            .bottom()
            .saturating_sub(y)
            .saturating_sub((leaves.len() as u16).min(3) + 1)
            .clamp(4, 9)
            .min(rect.bottom().saturating_sub(y));

        if diag_h >= 3 && iw >= 8 {
            let diag = Rect::new(ix, y, iw, diag_h);
            draw_preview_diagram(buf, diag, node, config, theme, glyphs);
            y = y.saturating_add(diag_h).saturating_add(1);
        }

        // Leaf details below diagram
        for (idx, (label, cwd, ssh_alias, focused)) in leaves.iter().enumerate() {
            if y >= rect.bottom() {
                break;
            }
            let num_fg = if *focused {
                theme.accent
            } else {
                theme.fg_subtle
            };
            let label_fg = if let Some(alias) = ssh_alias {
                ssh_color_for_alias(alias, config, theme)
            } else if *focused {
                theme.fg
            } else {
                theme.fg_muted
            };
            let prefix = format!("{} {} ", idx + 1, label);
            let mut cx = put_str_end(
                buf,
                ix,
                y,
                &format!("{} ", idx + 1),
                Style::default().fg(theme_color(num_fg)).bg(bg),
                ir,
            );
            cx = put_str_end(
                buf,
                cx,
                y,
                &truncate_width(label, ir.saturating_sub(cx) as usize),
                Style::default().fg(theme_color(label_fg)).bg(bg),
                ir,
            );
            if cx + 2 < ir && !cwd.is_empty() && prefix.width() < iw as usize {
                let rem = ir.saturating_sub(cx + 1) as usize;
                let cwd_str = truncate_tail(cwd, rem);
                let cwd_x = ir.saturating_sub(cwd_str.width() as u16);
                if cwd_x > cx {
                    put_str(
                        buf,
                        cwd_x,
                        y,
                        &cwd_str,
                        Style::default().fg(theme_color(theme.fg_subtle)).bg(bg),
                        ir,
                    );
                }
            }
            y = y.saturating_add(1);
        }
    }
}

fn truncate_tail(s: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    if s.width() <= max_cols {
        return s.to_string();
    }
    if max_cols == 1 {
        return "…".to_string();
    }
    let rev: String = s.chars().rev().collect();
    let tail_rev = truncate_to_width(&rev, max_cols - 1);
    let tail: String = tail_rev.chars().rev().collect();
    format!("…{tail}")
}

fn collect_preview_leaves<'a>(
    node: &'a PreviewNode,
    out: &mut Vec<(&'a str, &'a str, Option<&'a str>, bool)>,
) {
    match node {
        PreviewNode::Leaf {
            label,
            cwd,
            ssh_alias,
            focused,
        } => out.push((label.as_str(), cwd.as_str(), ssh_alias.as_deref(), *focused)),
        PreviewNode::Branch { first, second, .. } => {
            collect_preview_leaves(first, out);
            collect_preview_leaves(second, out);
        }
    }
}

struct MiniBorder {
    axis: Axis,
    x: u16,
    y: u16,
    len: u16,
}

struct MiniLeaf<'a> {
    rect: Rect,
    label: &'a str,
    ssh_alias: Option<&'a str>,
    focused: bool,
}

fn layout_preview_tree<'a>(
    node: &'a PreviewNode,
    area: Rect,
    leaves: &mut Vec<MiniLeaf<'a>>,
    borders: &mut Vec<MiniBorder>,
) {
    match node {
        PreviewNode::Leaf {
            label,
            ssh_alias,
            focused,
            ..
        } => {
            leaves.push(MiniLeaf {
                rect: area,
                label: label.as_str(),
                ssh_alias: ssh_alias.as_deref(),
                focused: *focused,
            });
        }
        PreviewNode::Branch {
            axis,
            ratio,
            first,
            second,
        } => {
            let r = if ratio.is_finite() {
                ratio.clamp(0.1, 0.9)
            } else {
                0.5
            };
            match axis {
                Axis::Horizontal => {
                    if area.width >= 3 {
                        let avail = area.width - 1;
                        let first_w = ((avail as f32 * r).round() as u16)
                            .clamp(1, avail.saturating_sub(1).max(1));
                        let second_w = avail - first_w;
                        let bx = area.x.saturating_add(first_w);
                        borders.push(MiniBorder {
                            axis: Axis::Horizontal,
                            x: bx,
                            y: area.y,
                            len: area.height,
                        });
                        layout_preview_tree(
                            first,
                            Rect::new(area.x, area.y, first_w, area.height),
                            leaves,
                            borders,
                        );
                        layout_preview_tree(
                            second,
                            Rect::new(bx.saturating_add(1), area.y, second_w, area.height),
                            leaves,
                            borders,
                        );
                    } else {
                        layout_preview_tree(first, area, leaves, borders);
                    }
                }
                Axis::Vertical => {
                    if area.height >= 3 {
                        let avail = area.height - 1;
                        let first_h = ((avail as f32 * r).round() as u16)
                            .clamp(1, avail.saturating_sub(1).max(1));
                        let second_h = avail - first_h;
                        let by = area.y.saturating_add(first_h);
                        borders.push(MiniBorder {
                            axis: Axis::Vertical,
                            x: area.x,
                            y: by,
                            len: area.width,
                        });
                        layout_preview_tree(
                            first,
                            Rect::new(area.x, area.y, area.width, first_h),
                            leaves,
                            borders,
                        );
                        layout_preview_tree(
                            second,
                            Rect::new(area.x, by.saturating_add(1), area.width, second_h),
                            leaves,
                            borders,
                        );
                    } else {
                        layout_preview_tree(first, area, leaves, borders);
                    }
                }
            }
        }
    }
}

fn draw_preview_diagram(
    buf: &mut Buffer,
    rect: Rect,
    node: &PreviewNode,
    config: &Config,
    theme: &Theme,
    glyphs: &Glyphs,
) {
    if rect.width < 4 || rect.height < 3 {
        return;
    }
    let bg = theme_color(theme.surface_alt);
    fill_rect(buf, rect, Style::default().bg(bg));

    let border_type = if glyphs.rounded {
        BorderType::Rounded
    } else {
        BorderType::Plain
    };
    let outer_fg = theme_color(theme.border_inactive);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(border_type)
        .border_style(Style::default().fg(outer_fg).bg(bg));
    let inner = block.inner(rect);
    block.render(rect, buf);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let mut leaves = Vec::new();
    let mut borders = Vec::new();
    layout_preview_tree(node, inner, &mut leaves, &mut borders);

    // Draw interior dividers using a small cell mask
    let w = rect.width as usize;
    let h = rect.height as usize;
    let mut vmask = vec![false; w * h];
    let mut hmask = vec![false; w * h];

    for b in &borders {
        match b.axis {
            Axis::Horizontal => {
                let lx = b.x.saturating_sub(rect.x) as usize;
                let ly0 = b.y.saturating_sub(rect.y) as usize;
                let ly1 = (b.y.saturating_add(b.len)).saturating_sub(rect.y) as usize;
                if lx < w {
                    for yy in ly0..ly1.min(h) {
                        vmask[yy * w + lx] = true;
                    }
                }
            }
            Axis::Vertical => {
                let ly = b.y.saturating_sub(rect.y) as usize;
                let lx0 = b.x.saturating_sub(rect.x) as usize;
                let lx1 = (b.x.saturating_add(b.len)).saturating_sub(rect.x) as usize;
                if ly < h {
                    for xx in lx0..lx1.min(w) {
                        hmask[ly * w + xx] = true;
                    }
                }
            }
        }
    }

    // Mark outer box edges in masks so tee-junctions connect cleanly
    for xx in 0..w {
        hmask[xx] = true;
        hmask[(h - 1) * w + xx] = true;
    }
    for yy in 0..h {
        vmask[yy * w] = true;
        vmask[yy * w + (w - 1)] = true;
    }

    let vm = |x: usize, y: usize| -> bool { x < w && y < h && vmask[y * w + x] };
    let hm = |x: usize, y: usize| -> bool { x < w && y < h && hmask[y * w + x] };
    let ascii = glyphs.tier == GlyphTier::Ascii;

    for yy in 0..h {
        for xx in 0..w {
            let is_outer = yy == 0 || yy + 1 == h || xx == 0 || xx + 1 == w;
            let v = vm(xx, yy);
            let hl = hm(xx, yy);
            if !v && !hl {
                continue;
            }
            // Skip pure outer non-junction corners/edges already rendered by Block
            let u = yy > 0 && vm(xx, yy - 1);
            let d = yy + 1 < h && vm(xx, yy + 1);
            let l = xx > 0 && hm(xx - 1, yy);
            let r = xx + 1 < w && hm(xx + 1, yy);
            if is_outer && ((u && d && !l && !r) || (!u && !d && l && r) || (u ^ d) && (l ^ r)) {
                continue;
            }
            let sym = if ascii {
                match (u, d, l, r) {
                    (true, true, false, false) => "|",
                    (false, false, true, true) => "-",
                    _ => "+",
                }
            } else {
                match (u, d, l, r) {
                    (true, true, true, true) => "┼",
                    (true, true, false, true) => "├",
                    (true, true, true, false) => "┤",
                    (false, true, true, true) => "┬",
                    (true, false, true, true) => "┴",
                    (true, true, false, false) => "│",
                    (false, false, true, true) => "─",
                    _ if v => "│",
                    _ => "─",
                }
            };
            put_str(
                buf,
                rect.x.saturating_add(xx as u16),
                rect.y.saturating_add(yy as u16),
                sym,
                Style::default().fg(outer_fg).bg(bg),
                rect.right(),
            );
        }
    }

    // Highlight focused leaf's inner border segments and render each leaf label centered
    for leaf in &leaves {
        if leaf.rect.width == 0 || leaf.rect.height == 0 {
            continue;
        }
        let fg = if let Some(alias) = leaf.ssh_alias {
            ssh_color_for_alias(alias, config, theme)
        } else if leaf.focused {
            theme.accent
        } else {
            theme.fg_muted
        };
        let label = truncate_width(leaf.label, leaf.rect.width as usize);
        let lx = leaf
            .rect
            .x
            .saturating_add(leaf.rect.width.saturating_sub(label.width() as u16) / 2);
        let ly = leaf.rect.y.saturating_add(leaf.rect.height / 2);
        let mut st = Style::default().fg(theme_color(fg)).bg(bg);
        if leaf.focused {
            st = st.add_modifier(Modifier::BOLD);
        }
        put_str(buf, lx, ly, &label, st, leaf.rect.right());
    }
}
