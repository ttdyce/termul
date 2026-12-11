use crate::overlays::{
    filter_archived_tabs, filter_palette_entries, filter_quick_items, OverlayState, PromptKind,
    QuickItemKind,
};
use crate::ui_kit::{
    chip, chip_width, draw_list_row, draw_modal, draw_scrollbar, fill_row, hint_spans,
    icon_prefix, modal_rect, put_spans, put_str, put_str_end, rgb, spans_width, truncate_width,
    GlyphTier, Glyphs, ModalSpec,
};
use anyhow::Result;
use crossterm::cursor::{Hide, MoveTo, SetCursorStyle, Show};
use crossterm::queue;
use crossterm::style::{
    Attribute, Color as CtColor, Print, ResetColor, SetAttribute, SetBackgroundColor,
    SetForegroundColor,
};
use ratatui::buffer::{Buffer, Cell as RatatuiCell};
use ratatui::layout::Rect as RatatuiRect;
use ratatui::style::{Color as RColor, Modifier, Style};
use std::collections::HashMap;
use std::io::{stdout, BufWriter, Write};
use termul_core::{
    glob_match, Axis, Config, Rect, Rgb, ShowUserMode, SplitId, SshContext, TabBarPosition, TabId,
    Theme,
};
use termul_proto::{
    CellColor, CursorShape, CursorState, DirtyCell, SearchHit, UiSnapshot, FLAG_BOLD, FLAG_DIM,
    FLAG_INVERSE, FLAG_ITALIC, FLAG_STRIKETHROUGH, FLAG_UNDERLINE, FLAG_WIDE_CHAR_SPACER,
};
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone)]
pub struct GridCell {
    pub ch: char,
    pub fg: CellColor,
    pub bg: CellColor,
    pub flags: u16,
}

impl Default for GridCell {
    fn default() -> Self {
        Self {
            ch: ' ',
            fg: CellColor::Default,
            bg: CellColor::Default,
            flags: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SplitGrid {
    pub cols: u16,
    pub rows: u16,
    pub cells: Vec<GridCell>,
    pub cursor: CursorState,
    pub display_offset: u32,
}

impl SplitGrid {
    pub fn new(cols: u16, rows: u16) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        Self {
            cols,
            rows,
            cells: vec![GridCell::default(); cols as usize * rows as usize],
            cursor: CursorState {
                col: 0,
                row: 0,
                shape: CursorShape::Block,
                visible: true,
            },
            display_offset: 0,
        }
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        if self.cols == cols && self.rows == rows {
            return;
        }
        let mut next = vec![GridCell::default(); cols as usize * rows as usize];
        let copy_r = self.rows.min(rows) as usize;
        let copy_c = self.cols.min(cols) as usize;
        for r in 0..copy_r {
            for c in 0..copy_c {
                next[r * cols as usize + c] =
                    self.cells[r * self.cols as usize + c].clone();
            }
        }
        self.cols = cols;
        self.rows = rows;
        self.cells = next;
    }

    pub fn apply_damage(
        &mut self,
        cursor: CursorState,
        dirty_cells: &[DirtyCell],
        display_offset: u32,
        clear_first: bool,
    ) {
        if clear_first {
            for c in &mut self.cells {
                *c = GridCell::default();
            }
        }
        for d in dirty_cells {
            if d.col < self.cols && d.row < self.rows {
                let idx = d.row as usize * self.cols as usize + d.col as usize;
                self.cells[idx] = GridCell {
                    ch: d.ch,
                    fg: d.fg,
                    bg: d.bg,
                    flags: d.flags,
                };
            }
        }
        self.cursor = cursor;
        self.display_offset = display_offset;
    }
}

#[derive(Debug, Clone)]
pub struct SelectionOverlay {
    pub split_id: SplitId,
    pub start_col: u16,
    pub start_row: u16,
    pub end_col: u16,
    pub end_row: u16,
}

#[derive(Debug, Clone)]
pub struct HitRegions {
    pub tab_bar_rect: Rect,
    pub tab_rects: Vec<(TabId, Rect)>,
    pub archive_badge_rect: Option<Rect>,
    pub favorite_badge_rect: Option<Rect>,
}

impl Default for HitRegions {
    fn default() -> Self {
        Self {
            tab_bar_rect: Rect::new(0, 0, 0, 0),
            tab_rects: Vec::new(),
            archive_badge_rect: None,
            favorite_badge_rect: None,
        }
    }
}

pub struct Renderer {
    front: Buffer,
    back: Buffer,
    pub split_grids: HashMap<SplitId, SplitGrid>,
    force_full_redraw: bool,
}

impl Renderer {
    pub fn new(cols: u16, rows: u16) -> Self {
        let area = RatatuiRect::new(0, 0, cols.max(1), rows.max(1));
        Self {
            front: Buffer::empty(area),
            back: Buffer::empty(area),
            split_grids: HashMap::new(),
            force_full_redraw: true,
        }
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        let area = RatatuiRect::new(0, 0, cols.max(1), rows.max(1));
        self.front = Buffer::empty(area);
        self.back = Buffer::empty(area);
        self.force_full_redraw = true;
    }

    #[allow(clippy::too_many_arguments)]
    pub fn apply_grid_damage(
        &mut self,
        split_id: SplitId,
        target_cols: u16,
        target_rows: u16,
        cursor: CursorState,
        dirty_cells: &[DirtyCell],
        display_offset: u32,
        clear_first: bool,
    ) {
        let grid = self
            .split_grids
            .entry(split_id)
            .or_insert_with(|| SplitGrid::new(target_cols, target_rows));
        grid.resize(target_cols, target_rows);
        grid.apply_damage(cursor, dirty_cells, display_offset, clear_first);
    }

    /// Prunes cached grids for splits no longer present in `snap` to prevent unbounded growth.
    pub fn retain_splits(&mut self, snap: &UiSnapshot) {
        self.split_grids
            .retain(|sid, _| snap.splits.iter().any(|sp| &sp.id == sid));
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        cols: u16,
        rows: u16,
        config: &Config,
        snapshot: Option<&UiSnapshot>,
        overlay: &OverlayState,
        prefix_active: bool,
        selection: Option<&SelectionOverlay>,
        notification: Option<&str>,
    ) -> Result<HitRegions> {
        let (hits, desired_cursor) = self.compose_frame(
            cols,
            rows,
            config,
            snapshot,
            overlay,
            prefix_active,
            selection,
            notification,
        );
        self.flush_to_stdout(desired_cursor)?;
        Ok(hits)
    }

    #[allow(clippy::too_many_arguments)]
    fn compose_frame(
        &mut self,
        cols: u16,
        rows: u16,
        config: &Config,
        snapshot: Option<&UiSnapshot>,
        overlay: &OverlayState,
        prefix_active: bool,
        selection: Option<&SelectionOverlay>,
        notification: Option<&str>,
    ) -> (HitRegions, Option<(u16, u16, CursorShape)>) {
        let glyphs = Glyphs::resolve(config.nerd_fonts);
        self.compose_frame_with_glyphs(
            cols,
            rows,
            config,
            snapshot,
            overlay,
            prefix_active,
            selection,
            notification,
            &glyphs,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn compose_frame_with_glyphs(
        &mut self,
        cols: u16,
        rows: u16,
        config: &Config,
        snapshot: Option<&UiSnapshot>,
        overlay: &OverlayState,
        prefix_active: bool,
        selection: Option<&SelectionOverlay>,
        notification: Option<&str>,
        glyphs: &Glyphs,
    ) -> (HitRegions, Option<(u16, u16, CursorShape)>) {
        let area = RatatuiRect::new(0, 0, cols.max(1), rows.max(1));
        if self.back.area != area {
            self.resize(cols, rows);
        }
        self.back.reset();

        let theme = Theme::by_name(&config.theme);
        let mut hits = HitRegions::default();
        let mut desired_cursor: Option<(u16, u16, CursorShape)> = None;

        if let Some(snap) = snapshot {
            hits = self.draw_tab_bar(area, config, &theme, glyphs, snap, prefix_active);

            if snap.tabs.is_empty() {
                self.draw_empty_state(area, config, &theme);
            } else {
                let active_search = match overlay {
                    OverlayState::ScrollbackSearch {
                        split_id,
                        matches,
                        selected,
                        ..
                    } => Some((split_id, matches.as_slice(), *selected)),
                    _ => None,
                };
                for split in &snap.splits {
                    if let Some(grid) = self.split_grids.get(&split.id) {
                        let search_for_split = active_search
                            .filter(|(sid, _, _)| *sid == &split.id)
                            .map(|(_, hits, sel)| (hits, sel));
                        draw_split_grid(
                            &mut self.back,
                            split.rect,
                            grid,
                            selection.filter(|s| s.split_id == split.id),
                            search_for_split,
                            &theme,
                        );
                        if split.focused
                            && grid.cursor.visible
                            && grid.cursor.col < split.rect.width
                            && grid.cursor.row < split.rect.height
                        {
                            desired_cursor = Some((
                                split.rect.x.saturating_add(grid.cursor.col),
                                split.rect.y.saturating_add(grid.cursor.row),
                                grid.cursor.shape,
                            ));
                        }
                        if grid.display_offset > 0 && split.rect.width > 12 {
                            let badge = format!(
                                " {}{} ",
                                icon_prefix(glyphs.scroll_up),
                                grid.display_offset
                            );
                            let bx = split
                                .rect
                                .right()
                                .saturating_sub(badge.width() as u16)
                                .max(split.rect.x);
                            put_str(
                                &mut self.back,
                                bx,
                                split.rect.y,
                                &badge,
                                Style::default()
                                    .fg(rgb(theme.warning))
                                    .bg(rgb(theme.surface_alt))
                                    .add_modifier(Modifier::BOLD),
                                split.rect.right(),
                            );
                        }
                    }

                    // Post-reboot SSH reconnect prompt banner.
                    if let Some(ref cmd) = split.pending_reconnect_cmd {
                        let alias = split
                            .ssh
                            .as_ref()
                            .map(|s| s.alias.as_str())
                            .or_else(|| cmd.last().map(String::as_str))
                            .unwrap_or("host");
                        let by = split
                            .rect
                            .y
                            .saturating_add(split.rect.height.saturating_sub(1));
                        let bg = rgb(theme.overlay_bg);
                        fill_row(
                            &mut self.back,
                            split.rect.x,
                            by,
                            split.rect.width,
                            Style::default().bg(bg),
                        );
                        let mut spans = vec![
                            (
                                glyphs.sel_bar.to_string(),
                                Style::default().fg(rgb(theme.warning)).bg(bg),
                            ),
                            (
                                " Last session: ".to_string(),
                                Style::default().fg(rgb(theme.muted)).bg(bg),
                            ),
                            (
                                format!("ssh {alias}"),
                                Style::default()
                                    .fg(rgb(theme.bar_fg))
                                    .bg(bg)
                                    .add_modifier(Modifier::BOLD),
                            ),
                            ("  ".to_string(), Style::default().bg(bg)),
                        ];
                        for (text, st) in hint_spans(&theme, &[(glyphs.enter, "reconnect")]) {
                            spans.push((text, st.bg(bg)));
                        }
                        put_spans(&mut self.back, split.rect.x, by, &spans, split.rect.right());
                    }
                }

                self.draw_borders(config, snap, &theme, glyphs);
            }

            if let Some(ov_cursor) = self.draw_overlay(area, config, &theme, glyphs, snap, overlay)
            {
                desired_cursor = Some(ov_cursor);
            }
        }

        if let Some(notice) = notification {
            let (_, content) =
                config
                    .tab_bar_position
                    .layout_rects(area.width, area.height, config.tab_bar_width);
            let ny = content.bottom().saturating_sub(1);
            let max_w = content.width.saturating_sub(2);
            let bg = rgb(theme.overlay_bg);
            if max_w >= 4 && content.height >= 2 {
                let text = truncate_width(notice, max_w.saturating_sub(3) as usize);
                let toast_w = (text.width() as u16).saturating_add(3).min(max_w);
                let nx = content.right().saturating_sub(toast_w.saturating_add(1));
                fill_row(&mut self.back, nx, ny, toast_w, Style::default().bg(bg));
                let spans = vec![
                    (
                        glyphs.sel_bar.to_string(),
                        Style::default().fg(rgb(theme.accent)).bg(bg),
                    ),
                    (
                        format!(" {text} "),
                        Style::default().fg(rgb(theme.bar_fg)).bg(bg),
                    ),
                ];
                put_spans(
                    &mut self.back,
                    nx,
                    ny,
                    &spans,
                    nx.saturating_add(toast_w),
                );
            } else if content.width > 0 && content.height > 0 {
                let text = truncate_width(notice, content.width as usize);
                put_str(
                    &mut self.back,
                    content.x,
                    ny,
                    &text,
                    Style::default().fg(rgb(theme.bar_fg)).bg(bg),
                    content.right(),
                );
            }
        }

        (hits, desired_cursor)
    }

    fn draw_empty_state(&mut self, area: RatatuiRect, config: &Config, theme: &Theme) {
        let (_, content) =
            config
                .tab_bar_position
                .layout_rects(area.width, area.height, config.tab_bar_width);
        if content.height == 0 || content.width == 0 {
            return;
        }
        let content_top = content.y;
        let content_h = content.height;

        let key_style = Style::default()
            .fg(rgb(theme.bar_fg))
            .bg(rgb(theme.surface_alt));
        let muted = Style::default().fg(rgb(theme.muted));
        let lines: [Vec<(String, Style)>; 6] = [
            vec![(
                "termul".to_string(),
                Style::default()
                    .fg(rgb(theme.accent))
                    .add_modifier(Modifier::BOLD),
            )],
            vec![("No open tabs".to_string(), muted)],
            Vec::new(),
            vec![
                (" Ctrl+Space c ".to_string(), key_style),
                ("  New tab".to_string(), muted),
            ],
            vec![
                (" Ctrl+Space A ".to_string(), key_style),
                ("  Open archive".to_string(), muted),
            ],
            vec![
                (" Ctrl+Space p ".to_string(), key_style),
                ("  Quick switcher".to_string(), muted),
            ],
        ];
        let block_w = lines
            .iter()
            .map(|l| spans_width(l))
            .max()
            .unwrap_or(0);
        let start_x = content
            .x
            .saturating_add(content.width.saturating_sub(block_w) / 2);
        let start_y = content_top.saturating_add(content_h.saturating_sub(6) / 2);
        let content_bottom = content_top.saturating_add(content_h);

        for (idx, line) in lines.iter().enumerate() {
            if line.is_empty() {
                continue;
            }
            let ly = start_y.saturating_add(idx as u16);
            if ly >= content_top && ly < content_bottom {
                put_spans(&mut self.back, start_x, ly, line, content.right());
            }
        }
    }

    fn draw_tab_bar(
        &mut self,
        area: RatatuiRect,
        config: &Config,
        theme: &Theme,
        glyphs: &Glyphs,
        snap: &UiSnapshot,
        prefix_active: bool,
    ) -> HitRegions {
        let (bar_rect, _) =
            config
                .tab_bar_position
                .layout_rects(area.width, area.height, config.tab_bar_width);
        if bar_rect.width == 0 || bar_rect.height == 0 {
            return HitRegions::default();
        }
        if config.tab_bar_position.is_vertical() {
            self.draw_vertical_tab_bar(bar_rect, config, theme, glyphs, snap, prefix_active)
        } else {
            self.draw_horizontal_tab_bar(bar_rect, config, theme, glyphs, snap, prefix_active)
        }
    }

    fn draw_horizontal_tab_bar(
        &mut self,
        bar_rect: Rect,
        config: &Config,
        theme: &Theme,
        glyphs: &Glyphs,
        snap: &UiSnapshot,
        prefix_active: bool,
    ) -> HitRegions {
        let bar_y = bar_rect.y;
        let mut hits = HitRegions {
            tab_bar_rect: bar_rect,
            ..Default::default()
        };

        fill_row(
            &mut self.back,
            bar_rect.x,
            bar_y,
            bar_rect.width,
            Style::default().fg(rgb(theme.bar_fg)).bg(rgb(theme.bar_bg)),
        );

        let mut right_x = bar_rect.right();

        // Archive badge
        let arch_fg = if snap.archive_count > 0 {
            theme.bar_fg
        } else {
            theme.muted
        };
        let arch_text = format!(" {} {} ", glyphs.archive, snap.archive_count);
        let arch_w = arch_text.width() as u16;
        if right_x > arch_w + 2 {
            let start = right_x - arch_w;
            put_str(
                &mut self.back,
                start,
                bar_y,
                &arch_text,
                Style::default().fg(rgb(arch_fg)).bg(rgb(theme.bar_bg)),
                right_x,
            );
            hits.archive_badge_rect = Some(Rect::new(start, bar_y, arch_w, 1));
            right_x = start.saturating_sub(1);
        }

        // Favorite star badge
        let has_fav = snap.tabs.iter().any(|t| t.is_active && t.is_favorite);
        let star_text = format!(" {} ", glyphs.star);
        let star_w = star_text.width() as u16;
        if right_x > star_w + 2 {
            let start = right_x - star_w;
            let star_fg = if has_fav { theme.warning } else { theme.muted };
            put_str(
                &mut self.back,
                start,
                bar_y,
                &star_text,
                Style::default().fg(rgb(star_fg)).bg(rgb(theme.bar_bg)),
                right_x,
            );
            hits.favorite_badge_rect = Some(Rect::new(start, bar_y, star_w, 1));
            right_x = start.saturating_sub(1);
        }

        // SSH context chip
        if config.ssh.enabled {
            if let Some(ref ssh) = snap.focused_ssh {
                let (pill_text, pill_color) = format_ssh_pill(ssh, config, theme, glyphs);
                let spans = vec![(
                    pill_text,
                    Style::default()
                        .fg(rgb(theme.bar_bg))
                        .add_modifier(Modifier::BOLD),
                )];
                let cw = chip_width(&spans, glyphs);
                if right_x > cw + 2 {
                    let start = right_x - cw;
                    chip(
                        &mut self.back,
                        start,
                        bar_y,
                        &spans,
                        pill_color,
                        theme.bar_bg,
                        glyphs,
                        right_x,
                    );
                    right_x = start.saturating_sub(1);
                }
            }
        }

        // ZOOM chip
        if snap.zoomed {
            let spans = vec![(
                format!("{}ZOOM", icon_prefix(glyphs.zoom)),
                Style::default()
                    .fg(rgb(theme.bar_bg))
                    .add_modifier(Modifier::BOLD),
            )];
            let cw = chip_width(&spans, glyphs);
            if right_x > cw + 2 {
                let start = right_x - cw;
                chip(
                    &mut self.back,
                    start,
                    bar_y,
                    &spans,
                    theme.info,
                    theme.bar_bg,
                    glyphs,
                    right_x,
                );
                right_x = start.saturating_sub(1);
            }
        }

        // PREFIX chip
        if prefix_active {
            let spans = vec![(
                format!("{}PREFIX", icon_prefix(glyphs.prefix)),
                Style::default()
                    .fg(rgb(theme.bar_bg))
                    .add_modifier(Modifier::BOLD),
            )];
            let cw = chip_width(&spans, glyphs);
            if right_x > cw + 2 {
                let start = right_x - cw;
                chip(
                    &mut self.back,
                    start,
                    bar_y,
                    &spans,
                    theme.warning,
                    theme.bar_bg,
                    glyphs,
                    right_x,
                );
                right_x = start.saturating_sub(1);
            }
        }

        // Window chip on far left
        let mut x = 0u16;
        let win_spans = vec![(
            format!("{}{}", icon_prefix(glyphs.window), snap.window_name),
            Style::default()
                .fg(rgb(theme.bar_bg))
                .add_modifier(Modifier::BOLD),
        )];
        let win_w = chip_width(&win_spans, glyphs);
        if x.saturating_add(win_w) < right_x {
            x = chip(
                &mut self.back,
                x,
                bar_y,
                &win_spans,
                theme.accent,
                theme.bar_bg,
                glyphs,
                right_x,
            );
            x = x.saturating_add(1);
        }

        if snap.tabs.is_empty() || x >= right_x {
            return hits;
        }

        let has_sep = snap.tabs.iter().any(|t| t.pinned) && snap.tabs.iter().any(|t| !t.pinned);
        let sep_w = if has_sep {
            glyphs.sep.width() as u16
        } else {
            0
        };
        let avail = right_x.saturating_sub(x);

        let cap_pad = if glyphs.tier == GlyphTier::Nerd {
            4u16
        } else {
            2u16
        };

        let chosen_max_title = [24usize, 16, 10, 6]
            .into_iter()
            .find(|&max_t| {
                let total_w: u16 = snap
                    .tabs
                    .iter()
                    .enumerate()
                    .map(|(i, tab)| {
                        let spans = build_tab_spans(i, tab, max_t, prefix_active, theme, glyphs);
                        spans_width(&spans).saturating_add(cap_pad)
                    })
                    .fold(sep_w, |acc, w| acc.saturating_add(w));
                total_w <= avail
            });

        let overflow_mode = chosen_max_title.is_none();
        let max_title = chosen_max_title.unwrap_or(6);
        let mut rendered = 0usize;

        for (i, tab) in snap.tabs.iter().enumerate() {
            if i > 0 && !tab.pinned && snap.tabs[i - 1].pinned {
                let sw = glyphs.sep.width() as u16;
                if x.saturating_add(sw) < right_x {
                    put_str(
                        &mut self.back,
                        x,
                        bar_y,
                        glyphs.sep,
                        Style::default()
                            .fg(rgb(theme.border_inactive))
                            .bg(rgb(theme.bar_bg)),
                        right_x,
                    );
                    x = x.saturating_add(sw);
                }
            }

            let spans = build_tab_spans(i, tab, max_title, prefix_active, theme, glyphs);
            let seg_w = spans_width(&spans).saturating_add(cap_pad);
            let guard_pad = if overflow_mode { 4 } else { 0 };
            if x.saturating_add(seg_w).saturating_add(guard_pad) > right_x {
                break;
            }

            let seg_bg = if tab.is_active {
                theme.tab_active_bg
            } else if tab.pinned {
                theme.tab_pinned_bg
            } else {
                theme.bar_bg
            };
            let start_x = x;
            let end_x = draw_tab_segment(
                &mut self.back,
                start_x,
                bar_y,
                &spans,
                seg_bg,
                theme.bar_bg,
                tab.is_active || tab.pinned,
                glyphs,
                right_x,
            );
            hits.tab_rects.push((
                tab.id.clone(),
                Rect::new(start_x, bar_y, end_x.saturating_sub(start_x), 1),
            ));
            x = end_x;
            rendered += 1;
        }

        if rendered < snap.tabs.len() {
            let hidden = snap.tabs.len() - rendered;
            let more = format!(" +{hidden} ");
            put_str(
                &mut self.back,
                x,
                bar_y,
                &more,
                Style::default().fg(rgb(theme.muted)).bg(rgb(theme.bar_bg)),
                right_x,
            );
        }

        hits
    }

    fn draw_vertical_tab_bar(
        &mut self,
        bar_rect: Rect,
        config: &Config,
        theme: &Theme,
        glyphs: &Glyphs,
        snap: &UiSnapshot,
        prefix_active: bool,
    ) -> HitRegions {
        let mut hits = HitRegions {
            tab_bar_rect: bar_rect,
            ..Default::default()
        };
        let bar_bg = rgb(theme.bar_bg);
        for r in bar_rect.y..bar_rect.bottom() {
            fill_row(
                &mut self.back,
                bar_rect.x,
                r,
                bar_rect.width,
                Style::default().fg(rgb(theme.bar_fg)).bg(bar_bg),
            );
        }

        let (inner_x, inner_right, sep_x) = if bar_rect.width >= 2 {
            match config.tab_bar_position {
                TabBarPosition::Left => (
                    bar_rect.x,
                    bar_rect.right().saturating_sub(1),
                    Some(bar_rect.right().saturating_sub(1)),
                ),
                TabBarPosition::Right => (bar_rect.x.saturating_add(1), bar_rect.right(), Some(bar_rect.x)),
                _ => (bar_rect.x, bar_rect.right(), None),
            }
        } else {
            (bar_rect.x, bar_rect.right(), None)
        };
        if let Some(sx) = sep_x {
            let sym = if glyphs.tier == GlyphTier::Ascii { "|" } else { "│" };
            for r in bar_rect.y..bar_rect.bottom() {
                if let Some(cell) = self.back.cell_mut((sx, r)) {
                    cell.set_skip(false);
                    cell.set_symbol(sym);
                    cell.set_style(Style::default().fg(rgb(theme.border_inactive)).bg(bar_bg));
                }
            }
        }

        let inner_w = inner_right.saturating_sub(inner_x);
        if inner_w == 0 || bar_rect.height == 0 {
            return hits;
        }

        // Top row: active window header
        fill_row(
            &mut self.back,
            inner_x,
            bar_rect.y,
            inner_w,
            Style::default()
                .fg(rgb(theme.bar_bg))
                .bg(rgb(theme.accent))
                .add_modifier(Modifier::BOLD),
        );
        let win_label = truncate_width(
            &format!(" {}{}", icon_prefix(glyphs.window), snap.window_name),
            inner_w as usize,
        );
        put_str(
            &mut self.back,
            inner_x,
            bar_rect.y,
            &win_label,
            Style::default()
                .fg(rgb(theme.bar_bg))
                .bg(rgb(theme.accent))
                .add_modifier(Modifier::BOLD),
            inner_right,
        );

        // Footer rows from bottom upward (badges + optional status pills), preserving space for header/tabs
        let mut footer_top = bar_rect.bottom();
        let min_footer_top = bar_rect.y.saturating_add(1);
        if footer_top > min_footer_top {
            footer_top -= 1;
            let fy = footer_top;
            let has_fav = snap.tabs.iter().any(|t| t.is_active && t.is_favorite);
            let star_fg = if has_fav { theme.warning } else { theme.muted };
            let star_text = format!(" {} ", glyphs.star);
            let star_w = (star_text.width() as u16).min(inner_w);
            put_str(
                &mut self.back,
                inner_x,
                fy,
                &star_text,
                Style::default().fg(rgb(star_fg)).bg(bar_bg),
                inner_right,
            );
            hits.favorite_badge_rect = Some(Rect::new(inner_x, fy, star_w, 1));

            let arch_fg = if snap.archive_count > 0 {
                theme.bar_fg
            } else {
                theme.muted
            };
            let arch_text = format!(" {} {} ", glyphs.archive, snap.archive_count);
            let arch_w = arch_text.width() as u16;
            if inner_w >= star_w.saturating_add(arch_w) {
                let ax = inner_right.saturating_sub(arch_w);
                put_str(
                    &mut self.back,
                    ax,
                    fy,
                    &arch_text,
                    Style::default().fg(rgb(arch_fg)).bg(bar_bg),
                    inner_right,
                );
                hits.archive_badge_rect = Some(Rect::new(ax, fy, arch_w, 1));
            }
        }

        // Status chips in sidebar footer (SSH, ZOOM, PREFIX)
        let mut status_lines: Vec<(String, Rgb)> = Vec::new();
        if config.ssh.enabled {
            if let Some(ref ssh) = snap.focused_ssh {
                status_lines.push(format_ssh_pill(ssh, config, theme, glyphs));
            }
        }
        if snap.zoomed {
            status_lines.push((format!("{}ZOOM", icon_prefix(glyphs.zoom)), theme.info));
        }
        if prefix_active {
            status_lines.push((format!("{}PREFIX", icon_prefix(glyphs.prefix)), theme.warning));
        }
        for (text, bg_color) in status_lines.into_iter().rev() {
            if footer_top <= min_footer_top {
                break;
            }
            footer_top -= 1;
            let sy = footer_top;
            fill_row(
                &mut self.back,
                inner_x,
                sy,
                inner_w,
                Style::default()
                    .fg(rgb(theme.bar_bg))
                    .bg(rgb(bg_color))
                    .add_modifier(Modifier::BOLD),
            );
            let line = truncate_width(&format!(" {text}"), inner_w as usize);
            put_str(
                &mut self.back,
                inner_x,
                sy,
                &line,
                Style::default()
                    .fg(rgb(theme.bar_bg))
                    .bg(rgb(bg_color))
                    .add_modifier(Modifier::BOLD),
                inner_right,
            );
        }

        let tabs_start = bar_rect.y.saturating_add(if bar_rect.height >= 6 { 2 } else { 1 });
        let tabs_avail = footer_top.saturating_sub(tabs_start) as usize;
        if tabs_avail == 0 || snap.tabs.is_empty() {
            return hits;
        }

        let active_idx = snap.tabs.iter().position(|t| t.is_active).unwrap_or(0);
        let (slice_start, slice_end) = window_slice(snap.tabs.len(), active_idx, tabs_avail);
        let max_title = inner_w.saturating_sub(5).max(3) as usize;
        let mut ry = tabs_start;

        for (i, tab) in snap
            .tabs
            .iter()
            .enumerate()
            .skip(slice_start)
            .take(slice_end - slice_start)
        {
            if ry >= footer_top {
                break;
            }
            let bg = if tab.is_active {
                theme.tab_active_bg
            } else if tab.pinned {
                theme.tab_pinned_bg
            } else {
                theme.bar_bg
            };
            fill_row(
                &mut self.back,
                inner_x,
                ry,
                inner_w,
                Style::default().bg(rgb(bg)),
            );

            let mut spans = vec![if tab.is_active {
                (
                    format!("{} ", glyphs.sel_bar),
                    Style::default().fg(rgb(theme.accent)),
                )
            } else {
                ("  ".to_string(), Style::default().fg(rgb(theme.muted)))
            }];
            spans.extend(build_tab_spans(
                i,
                tab,
                max_title,
                prefix_active,
                theme,
                glyphs,
            ));
            let row_spans: Vec<(String, Style)> = spans
                .into_iter()
                .map(|(txt, st)| (txt, st.bg(rgb(bg))))
                .collect();
            put_spans(&mut self.back, inner_x, ry, &row_spans, inner_right);
            hits.tab_rects
                .push((tab.id.clone(), Rect::new(inner_x, ry, inner_w, 1)));
            ry = ry.saturating_add(1);
        }

        if slice_end < snap.tabs.len() && !hits.tab_rects.is_empty() {
            let last_y = ry.saturating_sub(1);
            if last_y >= tabs_start && last_y < footer_top {
                let hidden = snap.tabs.len() - slice_end + 1;
                let more = format!(" +{hidden} more");
                fill_row(&mut self.back, inner_x, last_y, inner_w, Style::default().bg(bar_bg));
                put_str(
                    &mut self.back,
                    inner_x,
                    last_y,
                    &truncate_width(&more, inner_w as usize),
                    Style::default().fg(rgb(theme.muted)).bg(bar_bg),
                    inner_right,
                );
                hits.tab_rects.pop();
            }
        }

        hits
    }

    fn draw_borders(&mut self, config: &Config, snap: &UiSnapshot, theme: &Theme, glyphs: &Glyphs) {
        let w = self.back.area.width as usize;
        let h = self.back.area.height as usize;
        if w == 0 || h == 0 {
            return;
        }

        let mut vmask = vec![false; w * h];
        let mut hmask = vec![false; w * h];

        for border in &snap.borders {
            match border.axis {
                Axis::Horizontal => {
                    let bx = border.x as usize;
                    if bx < w {
                        let y0 = border.y as usize;
                        let y1 = border.y.saturating_add(border.len) as usize;
                        for yy in y0..y1.min(h) {
                            vmask[yy * w + bx] = true;
                        }
                    }
                }
                Axis::Vertical => {
                    let by = border.y as usize;
                    if by < h {
                        let x0 = border.x as usize;
                        let x1 = border.x.saturating_add(border.len) as usize;
                        for xx in x0..x1.min(w) {
                            hmask[by * w + xx] = true;
                        }
                    }
                }
            }
        }

        let focused_rect = snap.splits.iter().find(|s| s.focused).map(|s| s.rect);
        let vm = |x: usize, y: usize| -> bool { x < w && y < h && vmask[y * w + x] };
        let hm = |x: usize, y: usize| -> bool { x < w && y < h && hmask[y * w + x] };

        for y in 0..h {
            for x in 0..w {
                let v = vm(x, y);
                let hline = hm(x, y);
                if !v && !hline {
                    continue;
                }
                let u = y > 0 && vm(x, y - 1);
                let d = y + 1 < h && vm(x, y + 1);
                let l = x > 0 && hm(x - 1, y);
                let r = x + 1 < w && hm(x + 1, y);

                let sym = match (u, d, l, r) {
                    (true, true, true, true) => "┼",
                    (true, true, false, true) => "├",
                    (true, true, true, false) => "┤",
                    (false, true, true, true) => "┬",
                    (true, false, true, true) => "┴",
                    (true, true, false, false) => "│",
                    (false, false, true, true) => "─",
                    _ => {
                        if v {
                            "│"
                        } else {
                            "─"
                        }
                    }
                };

                let xu = x as u16;
                let yu = y as u16;
                let is_active = focused_rect.is_some_and(|fr| {
                    xu >= fr.x.saturating_sub(1)
                        && xu <= fr.right()
                        && yu >= fr.y.saturating_sub(1)
                        && yu <= fr.bottom()
                });
                let color = if is_active {
                    rgb(theme.border_active)
                } else {
                    rgb(theme.border_inactive)
                };
                if let Some(cell) = self.back.cell_mut((xu, yu)) {
                    cell.set_skip(false);
                    cell.set_symbol(sym);
                    cell.set_style(Style::default().fg(color).bg(RColor::Reset));
                }
            }
        }

        // Unfocused SSH split border badge ` ⇄ alias `
        for split in &snap.splits {
            if split.focused {
                continue;
            }
            if let Some(ref ssh) = split.ssh {
                let badge = format!(" {} {} ", glyphs.ssh, ssh.alias);
                let bw = badge.width() as u16;
                if split.rect.width >= bw + 2 {
                    let (_, content) = config.tab_bar_position.layout_rects(
                        self.back.area.width,
                        self.back.area.height,
                        config.tab_bar_width,
                    );
                    let on_border = if split.rect.y > content.y {
                        self.back
                            .cell((split.rect.x, split.rect.y - 1))
                            .is_some_and(|c| {
                                matches!(c.symbol(), "─" | "┼" | "├" | "┤" | "┬" | "┴")
                            })
                    } else {
                        false
                    };
                    let color = ssh_color_for_alias(&ssh.alias, config, theme);
                    let (y, style) = if on_border {
                        (
                            split.rect.y - 1,
                            Style::default()
                                .fg(rgb(color))
                                .bg(RColor::Reset)
                                .add_modifier(Modifier::BOLD),
                        )
                    } else {
                        (
                            split.rect.y,
                            Style::default().fg(rgb(color)).bg(rgb(theme.overlay_bg)),
                        )
                    };
                    put_str(
                        &mut self.back,
                        split.rect.x + 1,
                        y,
                        &badge,
                        style,
                        split.rect.right(),
                    );
                }
            }
        }
    }

    fn draw_overlay(
        &mut self,
        area: RatatuiRect,
        config: &Config,
        theme: &Theme,
        glyphs: &Glyphs,
        snap: &UiSnapshot,
        overlay: &OverlayState,
    ) -> Option<(u16, u16, CursorShape)> {
        match overlay {
            OverlayState::None => None,
            OverlayState::QuickSwitcher { query, selected } => {
                let items = filter_quick_items(snap, query);
                let sel = (*selected).min(items.len().saturating_sub(1));
                let modal = modal_rect(
                    area,
                    (area.width * 3 / 5).clamp(56, 96),
                    (area.height * 3 / 5).clamp(10, 26),
                    true,
                );
                let badge = (!items.is_empty()).then(|| format!("{}/{}", sel + 1, items.len()));
                let hints = [
                    (glyphs.up_down, "navigate"),
                    (glyphs.enter, "open"),
                    ("esc", "close"),
                ];
                let layout = draw_modal(
                    &mut self.back,
                    area,
                    modal,
                    theme,
                    glyphs,
                    &ModalSpec {
                        title: "Quick Switcher",
                        icon: glyphs.search,
                        badge,
                        border: theme.overlay_border,
                        input: Some((query, "Search tabs, favorites, archive, SSH hosts…")),
                        hints: &hints,
                    },
                );
                let body = layout.body;
                if items.is_empty() {
                    draw_empty_modal_msg(&mut self.back, body, "No matches", theme);
                } else if body.height > 0 && body.width > 0 {
                    let vis = body.height as usize;
                    let (start, end) = window_slice(items.len(), sel, vis);
                    for (row_idx, (i, item)) in items
                        .iter()
                        .enumerate()
                        .skip(start)
                        .take(end - start)
                        .enumerate()
                    {
                        let icon_span = match &item.kind {
                            QuickItemKind::Favorite(_) => (
                                glyphs.star.to_string(),
                                Style::default().fg(rgb(theme.warning)),
                            ),
                            QuickItemKind::ActiveTab(_) => (
                                glyphs.dot_on.to_string(),
                                Style::default().fg(rgb(theme.info)),
                            ),
                            QuickItemKind::ArchivedTab(_) => (
                                glyphs.archive.to_string(),
                                Style::default().fg(rgb(theme.muted)),
                            ),
                            QuickItemKind::SshHost(alias) => (
                                glyphs.ssh.to_string(),
                                Style::default()
                                    .fg(rgb(ssh_color_for_alias(alias, config, theme))),
                            ),
                        };
                        let left = vec![
                            icon_span,
                            ("  ".to_string(), Style::default()),
                            (item.label.clone(), Style::default().fg(rgb(theme.bar_fg))),
                        ];
                        let right = vec![(
                            item.detail.clone(),
                            Style::default().fg(rgb(theme.muted)),
                        )];
                        let row_rect = RatatuiRect::new(
                            body.x,
                            body.y.saturating_add(row_idx as u16),
                            body.width,
                            1,
                        );
                        draw_list_row(&mut self.back, row_rect, theme, glyphs, i == sel, &left, &right);
                    }
                    draw_scrollbar(
                        &mut self.back,
                        modal.right().saturating_sub(1),
                        body,
                        items.len(),
                        start,
                        vis,
                        theme,
                        glyphs,
                    );
                }
                layout.cursor.map(|(cx, cy)| (cx, cy, CursorShape::Beam))
            }
            OverlayState::CommandPalette { query, selected } => {
                let entries = filter_palette_entries(query);
                let sel = (*selected).min(entries.len().saturating_sub(1));
                let modal = modal_rect(
                    area,
                    (area.width * 3 / 5).clamp(56, 96),
                    (area.height * 3 / 5).clamp(10, 26),
                    true,
                );
                let badge = (!entries.is_empty()).then(|| format!("{}/{}", sel + 1, entries.len()));
                let hints = [
                    (glyphs.up_down, "navigate"),
                    (glyphs.enter, "run"),
                    ("esc", "close"),
                ];
                let layout = draw_modal(
                    &mut self.back,
                    area,
                    modal,
                    theme,
                    glyphs,
                    &ModalSpec {
                        title: "Command Palette",
                        icon: glyphs.prompt,
                        badge,
                        border: theme.overlay_border,
                        input: Some((query, "Type a command…")),
                        hints: &hints,
                    },
                );
                let body = layout.body;
                if entries.is_empty() {
                    draw_empty_modal_msg(&mut self.back, body, "No matches", theme);
                } else if body.height > 0 && body.width > 0 {
                    let vis = body.height as usize;
                    let (start, end) = window_slice(entries.len(), sel, vis);
                    for (row_idx, (i, entry)) in entries
                        .iter()
                        .enumerate()
                        .skip(start)
                        .take(end - start)
                        .enumerate()
                    {
                        let left = vec![(
                            entry.name.to_string(),
                            Style::default().fg(rgb(theme.bar_fg)),
                        )];
                        let right = if entry.shortcut.is_empty() {
                            Vec::new()
                        } else {
                            let fg = if i == sel { theme.bar_fg } else { theme.muted };
                            vec![(
                                format!(" {} ", entry.shortcut),
                                Style::default().fg(rgb(fg)).bg(rgb(theme.surface_alt)),
                            )]
                        };
                        let row_rect = RatatuiRect::new(
                            body.x,
                            body.y.saturating_add(row_idx as u16),
                            body.width,
                            1,
                        );
                        draw_list_row(&mut self.back, row_rect, theme, glyphs, i == sel, &left, &right);
                    }
                    draw_scrollbar(
                        &mut self.back,
                        modal.right().saturating_sub(1),
                        body,
                        entries.len(),
                        start,
                        vis,
                        theme,
                        glyphs,
                    );
                }
                layout.cursor.map(|(cx, cy)| (cx, cy, CursorShape::Beam))
            }
            OverlayState::ArchiveDrawer { query, selected } => {
                let items = filter_archived_tabs(snap, query);
                let sel = (*selected).min(items.len().saturating_sub(1));
                let modal = modal_rect(
                    area,
                    (area.width * 3 / 5).clamp(56, 96),
                    (area.height * 3 / 5).clamp(10, 26),
                    true,
                );
                let badge = Some(format!("{} tabs", snap.archive_count));
                let hints = [
                    (glyphs.enter, "restore"),
                    ("del", "delete"),
                    ("esc", "close"),
                ];
                let layout = draw_modal(
                    &mut self.back,
                    area,
                    modal,
                    theme,
                    glyphs,
                    &ModalSpec {
                        title: "Archive",
                        icon: glyphs.archive,
                        badge,
                        border: theme.overlay_border,
                        input: Some((query, "Filter archived tabs…")),
                        hints: &hints,
                    },
                );
                let body = layout.body;
                if items.is_empty() {
                    draw_empty_modal_msg(&mut self.back, body, "No archived tabs", theme);
                } else if body.height > 0 && body.width > 0 {
                    let vis = body.height as usize;
                    let (start, end) = window_slice(items.len(), sel, vis);
                    for (row_idx, (i, (arch, status))) in items
                        .iter()
                        .enumerate()
                        .skip(start)
                        .take(end - start)
                        .enumerate()
                    {
                        let (dot_sym, dot_col) = if arch.warm {
                            (glyphs.dot_on, theme.success)
                        } else {
                            (glyphs.dot_off, theme.muted)
                        };
                        let left = vec![
                            (dot_sym.to_string(), Style::default().fg(rgb(dot_col))),
                            ("  ".to_string(), Style::default()),
                            (arch.title.clone(), Style::default().fg(rgb(theme.bar_fg))),
                            (
                                format!("  {}", arch.window_name),
                                Style::default().fg(rgb(theme.muted)),
                            ),
                        ];
                        let clean_status = status
                            .trim_start_matches(['●', '○'])
                            .trim();
                        let right = vec![(
                            clean_status.to_string(),
                            Style::default().fg(rgb(theme.muted)),
                        )];
                        let row_rect = RatatuiRect::new(
                            body.x,
                            body.y.saturating_add(row_idx as u16),
                            body.width,
                            1,
                        );
                        draw_list_row(&mut self.back, row_rect, theme, glyphs, i == sel, &left, &right);
                    }
                    draw_scrollbar(
                        &mut self.back,
                        modal.right().saturating_sub(1),
                        body,
                        items.len(),
                        start,
                        vis,
                        theme,
                        glyphs,
                    );
                }
                layout.cursor.map(|(cx, cy)| (cx, cy, CursorShape::Beam))
            }
            OverlayState::ScrollbackSearch {
                split_id,
                query,
                matches,
                selected,
            } => {
                let split_rect = snap
                    .splits
                    .iter()
                    .find(|s| &s.id == split_id)
                    .map(|s| s.rect)
                    .unwrap_or_else(|| {
                        config
                            .tab_bar_position
                            .layout_rects(area.width, area.height, config.tab_bar_width)
                            .1
                    });
                let bar_y = split_rect
                    .y
                    .saturating_add(split_rect.height.saturating_sub(1))
                    .min(area.height.saturating_sub(1));
                let sel = (*selected).min(matches.len().saturating_sub(1));
                let max_x = split_rect.right().min(area.width);
                let row_w = max_x.saturating_sub(split_rect.x);
                let bg = rgb(theme.overlay_bg);
                fill_row(
                    &mut self.back,
                    split_rect.x,
                    bar_y,
                    row_w,
                    Style::default().bg(bg).fg(rgb(theme.bar_fg)),
                );

                let pill = format!(" {}SEARCH ", icon_prefix(glyphs.search));
                let pill_end = put_str_end(
                    &mut self.back,
                    split_rect.x,
                    bar_y,
                    &pill,
                    Style::default()
                        .fg(rgb(theme.search_match_fg))
                        .bg(rgb(theme.search_match_bg))
                        .add_modifier(Modifier::BOLD),
                    max_x,
                );
                let q_x = pill_end.saturating_add(1);

                let count_str = if matches.is_empty() {
                    "0/0".to_string()
                } else {
                    format!("{}/{}", sel + 1, matches.len())
                };
                let count_style = if query.is_empty() {
                    Style::default().fg(rgb(theme.muted)).bg(bg)
                } else if matches.is_empty() {
                    Style::default()
                        .fg(rgb(theme.danger))
                        .bg(bg)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                        .fg(rgb(theme.bar_fg))
                        .bg(bg)
                        .add_modifier(Modifier::BOLD)
                };
                let count_span = (format!(" {count_str} "), count_style);
                let count_w = count_span.0.width() as u16;

                let mut full_right: Vec<(String, Style)> = hint_spans(
                    theme,
                    &[
                        (glyphs.enter, "next"),
                        (glyphs.shift_enter, "prev"),
                        ("esc", "close"),
                    ],
                )
                .into_iter()
                .map(|(t, s)| (t, s.bg(bg)))
                .collect();
                full_right.push(("  ".to_string(), Style::default().bg(bg)));
                full_right.push(count_span.clone());
                let full_rw = spans_width(&full_right);

                let q_disp_w = if query.is_empty() {
                    "type to search…".width() as u16
                } else {
                    query.width() as u16
                };
                let q_end = q_x.saturating_add(q_disp_w);

                let right_start = if max_x > q_end.saturating_add(full_rw).saturating_add(1) {
                    let rx = max_x - full_rw;
                    put_spans(&mut self.back, rx, bar_y, &full_right, max_x);
                    rx
                } else if max_x > q_end.saturating_add(count_w).saturating_add(1) {
                    let rx = max_x - count_w;
                    put_spans(&mut self.back, rx, bar_y, &[count_span], max_x);
                    rx
                } else {
                    max_x
                };

                let q_max = right_start.saturating_sub(1).max(q_x).min(max_x);
                if query.is_empty() {
                    put_str(
                        &mut self.back,
                        q_x,
                        bar_y,
                        "type to search…",
                        Style::default()
                            .fg(rgb(theme.muted))
                            .bg(bg)
                            .add_modifier(Modifier::ITALIC),
                        q_max,
                    );
                } else {
                    put_str(
                        &mut self.back,
                        q_x,
                        bar_y,
                        query,
                        Style::default().fg(rgb(theme.bar_fg)).bg(bg),
                        q_max,
                    );
                }

                let cx = q_x
                    .saturating_add(query.width() as u16)
                    .min(max_x.saturating_sub(1))
                    .min(area.width.saturating_sub(1))
                    .max(split_rect.x);
                Some((cx, bar_y, CursorShape::Beam))
            }
            OverlayState::WindowSwitcher { query, selected } => {
                let filtered: Vec<_> = snap
                    .windows
                    .iter()
                    .filter(|w| {
                        query.is_empty() || w.name.to_lowercase().contains(&query.to_lowercase())
                    })
                    .collect();
                let sel = (*selected).min(filtered.len().saturating_sub(1));
                let modal = modal_rect(
                    area,
                    (area.width * 3 / 5).clamp(56, 96),
                    (area.height * 3 / 5).clamp(10, 26),
                    true,
                );
                let badge = Some(snap.windows.len().to_string());
                let hints = [
                    (glyphs.enter, "switch/new"),
                    ("^N", "new"),
                    ("^R", "rename"),
                    ("^D", "delete"),
                    ("esc", "close"),
                ];
                let layout = draw_modal(
                    &mut self.back,
                    area,
                    modal,
                    theme,
                    glyphs,
                    &ModalSpec {
                        title: "Windows",
                        icon: glyphs.window,
                        badge,
                        border: theme.overlay_border,
                        input: Some((query, "Find or create a window…")),
                        hints: &hints,
                    },
                );
                let body = layout.body;
                if filtered.is_empty() {
                    if !query.is_empty() && body.height > 0 && body.width > 0 {
                        let left = vec![(
                            format!("+ Create window “{query}”"),
                            Style::default().fg(rgb(theme.accent)),
                        )];
                        let row_rect = RatatuiRect::new(body.x, body.y, body.width, 1);
                        draw_list_row(&mut self.back, row_rect, theme, glyphs, true, &left, &[]);
                    } else {
                        draw_empty_modal_msg(&mut self.back, body, "No matches", theme);
                    }
                } else if body.height > 0 && body.width > 0 {
                    let vis = body.height as usize;
                    let (start, end) = window_slice(filtered.len(), sel, vis);
                    for (row_idx, (i, w)) in filtered
                        .iter()
                        .enumerate()
                        .skip(start)
                        .take(end - start)
                        .enumerate()
                    {
                        let (dot_sym, dot_col) = if w.is_current {
                            (glyphs.dot_on, theme.accent)
                        } else {
                            (glyphs.dot_off, theme.muted)
                        };
                        let left = vec![
                            (dot_sym.to_string(), Style::default().fg(rgb(dot_col))),
                            ("  ".to_string(), Style::default()),
                            (w.name.clone(), Style::default().fg(rgb(theme.bar_fg))),
                        ];
                        let right = vec![(
                            format!("{} tabs", w.tab_count),
                            Style::default().fg(rgb(theme.muted)),
                        )];
                        let row_rect = RatatuiRect::new(
                            body.x,
                            body.y.saturating_add(row_idx as u16),
                            body.width,
                            1,
                        );
                        draw_list_row(&mut self.back, row_rect, theme, glyphs, i == sel, &left, &right);
                    }
                    draw_scrollbar(
                        &mut self.back,
                        modal.right().saturating_sub(1),
                        body,
                        filtered.len(),
                        start,
                        vis,
                        theme,
                        glyphs,
                    );
                }
                layout.cursor.map(|(cx, cy)| (cx, cy, CursorShape::Beam))
            }
            OverlayState::TextPrompt { kind, input } => {
                let (title, icon, placeholder) = match kind {
                    PromptKind::RenameTab(_) => ("Rename Tab", glyphs.prompt, ""),
                    PromptKind::SaveFavorite(_) => ("Save as Favorite", glyphs.star, ""),
                    PromptKind::CreateWindow => ("New Window", glyphs.prompt, ""),
                    PromptKind::RenameWindow { current_name, .. } => {
                        ("Rename Window", glyphs.prompt, current_name.as_str())
                    }
                };
                let modal = modal_rect(area, 56, 5, false);
                let hints = [(glyphs.enter, "confirm"), ("esc", "cancel")];
                let layout = draw_modal(
                    &mut self.back,
                    area,
                    modal,
                    theme,
                    glyphs,
                    &ModalSpec {
                        title,
                        icon,
                        badge: None,
                        border: theme.overlay_border,
                        input: None,
                        hints: &hints,
                    },
                );
                let inner = layout.body;
                if inner.height > 0 && inner.width > 2 {
                    let field_y = inner.y.saturating_add(inner.height / 2);
                    let field_x = inner.x.saturating_add(1);
                    let field_w = inner.width.saturating_sub(2);
                    let field_max = field_x.saturating_add(field_w);
                    fill_row(
                        &mut self.back,
                        field_x,
                        field_y,
                        field_w,
                        Style::default()
                            .bg(rgb(theme.surface_alt))
                            .fg(rgb(theme.bar_fg)),
                    );
                    if input.is_empty() && !placeholder.is_empty() {
                        put_str(
                            &mut self.back,
                            field_x,
                            field_y,
                            &format!(" {placeholder}"),
                            Style::default()
                                .fg(rgb(theme.muted))
                                .bg(rgb(theme.surface_alt))
                                .add_modifier(Modifier::ITALIC),
                            field_max,
                        );
                    } else {
                        put_str(
                            &mut self.back,
                            field_x,
                            field_y,
                            &format!(" {input}"),
                            Style::default()
                                .fg(rgb(theme.bar_fg))
                                .bg(rgb(theme.surface_alt)),
                            field_max,
                        );
                    }
                    let cx = inner
                        .x
                        .saturating_add(2)
                        .saturating_add(input.width() as u16)
                        .min(inner.right().saturating_sub(1))
                        .min(area.width.saturating_sub(1))
                        .max(inner.x);
                    Some((cx, field_y, CursorShape::Beam))
                } else if inner.height > 0 && inner.width > 0 {
                    Some((
                        inner.x.min(area.width.saturating_sub(1)),
                        inner.y.min(area.height.saturating_sub(1)),
                        CursorShape::Beam,
                    ))
                } else {
                    None
                }
            }
            OverlayState::PinnedCloseConfirm | OverlayState::DeleteWindowConfirm { .. } => {
                let (title, msg, confirm_label) = match overlay {
                    OverlayState::PinnedCloseConfirm => (
                        "Close pinned tab?",
                        "This tab is pinned. Close it anyway?".to_string(),
                        " y  Close ",
                    ),
                    OverlayState::DeleteWindowConfirm { window_name, .. } => (
                        "Delete window?",
                        format!("Delete window “{window_name}” and all its tabs?"),
                        " y  Delete ",
                    ),
                    _ => unreachable!(),
                };
                let modal = modal_rect(area, 56, 7, false);
                let y_hint = format!("y/{}", glyphs.enter);
                let hints = [(y_hint.as_str(), "confirm"), ("n/esc", "cancel")];
                let layout = draw_modal(
                    &mut self.back,
                    area,
                    modal,
                    theme,
                    glyphs,
                    &ModalSpec {
                        title,
                        icon: glyphs.warn,
                        badge: None,
                        border: theme.danger,
                        input: None,
                        hints: &hints,
                    },
                );
                let inner = layout.body;
                if inner.height > 0 && inner.width > 0 {
                    let (msg_y, btn_y) = if inner.height >= 4 {
                        (inner.y.saturating_add(1), Some(inner.y.saturating_add(3)))
                    } else {
                        (inner.y, (inner.height >= 2).then_some(inner.y + 1))
                    };
                    let msg_trunc = truncate_width(&msg, inner.width as usize);
                    let msg_x = inner
                        .x
                        .saturating_add(inner.width.saturating_sub(msg_trunc.width() as u16) / 2);
                    put_str(
                        &mut self.back,
                        msg_x,
                        msg_y,
                        &msg_trunc,
                        Style::default()
                            .fg(rgb(theme.bar_fg))
                            .bg(rgb(theme.overlay_bg)),
                        inner.right(),
                    );
                    if let Some(by) = btn_y {
                        if by < inner.bottom() {
                            let btn_spans = vec![
                                (
                                    confirm_label.to_string(),
                                    Style::default()
                                        .fg(rgb(theme.overlay_bg))
                                        .bg(rgb(theme.danger))
                                        .add_modifier(Modifier::BOLD),
                                ),
                                (
                                    "   ".to_string(),
                                    Style::default().bg(rgb(theme.overlay_bg)),
                                ),
                                (
                                    " n  Cancel ".to_string(),
                                    Style::default()
                                        .fg(rgb(theme.bar_fg))
                                        .bg(rgb(theme.surface_alt)),
                                ),
                            ];
                            let total_w = spans_width(&btn_spans);
                            let bx = inner
                                .x
                                .saturating_add(inner.width.saturating_sub(total_w) / 2);
                            put_spans(&mut self.back, bx, by, &btn_spans, inner.right());
                        }
                    }
                }
                None
            }
        }
    }

    fn flush_to_stdout(&mut self, cursor: Option<(u16, u16, CursorShape)>) -> Result<()> {
        let mut out = BufWriter::new(stdout().lock());
        queue!(out, Hide)?;

        let mut last_fg: Option<RColor> = None;
        let mut last_bg: Option<RColor> = None;
        let mut last_mod: Option<Modifier> = None;
        let mut last_pos: Option<(u16, u16)> = None;

        if self.force_full_redraw {
            for y in 0..self.back.area.height {
                for x in 0..self.back.area.width {
                    if let Some(cell) = self.back.cell((x, y)) {
                        if !cell.skip {
                            emit_cell(
                                &mut out,
                                x,
                                y,
                                cell,
                                &mut last_fg,
                                &mut last_bg,
                                &mut last_mod,
                                &mut last_pos,
                            )?;
                        }
                    }
                }
            }
            self.force_full_redraw = false;
        } else {
            let diffs = self.front.diff(&self.back);
            for (x, y, cell) in diffs {
                emit_cell(
                    &mut out,
                    x,
                    y,
                    cell,
                    &mut last_fg,
                    &mut last_bg,
                    &mut last_mod,
                    &mut last_pos,
                )?;
            }
        }

        queue!(out, ResetColor, SetAttribute(Attribute::Reset))?;

        if let Some((cx, cy, shape)) = cursor {
            let ct_shape = match shape {
                CursorShape::Block => SetCursorStyle::DefaultUserShape,
                CursorShape::Underline => SetCursorStyle::SteadyUnderScore,
                CursorShape::Beam => SetCursorStyle::SteadyBar,
                CursorShape::Hidden => SetCursorStyle::DefaultUserShape,
            };
            if shape != CursorShape::Hidden {
                queue!(out, MoveTo(cx, cy), ct_shape, Show)?;
            }
        }

        out.flush()?;
        std::mem::swap(&mut self.front, &mut self.back);
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_cell<W: Write>(
    out: &mut W,
    x: u16,
    y: u16,
    cell: &RatatuiCell,
    last_fg: &mut Option<RColor>,
    last_bg: &mut Option<RColor>,
    last_mod: &mut Option<Modifier>,
    last_pos: &mut Option<(u16, u16)>,
) -> Result<()> {
    if *last_pos != Some((x, y)) {
        queue!(out, MoveTo(x, y))?;
    }
    if *last_mod != Some(cell.modifier) {
        queue!(out, SetAttribute(Attribute::Reset))?;
        *last_fg = None;
        *last_bg = None;
        if cell.modifier.contains(Modifier::BOLD) {
            queue!(out, SetAttribute(Attribute::Bold))?;
        }
        if cell.modifier.contains(Modifier::DIM) {
            queue!(out, SetAttribute(Attribute::Dim))?;
        }
        if cell.modifier.contains(Modifier::ITALIC) {
            queue!(out, SetAttribute(Attribute::Italic))?;
        }
        if cell.modifier.contains(Modifier::UNDERLINED) {
            queue!(out, SetAttribute(Attribute::Underlined))?;
        }
        if cell.modifier.contains(Modifier::REVERSED) {
            queue!(out, SetAttribute(Attribute::Reverse))?;
        }
        if cell.modifier.contains(Modifier::CROSSED_OUT) {
            queue!(out, SetAttribute(Attribute::CrossedOut))?;
        }
        *last_mod = Some(cell.modifier);
    }
    if *last_fg != Some(cell.fg) {
        queue!(out, SetForegroundColor(to_ct_color(cell.fg)))?;
        *last_fg = Some(cell.fg);
    }
    if *last_bg != Some(cell.bg) {
        queue!(out, SetBackgroundColor(to_ct_color(cell.bg)))?;
        *last_bg = Some(cell.bg);
    }
    queue!(out, Print(cell.symbol()))?;
    let w = cell.symbol().width().max(1) as u16;
    *last_pos = Some((x.saturating_add(w), y));
    Ok(())
}

fn to_ct_color(c: RColor) -> CtColor {
    match c {
        RColor::Reset => CtColor::Reset,
        RColor::Black => CtColor::Black,
        RColor::Red => CtColor::DarkRed,
        RColor::Green => CtColor::DarkGreen,
        RColor::Yellow => CtColor::DarkYellow,
        RColor::Blue => CtColor::DarkBlue,
        RColor::Magenta => CtColor::DarkMagenta,
        RColor::Cyan => CtColor::DarkCyan,
        RColor::Gray => CtColor::Grey,
        RColor::DarkGray => CtColor::DarkGrey,
        RColor::LightRed => CtColor::Red,
        RColor::LightGreen => CtColor::Green,
        RColor::LightYellow => CtColor::Yellow,
        RColor::LightBlue => CtColor::Blue,
        RColor::LightMagenta => CtColor::Magenta,
        RColor::LightCyan => CtColor::Cyan,
        RColor::White => CtColor::White,
        RColor::Indexed(i) => CtColor::AnsiValue(i),
        RColor::Rgb(r, g, b) => CtColor::Rgb { r, g, b },
    }
}

fn map_cell_color(c: CellColor) -> Option<RColor> {
    match c {
        CellColor::Default => None,
        CellColor::Indexed(i) => Some(RColor::Indexed(i)),
        CellColor::Rgb(r, g, b) => Some(RColor::Rgb(r, g, b)),
    }
}

fn build_tab_spans(
    idx: usize,
    tab: &termul_proto::TabSummary,
    max_title: usize,
    prefix_active: bool,
    theme: &Theme,
    glyphs: &Glyphs,
) -> Vec<(String, Style)> {
    let mut spans = Vec::new();
    if idx < 9 {
        let idx_style = if prefix_active {
            Style::default()
                .fg(rgb(theme.warning))
                .add_modifier(Modifier::BOLD)
        } else if tab.is_active {
            Style::default()
                .fg(rgb(theme.accent))
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(rgb(theme.muted))
        };
        spans.push((format!("{} ", idx + 1), idx_style));
    }
    if tab.pinned {
        spans.push((
            icon_prefix(glyphs.pin),
            Style::default().fg(rgb(theme.tab_pinned_fg)),
        ));
    }
    let title_limit = if tab.pinned {
        max_title.min(12)
    } else {
        max_title
    };
    let title_style = if tab.is_active {
        Style::default()
            .fg(rgb(theme.tab_active_fg))
            .add_modifier(Modifier::BOLD)
    } else if tab.pinned {
        Style::default().fg(rgb(theme.tab_pinned_fg))
    } else {
        Style::default().fg(rgb(theme.tab_inactive_fg))
    };
    spans.push((truncate_width(&tab.title, title_limit), title_style));

    if tab.is_favorite {
        spans.push((
            format!(" {}", glyphs.star),
            Style::default().fg(rgb(theme.warning)),
        ));
    }
    if tab.split_count > 1 {
        spans.push((
            format!(" {}{}", glyphs.split, tab.split_count),
            Style::default().fg(rgb(theme.muted)),
        ));
    }
    spans
}

#[allow(clippy::too_many_arguments)]
fn draw_tab_segment(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    spans: &[(String, Style)],
    bg: Rgb,
    bar_bg: Rgb,
    with_caps: bool,
    glyphs: &Glyphs,
    max_x: u16,
) -> u16 {
    let bg_color = rgb(bg);
    let bar_bg_color = rgb(bar_bg);
    let mut all = Vec::with_capacity(spans.len() + 4);
    if glyphs.tier == GlyphTier::Nerd {
        if with_caps {
            all.push((
                glyphs.cap_l.to_string(),
                Style::default().fg(bg_color).bg(bar_bg_color),
            ));
        } else {
            all.push((" ".to_string(), Style::default().bg(bar_bg_color)));
        }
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
    if glyphs.tier == GlyphTier::Nerd {
        if with_caps {
            all.push((
                glyphs.cap_r.to_string(),
                Style::default().fg(bg_color).bg(bar_bg_color),
            ));
        } else {
            all.push((" ".to_string(), Style::default().bg(bar_bg_color)));
        }
    }
    put_spans(buf, x, y, &all, max_x)
}

fn draw_empty_modal_msg(buf: &mut Buffer, body: RatatuiRect, msg: &str, theme: &Theme) {
    if body.height == 0 || body.width == 0 {
        return;
    }
    let trunc = truncate_width(msg, body.width as usize);
    let x = body
        .x
        .saturating_add(body.width.saturating_sub(trunc.width() as u16) / 2);
    let y = body.y.saturating_add(body.height / 2);
    put_str(
        buf,
        x,
        y,
        &trunc,
        Style::default()
            .fg(rgb(theme.muted))
            .bg(rgb(theme.overlay_bg)),
        body.right(),
    );
}

fn ssh_color_for_alias(alias: &str, config: &Config, theme: &Theme) -> Rgb {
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

fn format_ssh_pill(
    ssh: &SshContext,
    config: &Config,
    theme: &Theme,
    glyphs: &Glyphs,
) -> (String, Rgb) {
    let mut icon = glyphs.ssh.to_string();
    let has_nerd_or_unicode = glyphs.tier != GlyphTier::Ascii;

    for rule in &config.ssh.styles {
        if glob_match(&rule.pattern, &ssh.alias) {
            if !rule.icon.is_empty() && has_nerd_or_unicode {
                icon = rule.icon.clone();
            } else if !has_nerd_or_unicode && rule.color.eq_ignore_ascii_case("red") {
                icon = "!".to_string();
            }
            break;
        }
    }
    let color = ssh_color_for_alias(&ssh.alias, config, theme);

    let user_prefix = match config.ssh.show_user {
        ShowUserMode::Never => String::new(),
        ShowUserMode::Always | ShowUserMode::Auto => ssh
            .user
            .as_ref()
            .map(|u| format!("{u}@"))
            .unwrap_or_default(),
    };

    let jump_prefix = if config.ssh.show_jump_host {
        ssh.jump_host
            .as_ref()
            .map(|j| format!("{j} → "))
            .unwrap_or_default()
    } else {
        String::new()
    };

    (
        format!("{icon} {jump_prefix}{user_prefix}{}", ssh.alias),
        color,
    )
}

fn window_slice(total: usize, selected: usize, height: usize) -> (usize, usize) {
    if total == 0 || height == 0 {
        return (0, 0);
    }
    if total <= height {
        return (0, total);
    }
    let sel = selected.min(total - 1);
    let mut start = sel.saturating_sub(height / 2);
    if start + height > total {
        start = total - height;
    }
    (start, start + height)
}

fn draw_split_grid(
    back: &mut Buffer,
    rect: termul_core::Rect,
    grid: &SplitGrid,
    selection: Option<&SelectionOverlay>,
    search: Option<(&[SearchHit], usize)>,
    theme: &Theme,
) {
    let rows = rect.height.min(grid.rows);
    let cols = rect.width.min(grid.cols);

    for r in 0..rows {
        let cell_line_offset = r as i64 - grid.display_offset as i64;
        for c in 0..cols {
            let gcell = &grid.cells[r as usize * grid.cols as usize + c as usize];
            let bx = rect.x.saturating_add(c);
            let by = rect.y.saturating_add(r);

            let is_selected = selection.is_some_and(|sel| cell_in_selection(c, r, sel));
            let search_match = search.and_then(|(hits, active_idx)| {
                let mut any_match = false;
                for (idx, hit) in hits.iter().enumerate() {
                    if hit.line_offset as i64 == cell_line_offset
                        && c >= hit.start_col
                        && c < hit.end_col
                    {
                        if idx == active_idx {
                            return Some(true);
                        }
                        any_match = true;
                    }
                }
                any_match.then_some(false)
            });

            if (gcell.flags & FLAG_WIDE_CHAR_SPACER) != 0 {
                if let Some(cell) = back.cell_mut((bx, by)) {
                    cell.set_symbol(" ");
                    cell.set_skip(true);
                }
                continue;
            }

            let mut style = Style::default();
            if is_selected {
                style = style
                    .fg(rgb(theme.selection_fg))
                    .bg(rgb(theme.selection_bg));
            } else if let Some(is_active_hit) = search_match {
                if is_active_hit {
                    style = style
                        .fg(rgb(theme.bar_bg))
                        .bg(rgb(theme.accent))
                        .add_modifier(Modifier::BOLD);
                } else {
                    style = style
                        .fg(rgb(theme.search_match_fg))
                        .bg(rgb(theme.search_match_bg));
                }
            } else {
                if let Some(fg) = map_cell_color(gcell.fg) {
                    style = style.fg(fg);
                }
                if let Some(bg) = map_cell_color(gcell.bg) {
                    style = style.bg(bg);
                }
            }

            let mut mods = Modifier::empty();
            if (gcell.flags & FLAG_BOLD) != 0 {
                mods |= Modifier::BOLD;
            }
            if (gcell.flags & FLAG_DIM) != 0 {
                mods |= Modifier::DIM;
            }
            if (gcell.flags & FLAG_ITALIC) != 0 {
                mods |= Modifier::ITALIC;
            }
            if (gcell.flags & FLAG_UNDERLINE) != 0 {
                mods |= Modifier::UNDERLINED;
            }
            if (gcell.flags & FLAG_INVERSE) != 0 {
                mods |= Modifier::REVERSED;
            }
            if (gcell.flags & FLAG_STRIKETHROUGH) != 0 {
                mods |= Modifier::CROSSED_OUT;
            }
            style = style.add_modifier(mods);

            // Sanitize control / zero-width chars, and never emit a width-2 glyph at the final
            // column of a split (which would overwrite the split border or wrap the terminal).
            let raw_ch = if gcell.ch == '\0' || gcell.ch.is_control() {
                ' '
            } else {
                gcell.ch
            };
            let cw = unicode_width::UnicodeWidthChar::width(raw_ch).unwrap_or(0);
            let ch = if cw == 0 || (cw == 2 && c + 1 >= cols) {
                ' '
            } else {
                raw_ch
            };

            if let Some(cell) = back.cell_mut((bx, by)) {
                cell.set_skip(false);
                let mut buf = [0u8; 4];
                cell.set_symbol(ch.encode_utf8(&mut buf));
                cell.set_style(style);
            }
            if cw == 2 && c + 1 < cols {
                if let Some(spacer) = back.cell_mut((bx.saturating_add(1), by)) {
                    spacer.set_symbol(" ");
                    spacer.set_style(style);
                    spacer.set_skip(true);
                }
            }
        }
    }
}

fn cell_in_selection(col: u16, row: u16, sel: &SelectionOverlay) -> bool {
    let (sr, sc, er, ec) = if (sel.start_row, sel.start_col) <= (sel.end_row, sel.end_col) {
        (sel.start_row, sel.start_col, sel.end_row, sel.end_col)
    } else {
        (sel.end_row, sel.end_col, sel.start_row, sel.start_col)
    };
    if row < sr || row > er {
        return false;
    }
    if sr == er {
        return col >= sc && col <= ec;
    }
    if row == sr {
        col >= sc
    } else if row == er {
        col <= ec
    } else {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_window_slice_keeps_selected_visible() {
        assert_eq!(window_slice(3, 1, 10), (0, 3));
        assert_eq!(window_slice(20, 0, 5), (0, 5));
        assert_eq!(window_slice(20, 10, 5), (8, 13));
        assert_eq!(window_slice(20, 19, 5), (15, 20));
    }

    #[test]
    fn search_match_highlights_cells() {
        let theme = Theme::tokyo_night();
        let rect = termul_core::Rect::new(0, 0, 10, 2);
        let mut grid = SplitGrid::new(10, 2);
        grid.display_offset = 1;
        // Row 0 on screen corresponds to line_offset = -1
        for (i, ch) in "hello".chars().enumerate() {
            grid.cells[i].ch = ch;
        }
        let hits = vec![SearchHit {
            line_offset: -1,
            start_col: 1,
            end_col: 4,
            preview: "hello".into(),
        }];
        let mut back = Buffer::empty(RatatuiRect::new(0, 0, 10, 2));
        draw_split_grid(&mut back, rect, &grid, None, Some((&hits, 0)), &theme);

        // Matched cell (col 2, row 0) uses active search highlight
        let matched = back.cell((2, 0)).unwrap();
        assert_eq!(matched.bg, rgb(theme.accent));
        // Unmatched cell (col 0, row 0) keeps default bg
        let unmatched = back.cell((0, 0)).unwrap();
        assert_ne!(unmatched.bg, rgb(theme.accent));
    }

    fn test_snapshot() -> UiSnapshot {
        use termul_core::WindowId;
        use termul_proto::{ArchivedTabSummary, MouseMode, SplitLayoutInfo, TabSummary, WindowSummary};
        UiSnapshot {
            window_id: WindowId::from("w1"),
            window_name: "main".into(),
            windows: vec![WindowSummary {
                id: WindowId::from("w1"),
                name: "main".into(),
                tab_count: 1,
                is_current: true,
            }],
            active_tab: TabId::from("t1"),
            tabs: vec![TabSummary {
                id: TabId::from("t1"),
                title: "shell".into(),
                pinned: false,
                is_favorite: false,
                split_count: 1,
                is_active: true,
            }],
            focused_split: SplitId::from("s1"),
            zoomed: false,
            splits: vec![SplitLayoutInfo {
                id: SplitId::from("s1"),
                rect: termul_core::Rect::new(0, 1, 20, 4),
                focused: true,
                cwd: "/tmp".into(),
                process_name: "zsh".into(),
                ssh: None,
                pending_reconnect_cmd: None,
                mouse_mode: MouseMode::None,
            }],
            borders: vec![],
            focused_ssh: None,
            archive_count: 1,
            archived_tabs: vec![ArchivedTabSummary {
                id: TabId::from("a1"),
                window_id: WindowId::from("w1"),
                window_name: "main".into(),
                title: "dev".into(),
                warm: false,
                archived_at: 100,
                status_label: "cold".into(),
                ssh_alias: None,
            }],
            favorites: vec![],
            ssh_hosts: vec![],
        }
    }

    #[test]
    fn utf8_multibyte_notification_truncation_never_panics() {
        let mut r = Renderer::new(12, 5);
        let cfg = Config::default();
        let snap = test_snapshot();
        // Multi-byte UTF-8 chars (em-dash, stars, emoji, CJK) exceeding narrow terminal width
        let notice = "★ Tab ‘日本語🚀’ — archived successfully!";
        let _ = r.compose_frame(12, 5, &cfg, Some(&snap), &OverlayState::None, false, None, Some(notice));
        let _ = r.compose_frame(4, 2, &cfg, Some(&snap), &OverlayState::None, false, None, Some(notice));
        let _ = r.compose_frame(1, 1, &cfg, Some(&snap), &OverlayState::None, false, None, Some(notice));
    }

    #[test]
    fn tiny_terminal_overlays_never_underflow_or_panic() {
        let cfg = Config::default();
        let snap = test_snapshot();
        let overlays = vec![
            OverlayState::None,
            OverlayState::PinnedCloseConfirm,
            OverlayState::DeleteWindowConfirm {
                window_id: termul_core::WindowId::from("w1"),
                window_name: "work".into(),
            },
            OverlayState::TextPrompt {
                kind: PromptKind::RenameTab(TabId::from("t1")),
                input: "hello 🚀".into(),
            },
            OverlayState::TextPrompt {
                kind: PromptKind::RenameWindow {
                    id: termul_core::WindowId::from("w1"),
                    current_name: "main".into(),
                },
                input: "".into(),
            },
            OverlayState::QuickSwitcher {
                query: "sh".into(),
                selected: 99, // intentionally OOB
            },
            OverlayState::CommandPalette {
                query: "new".into(),
                selected: 99,
            },
            OverlayState::ArchiveDrawer {
                query: "".into(),
                selected: 99,
            },
            OverlayState::WindowSwitcher {
                query: "".into(),
                selected: 99,
            },
            OverlayState::ScrollbackSearch {
                split_id: SplitId::from("missing"),
                query: "err".into(),
                matches: vec![],
                selected: 5,
            },
        ];

        for &(w, h) in &[(1u16, 1u16), (2, 2), (10, 3), (12, 4), (20, 5)] {
            let mut r = Renderer::new(w, h);
            for ov in &overlays {
                let (_, cursor) = r.compose_frame(w, h, &cfg, Some(&snap), ov, true, None, Some("hi"));
                if let Some((cx, cy, _)) = cursor {
                    assert!(cx < w, "cursor x {cx} out of bounds for width {w}");
                    assert!(cy < h, "cursor y {cy} out of bounds for height {h}");
                }
            }
        }
    }

    #[test]
    fn wide_char_at_split_edge_and_scroll_badge_clamp_and_put_str_cleanup() {
        let theme = Theme::tokyo_night();
        let mut back = Buffer::empty(RatatuiRect::new(0, 0, 10, 2));

        // 1. Wide char at final column of split (col 4 of 5-col split) must not bleed into col 5
        let mut grid = SplitGrid::new(5, 1);
        grid.cells[4].ch = '中';
        draw_split_grid(
            &mut back,
            termul_core::Rect::new(0, 0, 5, 1),
            &grid,
            None,
            None,
            &theme,
        );
        assert_eq!(back.cell((4, 0)).unwrap().symbol(), " ");
        assert!(!back.cell((5, 0)).unwrap().skip);

        // 2. put_str clears orphaned wide-char halves and skips zero-width chars
        put_str(&mut back, 2, 1, "中文", Style::default(), 10);
        assert_eq!(back.cell((2, 1)).unwrap().symbol(), "中");
        assert!(back.cell((3, 1)).unwrap().skip);
        assert_eq!(back.cell((4, 1)).unwrap().symbol(), "文");
        assert!(back.cell((5, 1)).unwrap().skip);

        // Overwrite starting at col 3 (trailing spacer of '中') through col 4 (leading cell of '文')
        put_str(&mut back, 3, 1, "a\u{0301}b", Style::default(), 10);
        assert_eq!(back.cell((2, 1)).unwrap().symbol(), " "); // leading half cleared
        assert_eq!(back.cell((3, 1)).unwrap().symbol(), "a");
        assert_eq!(back.cell((4, 1)).unwrap().symbol(), "b");
        assert!(!back.cell((5, 1)).unwrap().skip); // orphaned spacer cleared
        assert_eq!(back.cell((5, 1)).unwrap().symbol(), " ");

        // 3. Scroll badge stays >= split.rect.x on narrow right split
        let mut r = Renderer::new(30, 5);
        let mut snap = test_snapshot();
        snap.splits[0].rect = termul_core::Rect::new(15, 1, 13, 3);
        r.apply_grid_damage(
            SplitId::from("s1"),
            13,
            3,
            CursorState {
                col: 0,
                row: 0,
                shape: CursorShape::Block,
                visible: true,
            },
            &[],
            1000,
            true,
        );
        r.compose_frame(30, 5, &Config::default(), Some(&snap), &OverlayState::None, false, None, None);
        // Column 14 (left of split.rect.x=15) must remain untouched
        assert_eq!(r.back.cell((14, 1)).unwrap().symbol(), " ");

        // 4. retain_splits prunes closed splits
        r.apply_grid_damage(
            SplitId::from("stale_split"),
            10,
            3,
            CursorState {
                col: 0,
                row: 0,
                shape: CursorShape::Block,
                visible: true,
            },
            &[],
            0,
            true,
        );
        assert!(r.split_grids.contains_key(&SplitId::from("stale_split")));
        r.retain_splits(&snap);
        assert!(!r.split_grids.contains_key(&SplitId::from("stale_split")));
        assert!(r.split_grids.contains_key(&SplitId::from("s1")));
    }

    #[test]
    fn four_position_status_bars_produce_valid_non_overlapping_hit_regions() {
        use termul_proto::{SplitLayoutInfo, TabSummary, WindowSummary};

        let mut snap = UiSnapshot {
            window_id: termul_core::WindowId::from("w1"),
            window_name: "main".into(),
            windows: vec![WindowSummary {
                id: termul_core::WindowId::from("w1"),
                name: "main".into(),
                tab_count: 2,
                is_current: true,
            }],
            tabs: vec![
                TabSummary {
                    id: TabId::from("t1"),
                    title: "shell".into(),
                    pinned: true,
                    is_favorite: false,
                    split_count: 1,
                    is_active: true,
                },
                TabSummary {
                    id: TabId::from("t2"),
                    title: "logs".into(),
                    pinned: false,
                    is_favorite: true,
                    split_count: 2,
                    is_active: false,
                },
            ],
            active_tab: TabId::from("t1"),
            splits: Vec::new(),
            borders: Vec::new(),
            focused_split: SplitId::from("s1"),
            zoomed: false,
            focused_ssh: None,
            archive_count: 3,
            archived_tabs: Vec::new(),
            favorites: Vec::new(),
            ssh_hosts: Vec::new(),
        };

        for pos in [
            TabBarPosition::Bottom,
            TabBarPosition::Top,
            TabBarPosition::Left,
            TabBarPosition::Right,
        ] {
            let cfg = Config {
                tab_bar_position: pos,
                ..Default::default()
            };
            let (bar_rect, content_rect) = pos.layout_rects(100, 30, cfg.tab_bar_width);
            snap.splits = vec![SplitLayoutInfo {
                id: SplitId::from("s1"),
                rect: content_rect,
                focused: true,
                cwd: "/tmp".into(),
                process_name: "zsh".into(),
                ssh: None,
                pending_reconnect_cmd: None,
                mouse_mode: termul_proto::MouseMode::None,
            }];

            let mut r = Renderer::new(100, 30);
            let (hits, _) =
                r.compose_frame(100, 30, &cfg, Some(&snap), &OverlayState::None, true, None, Some("saved"));
            assert_eq!(hits.tab_bar_rect, bar_rect, "bar rect for {pos:?}");
            assert_eq!(hits.tab_rects.len(), 2, "tab hits for {pos:?}");
            for (_, tr) in &hits.tab_rects {
                assert!(bar_rect.contains(tr.x, tr.y), "tab hit inside bar for {pos:?}");
                assert!(!content_rect.contains(tr.x, tr.y), "tab hit outside content for {pos:?}");
            }
            let arch = hits.archive_badge_rect.expect("archive badge hit");
            assert!(bar_rect.contains(arch.x, arch.y));
            let fav = hits.favorite_badge_rect.expect("favorite badge hit");
            assert!(bar_rect.contains(fav.x, fav.y));

            // Tiny screen smoke check for left/right/bottom/top
            let mut r_tiny = Renderer::new(12, 6);
            let _ = r_tiny.compose_frame(12, 6, &cfg, Some(&snap), &OverlayState::None, false, None, None);
            let mut r_one = Renderer::new(1, 1);
            let _ = r_one.compose_frame(1, 1, &cfg, Some(&snap), &OverlayState::None, false, None, None);
        }
    }

    fn buffer_to_ansi(buf: &Buffer) -> String {
        use std::fmt::Write;
        let mut out = String::new();
        for y in 0..buf.area.height {
            let mut last_fg: Option<RColor> = None;
            let mut last_bg: Option<RColor> = None;
            let mut last_mod: Option<Modifier> = None;
            for x in 0..buf.area.width {
                let Some(cell) = buf.cell((x, y)) else {
                    continue;
                };
                if cell.skip {
                    continue;
                }
                if last_mod != Some(cell.modifier) {
                    out.push_str("\x1b[0m");
                    last_fg = None;
                    last_bg = None;
                    if cell.modifier.contains(Modifier::BOLD) {
                        out.push_str("\x1b[1m");
                    }
                    if cell.modifier.contains(Modifier::DIM) {
                        out.push_str("\x1b[2m");
                    }
                    if cell.modifier.contains(Modifier::ITALIC) {
                        out.push_str("\x1b[3m");
                    }
                    if cell.modifier.contains(Modifier::UNDERLINED) {
                        out.push_str("\x1b[4m");
                    }
                    if cell.modifier.contains(Modifier::REVERSED) {
                        out.push_str("\x1b[7m");
                    }
                    last_mod = Some(cell.modifier);
                }
                if last_fg != Some(cell.fg) {
                    match cell.fg {
                        RColor::Reset => out.push_str("\x1b[39m"),
                        RColor::Rgb(r, g, b) => {
                            let _ = write!(out, "\x1b[38;2;{r};{g};{b}m");
                        }
                        RColor::Indexed(i) => {
                            let _ = write!(out, "\x1b[38;5;{i}m");
                        }
                        _ => out.push_str("\x1b[39m"),
                    }
                    last_fg = Some(cell.fg);
                }
                if last_bg != Some(cell.bg) {
                    match cell.bg {
                        RColor::Reset => out.push_str("\x1b[49m"),
                        RColor::Rgb(r, g, b) => {
                            let _ = write!(out, "\x1b[48;2;{r};{g};{b}m");
                        }
                        RColor::Indexed(i) => {
                            let _ = write!(out, "\x1b[48;5;{i}m");
                        }
                        _ => out.push_str("\x1b[49m"),
                    }
                    last_bg = Some(cell.bg);
                }
                out.push_str(cell.symbol());
            }
            out.push_str("\x1b[0m\n");
        }
        out
    }

    fn buffer_to_plain(buf: &Buffer) -> String {
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                let Some(cell) = buf.cell((x, y)) else {
                    continue;
                };
                if cell.skip {
                    continue;
                }
                out.push_str(cell.symbol());
            }
            out.push('\n');
        }
        out
    }

    fn seed_lines(r: &mut Renderer, sid: &SplitId, w: u16, h: u16, lines: &[&str]) {
        let mut cells = Vec::new();
        for (row_idx, line) in lines.iter().enumerate() {
            if row_idx >= h as usize {
                break;
            }
            for (col_idx, ch) in line.chars().enumerate() {
                if col_idx >= w as usize {
                    break;
                }
                cells.push(DirtyCell {
                    col: col_idx as u16,
                    row: row_idx as u16,
                    ch,
                    fg: CellColor::Default,
                    bg: CellColor::Default,
                    flags: 0,
                });
            }
        }
        r.apply_grid_damage(
            sid.clone(),
            w,
            h,
            CursorState {
                col: 2,
                row: lines.len().min(h.saturating_sub(1) as usize) as u16,
                shape: CursorShape::Block,
                visible: true,
            },
            &cells,
            0,
            true,
        );
    }

    #[test]
    #[ignore]
    fn design_preview() {
        use termul_core::{BorderSegment, FavoriteId, Rect, WindowId};
        use termul_proto::{
            ArchivedTabSummary, FavoriteSummary, MouseMode, SplitLayoutInfo, TabSummary,
            WindowSummary,
        };

        let make_snap = || UiSnapshot {
            window_id: WindowId::from("w1"),
            window_name: "main".into(),
            windows: vec![
                WindowSummary {
                    id: WindowId::from("w1"),
                    name: "main".into(),
                    tab_count: 5,
                    is_current: true,
                },
                WindowSummary {
                    id: WindowId::from("w2"),
                    name: "ops".into(),
                    tab_count: 2,
                    is_current: false,
                },
                WindowSummary {
                    id: WindowId::from("w3"),
                    name: "playground".into(),
                    tab_count: 1,
                    is_current: false,
                },
            ],
            active_tab: TabId::from("t3"),
            tabs: vec![
                TabSummary {
                    id: TabId::from("t1"),
                    title: "api".into(),
                    pinned: true,
                    is_favorite: false,
                    split_count: 1,
                    is_active: false,
                },
                TabSummary {
                    id: TabId::from("t2"),
                    title: "db".into(),
                    pinned: true,
                    is_favorite: true,
                    split_count: 1,
                    is_active: false,
                },
                TabSummary {
                    id: TabId::from("t3"),
                    title: "termul · cargo".into(),
                    pinned: false,
                    is_favorite: false,
                    split_count: 3,
                    is_active: true,
                },
                TabSummary {
                    id: TabId::from("t4"),
                    title: "logs".into(),
                    pinned: false,
                    is_favorite: false,
                    split_count: 1,
                    is_active: false,
                },
                TabSummary {
                    id: TabId::from("t5"),
                    title: "notes".into(),
                    pinned: false,
                    is_favorite: false,
                    split_count: 1,
                    is_active: false,
                },
            ],
            focused_split: SplitId::from("sb"),
            zoomed: false,
            splits: vec![
                SplitLayoutInfo {
                    id: SplitId::from("sa"),
                    rect: Rect::new(0, 1, 55, 29),
                    focused: false,
                    cwd: "~/c2/src/termul".into(),
                    process_name: "cargo".into(),
                    ssh: None,
                    pending_reconnect_cmd: None,
                    mouse_mode: MouseMode::None,
                },
                SplitLayoutInfo {
                    id: SplitId::from("sb"),
                    rect: Rect::new(56, 1, 54, 14),
                    focused: true,
                    cwd: "/var/log".into(),
                    process_name: "ssh".into(),
                    ssh: Some(SshContext {
                        alias: "prod-db".into(),
                        user: None,
                        jump_host: None,
                        raw_command: vec!["ssh".into(), "prod-db".into()],
                    }),
                    pending_reconnect_cmd: None,
                    mouse_mode: MouseMode::None,
                },
                SplitLayoutInfo {
                    id: SplitId::from("sc"),
                    rect: Rect::new(56, 16, 54, 14),
                    focused: false,
                    cwd: "/srv/app".into(),
                    process_name: "ssh".into(),
                    ssh: Some(SshContext {
                        alias: "staging-db".into(),
                        user: None,
                        jump_host: None,
                        raw_command: vec!["ssh".into(), "staging-db".into()],
                    }),
                    pending_reconnect_cmd: None,
                    mouse_mode: MouseMode::None,
                },
            ],
            borders: vec![
                BorderSegment {
                    axis: Axis::Horizontal,
                    x: 55,
                    y: 1,
                    len: 29,
                    branch_path: vec![],
                    parent_rect: Rect::new(0, 1, 110, 29),
                },
                BorderSegment {
                    axis: Axis::Vertical,
                    x: 56,
                    y: 15,
                    len: 54,
                    branch_path: vec![true],
                    parent_rect: Rect::new(56, 1, 54, 29),
                },
            ],
            focused_ssh: Some(SshContext {
                alias: "prod-db".into(),
                user: None,
                jump_host: None,
                raw_command: vec!["ssh".into(), "prod-db".into()],
            }),
            archive_count: 7,
            archived_tabs: vec![ArchivedTabSummary {
                id: TabId::from("arch1"),
                window_id: WindowId::from("w1"),
                window_name: "main".into(),
                title: "api-worker".into(),
                warm: true,
                archived_at: termul_core::now_unix_secs() - 120,
                status_label: "● running: cargo watch".into(),
                ssh_alias: None,
            }],
            favorites: vec![
                FavoriteSummary {
                    id: FavoriteId::from("f1"),
                    name: "api-stack".into(),
                    split_count: 3,
                },
                FavoriteSummary {
                    id: FavoriteId::from("f2"),
                    name: "prod-triage".into(),
                    split_count: 2,
                },
            ],
            ssh_hosts: vec!["prod-api".into(), "staging-db".into()],
        };

        let mut cfg = Config::default();
        let snap = make_snap();
        let g_unicode = Glyphs::for_tier(GlyphTier::Unicode);
        let g_nerd = Glyphs::for_tier(GlyphTier::Nerd);

        let mut all_ansi = String::new();
        let mut record = |title: &str, buf: &Buffer| {
            let plain = buffer_to_plain(buf);
            let ansi = buffer_to_ansi(buf);
            println!("=== {title} ===\n{plain}");
            all_ansi.push_str(&format!("\n\x1b[1;36m=== {title} ===\x1b[0m\n{ansi}"));
        };

        let init_renderer = |w: u16, h: u16| -> Renderer {
            let mut r = Renderer::new(w, h);
            seed_lines(
                &mut r,
                &SplitId::from("sa"),
                55,
                29,
                &[
                    "$ cargo watch -x test",
                    "   Compiling termul-client v0.1.0",
                    "    Finished `dev` profile in 0.84s",
                    "test result: ok. 19 passed; 0 failed",
                ],
            );
            seed_lines(
                &mut r,
                &SplitId::from("sb"),
                54,
                14,
                &[
                    "prod-db:~$ tail -n 3 /var/log/postgres.log",
                    "INFO connection accepted host=10.0.1.4",
                    "ERROR lock wait timeout exceeded",
                    "WARN retry attempt 1 succeeded",
                ],
            );
            seed_lines(
                &mut r,
                &SplitId::from("sc"),
                54,
                14,
                &[
                    "staging-db:~$ systemctl status api",
                    "● api.service - active (running)",
                ],
            );
            r
        };

        // 1. tokyo-night Unicode
        let mut r = init_renderer(110, 30);
        r.compose_frame_with_glyphs(
            110,
            30,
            &cfg,
            Some(&snap),
            &OverlayState::None,
            false,
            None,
            None,
            &g_unicode,
        );
        record("1. tokyo-night (Unicode)", &r.back);

        // 2. tokyo-night Nerd
        r.compose_frame_with_glyphs(
            110,
            30,
            &cfg,
            Some(&snap),
            &OverlayState::None,
            false,
            None,
            None,
            &g_nerd,
        );
        record("2. tokyo-night (Nerd)", &r.back);

        // 3. catppuccin-mocha, rose-pine, minimal (Unicode)
        for theme_name in ["catppuccin-mocha", "rose-pine", "minimal"] {
            cfg.theme = theme_name.to_string();
            r.compose_frame_with_glyphs(
                110,
                30,
                &cfg,
                Some(&snap),
                &OverlayState::None,
                false,
                None,
                None,
                &g_unicode,
            );
            record(&format!("3. {theme_name} (Unicode)"), &r.back);
        }
        cfg.theme = "tokyo-night".to_string();

        // 4. QuickSwitcher
        r.compose_frame_with_glyphs(
            110,
            30,
            &cfg,
            Some(&snap),
            &OverlayState::QuickSwitcher {
                query: String::new(),
                selected: 1,
            },
            false,
            None,
            None,
            &g_unicode,
        );
        record("4. QuickSwitcher", &r.back);

        // 5. CommandPalette
        r.compose_frame_with_glyphs(
            110,
            30,
            &cfg,
            Some(&snap),
            &OverlayState::CommandPalette {
                query: String::new(),
                selected: 2,
            },
            false,
            None,
            None,
            &g_unicode,
        );
        record("5. CommandPalette", &r.back);

        // 6. ArchiveDrawer
        r.compose_frame_with_glyphs(
            110,
            30,
            &cfg,
            Some(&snap),
            &OverlayState::ArchiveDrawer {
                query: String::new(),
                selected: 0,
            },
            false,
            None,
            None,
            &g_unicode,
        );
        record("6. ArchiveDrawer", &r.back);

        // 7. WindowSwitcher
        r.compose_frame_with_glyphs(
            110,
            30,
            &cfg,
            Some(&snap),
            &OverlayState::WindowSwitcher {
                query: String::new(),
                selected: 0,
            },
            false,
            None,
            None,
            &g_unicode,
        );
        record("7. WindowSwitcher", &r.back);

        // 8. TextPrompt RenameTab
        r.compose_frame_with_glyphs(
            110,
            30,
            &cfg,
            Some(&snap),
            &OverlayState::TextPrompt {
                kind: PromptKind::RenameTab(TabId::from("t3")),
                input: "my-tab".into(),
            },
            false,
            None,
            None,
            &g_unicode,
        );
        record("8. TextPrompt RenameTab", &r.back);

        // 9. PinnedCloseConfirm
        r.compose_frame_with_glyphs(
            110,
            30,
            &cfg,
            Some(&snap),
            &OverlayState::PinnedCloseConfirm,
            false,
            None,
            None,
            &g_unicode,
        );
        record("9. PinnedCloseConfirm", &r.back);

        // 10. ScrollbackSearch on B
        r.compose_frame_with_glyphs(
            110,
            30,
            &cfg,
            Some(&snap),
            &OverlayState::ScrollbackSearch {
                split_id: SplitId::from("sb"),
                query: "err".into(),
                matches: vec![
                    SearchHit {
                        line_offset: 2,
                        start_col: 0,
                        end_col: 5,
                        preview: "ERROR".into(),
                    },
                    SearchHit {
                        line_offset: 3,
                        start_col: 1,
                        end_col: 4,
                        preview: "err".into(),
                    },
                ],
                selected: 0,
            },
            false,
            None,
            None,
            &g_unicode,
        );
        record("10. ScrollbackSearch", &r.back);

        // 11. prefix_active + zoomed + notification
        let mut zoomed_snap = snap.clone();
        zoomed_snap.zoomed = true;
        zoomed_snap.borders.clear();
        zoomed_snap.splits = vec![SplitLayoutInfo {
            id: SplitId::from("sb"),
            rect: Rect::new(0, 1, 110, 29),
            focused: true,
            cwd: "/var/log".into(),
            process_name: "ssh".into(),
            ssh: snap.focused_ssh.clone(),
            pending_reconnect_cmd: None,
            mouse_mode: MouseMode::None,
        }];
        r.compose_frame_with_glyphs(
            110,
            30,
            &cfg,
            Some(&zoomed_snap),
            &OverlayState::None,
            true,
            None,
            Some("Tab archived"),
            &g_unicode,
        );
        record("11. Prefix + Zoomed + Toast", &r.back);

        // 12. Empty-tabs state
        let mut empty_snap = snap.clone();
        empty_snap.tabs.clear();
        empty_snap.splits.clear();
        empty_snap.borders.clear();
        empty_snap.focused_ssh = None;
        r.compose_frame_with_glyphs(
            110,
            30,
            &cfg,
            Some(&empty_snap),
            &OverlayState::None,
            false,
            None,
            None,
            &g_unicode,
        );
        record("12. Empty State", &r.back);

        // 13. Small terminal 60x12 with QuickSwitcher
        let mut r_small = Renderer::new(60, 12);
        r_small.compose_frame_with_glyphs(
            60,
            12,
            &cfg,
            Some(&snap),
            &OverlayState::QuickSwitcher {
                query: String::new(),
                selected: 0,
            },
            false,
            None,
            None,
            &g_unicode,
        );
        record("13. Small 60x12 QuickSwitcher", &r_small.back);

        let out_path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../target/design-preview.ansi"
        );
        std::fs::create_dir_all(std::path::Path::new(out_path).parent().unwrap()).unwrap();
        std::fs::write(out_path, all_ansi).unwrap();
    }
}
