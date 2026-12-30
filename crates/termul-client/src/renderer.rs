use crate::overlays::{
    filter_archived_tabs, filter_extracted_items, filter_favorites, filter_key_bindings,
    filter_move_tab_windows, filter_palette_entries, filter_pane_picker_tabs,
    filter_ssh_hosts, filter_window_switcher, format_key_display, fuzzy_match_indices,
    paste_confirm_line_count, recent_tab_list, resolve_visible_search_match,
    summarize_paste_window, visible_search_total_matches, KeyBindingItem, OverlayState,
    PaneTransferMode, PromptKind, ScrollbackSearchDir, ScrollbackState, SplitSearchState,
    TextInput, WindowSwitcherEntry, SETTINGS_ROW_COUNT,
};
use crate::ui_kit::{
    blend_rgb, draw_list_row, draw_modal, draw_preview_card, draw_rounded_pill,
    draw_scrollbar, draw_section_header, fill_rect, fill_row, highlight_spans, hint_spans,
    icon_prefix, modal_rect, put_spans, put_str, put_str_end, rounded_pill_width, spans_width,
    ssh_color_for_alias, ssh_tint_for_alias, theme_color, truncate_width, GlyphTier, Glyphs,
    ModalSpec,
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
use std::io::{stdout, Write};
use termul_core::{
    glob_match, Axis, Config, NerdFontsMode, Rect, Rgb, ShowUserMode, SplitId, SshContext,
    TabBarPosition, TabId, Theme, ThemeColor,
};
use termul_proto::{
    CellColor, CharFindKind, CursorShape, CursorState, DirtyCell, ExtractedItemKind,
    ScrollbackSelectionKind, SearchHit, SearchMode, UiSnapshot, FLAG_BOLD, FLAG_DIM, FLAG_INVERSE,
    FLAG_ITALIC, FLAG_SELECTED, FLAG_STRIKETHROUGH, FLAG_UNDERLINE, FLAG_WIDE_CHAR_SPACER,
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
    pub history_size: u32,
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
            history_size: 0,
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
        history_size: u32,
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
        self.history_size = history_size;
    }
}

#[derive(Debug, Clone)]
pub struct SelectionOverlay {
    pub split_id: SplitId,
    pub start_col: u16,
    pub start_row: i32,
    pub end_col: u16,
    pub end_row: i32,
}

#[derive(Debug, Clone)]
pub struct TabDragOverlay {
    pub dragged_tab: TabId,
    pub target_index: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct HitRegions {
    pub tab_bar_rect: Rect,
    pub tab_rects: Vec<(TabId, Rect)>,
    pub archive_badge_rect: Option<Rect>,
    pub favorite_badge_rect: Option<Rect>,
    pub settings_row_rects: Vec<Rect>,
    pub settings_config_btn_rect: Option<Rect>,
    pub search_pill_rect: Option<Rect>,
    pub search_pill_rects: Vec<(SplitId, Rect)>,
    pub paste_confirm_visible_lines: usize,
}

impl Default for HitRegions {
    fn default() -> Self {
        Self {
            tab_bar_rect: Rect::new(0, 0, 0, 0),
            tab_rects: Vec::new(),
            archive_badge_rect: None,
            favorite_badge_rect: None,
            settings_row_rects: Vec::new(),
            settings_config_btn_rect: None,
            search_pill_rect: None,
            search_pill_rects: Vec::new(),
            paste_confirm_visible_lines: 0,
        }
    }
}

pub struct Renderer {
    front: Buffer,
    back: Buffer,
    pub split_grids: HashMap<SplitId, SplitGrid>,
    force_full_redraw: bool,
    out_buf: Vec<u8>,
}

impl Renderer {
    pub fn new(cols: u16, rows: u16) -> Self {
        let area = RatatuiRect::new(0, 0, cols.max(1), rows.max(1));
        Self {
            front: Buffer::empty(area),
            back: Buffer::empty(area),
            split_grids: HashMap::new(),
            force_full_redraw: true,
            out_buf: Vec::new(),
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
        history_size: u32,
        clear_first: bool,
    ) {
        let grid = self
            .split_grids
            .entry(split_id)
            .or_insert_with(|| SplitGrid::new(target_cols, target_rows));
        grid.resize(target_cols, target_rows);
        grid.apply_damage(cursor, dirty_cells, display_offset, history_size, clear_first);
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
        split_searches: &HashMap<SplitId, SplitSearchState>,
        prefix_active: bool,
        selection: Option<&SelectionOverlay>,
        tab_drag: Option<&TabDragOverlay>,
        notification: Option<&str>,
    ) -> Result<HitRegions> {
        let glyphs = Glyphs::resolve(config.nerd_fonts);
        let (hits, desired_cursor) = self.compose_frame_with_glyphs_and_searches(
            cols,
            rows,
            config,
            snapshot,
            overlay,
            split_searches,
            prefix_active,
            selection,
            tab_drag,
            notification,
            &glyphs,
        );
        self.flush_to_stdout(desired_cursor)?;
        Ok(hits)
    }

    #[cfg(test)]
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
        tab_drag: Option<&TabDragOverlay>,
        notification: Option<&str>,
    ) -> (HitRegions, Option<(u16, u16, CursorShape)>) {
        let glyphs = Glyphs::resolve(config.nerd_fonts);
        self.compose_frame_with_glyphs_and_searches(
            cols,
            rows,
            config,
            snapshot,
            overlay,
            &HashMap::new(),
            prefix_active,
            selection,
            tab_drag,
            notification,
            &glyphs,
        )
    }

    #[cfg(test)]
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
        tab_drag: Option<&TabDragOverlay>,
        notification: Option<&str>,
        glyphs: &Glyphs,
    ) -> (HitRegions, Option<(u16, u16, CursorShape)>) {
        self.compose_frame_with_glyphs_and_searches(
            cols,
            rows,
            config,
            snapshot,
            overlay,
            &HashMap::new(),
            prefix_active,
            selection,
            tab_drag,
            notification,
            glyphs,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn compose_frame_with_glyphs_and_searches(
        &mut self,
        cols: u16,
        rows: u16,
        config: &Config,
        snapshot: Option<&UiSnapshot>,
        overlay: &OverlayState,
        split_searches: &HashMap<SplitId, SplitSearchState>,
        prefix_active: bool,
        selection: Option<&SelectionOverlay>,
        tab_drag: Option<&TabDragOverlay>,
        notification: Option<&str>,
        glyphs: &Glyphs,
    ) -> (HitRegions, Option<(u16, u16, CursorShape)>) {
        let area = RatatuiRect::new(0, 0, cols.max(1), rows.max(1));
        if self.back.area != area {
            self.resize(cols, rows);
        }
        self.back.reset();

        let theme = Theme::by_name(&config.theme);
        self.draw_viewport_padding(area, config, &theme);
        let mut hits = HitRegions::default();
        let mut desired_cursor: Option<(u16, u16, CursorShape)> = None;

        if let Some(snap) = snapshot {
            hits = self.draw_tab_bar(
                area,
                config,
                &theme,
                glyphs,
                snap,
                overlay,
                prefix_active,
                tab_drag,
            );

            if snap.tabs.is_empty() {
                self.draw_empty_state(area, config, &theme, glyphs, snap);
            } else {
                let active_visible_hit = match overlay {
                    OverlayState::VisibleScreenSearch {
                        results, selected, ..
                    } => resolve_visible_search_match(results, *selected)
                        .map(|(sid, local_idx, _)| (sid, local_idx)),
                    _ => None,
                };
                let scrollback_split_id = match overlay {
                    OverlayState::Scrollback(sb) => Some(&sb.split_id),
                    _ => None,
                };
                let multi_split = snap.splits.len() > 1;
                for split in &snap.splits {
                    if let Some(grid) = self.split_grids.get(&split.id) {
                        let search_for_split: Option<(&[SearchHit], Option<usize>)> = match overlay
                        {
                            OverlayState::VisibleScreenSearch { results, .. } => results
                                .iter()
                                .find(|(sid, _)| sid == &split.id)
                                .map(|(_, hits)| {
                                    let local_active = active_visible_hit
                                        .filter(|(sid, _)| *sid == &split.id)
                                        .map(|(_, idx)| idx);
                                    (hits.as_slice(), local_active)
                                }),
                            OverlayState::Scrollback(sb)
                                if sb.split_id == split.id && !sb.search_matches.is_empty() =>
                            {
                                let sel = sb
                                    .search_selected
                                    .unwrap_or(0)
                                    .min(sb.search_matches.len() - 1);
                                Some((sb.search_matches.as_slice(), Some(sel)))
                            }
                            _ => split_searches
                                .get(&split.id)
                                .filter(|ss| !ss.matches.is_empty())
                                .map(|ss| {
                                    let sel = ss.selected.min(ss.matches.len() - 1);
                                    (ss.matches.as_slice(), Some(sel))
                                }),
                        };
                        let sb_cursor = if scrollback_split_id == Some(&split.id) && grid.cursor.visible {
                            Some((grid.cursor.col, grid.cursor.row))
                        } else {
                            None
                        };
                        let dim_inactive = config.dim_inactive_splits && multi_split && !split.focused;
                        draw_split_grid(
                            &mut self.back,
                            split.rect,
                            grid,
                            selection.filter(|s| s.split_id == split.id),
                            search_for_split,
                            sb_cursor,
                            dim_inactive,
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
                        let bg = theme_color(theme.overlay_bg);
                        fill_row(
                            &mut self.back,
                            split.rect.x,
                            by,
                            split.rect.width,
                            Style::default().bg(bg),
                        );
                        let mut spans = vec![
                            (
                                glyphs.notch.to_string(),
                                Style::default().fg(theme_color(theme.warning)).bg(bg),
                            ),
                            (
                                " Disconnected · ".to_string(),
                                Style::default().fg(theme_color(theme.fg_muted)).bg(bg),
                            ),
                            (
                                format!("ssh {alias}"),
                                Style::default()
                                    .fg(theme_color(theme.fg))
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
                self.draw_split_badges(config, snap, overlay, &theme, glyphs);
            }

            if matches!(overlay, OverlayState::None) {
                for split in &snap.splits {
                    if let Some(ss) = split_searches.get(&split.id) {
                        let pill_cur = draw_floating_search_pill(
                            &mut self.back,
                            area,
                            config,
                            &theme,
                            glyphs,
                            snap,
                            &mut hits,
                            &split.id,
                            glyphs.search,
                            None,
                            ss.mode,
                            ss.error.as_deref(),
                            &ss.query,
                            ss.matches.len(),
                            ss.selected,
                            split.focused,
                        );
                        if split.focused {
                            if let Some(c) = pill_cur {
                                desired_cursor = Some(c);
                            }
                        }
                    }
                }
            }

            if let Some(ov_cursor) =
                self.draw_overlay(area, config, &theme, glyphs, snap, overlay, &mut hits)
            {
                desired_cursor = Some(ov_cursor);
            }
        }

        if let Some(notice) = notification {
            let (_, content) = config.layout_rects(area.width, area.height);
            let ny = if content.height >= 4 {
                content.bottom().saturating_sub(2)
            } else {
                content.bottom().saturating_sub(1)
            };
            let max_w = content.width.saturating_sub(3);
            let bg = theme_color(theme.overlay_bg);
            if max_w >= 4 && content.height >= 2 {
                let text = truncate_width(notice, max_w.saturating_sub(3) as usize);
                let toast_w = (text.width() as u16).saturating_add(3).min(max_w);
                let nx = content.right().saturating_sub(toast_w.saturating_add(2));
                fill_row(&mut self.back, nx, ny, toast_w, Style::default().bg(bg));
                let spans = vec![
                    (
                        glyphs.notch.to_string(),
                        Style::default().fg(theme_color(theme.accent)).bg(bg),
                    ),
                    (
                        format!(" {text} "),
                        Style::default().fg(theme_color(theme.fg)).bg(bg),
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
                    Style::default().fg(theme_color(theme.fg)).bg(bg),
                    content.right(),
                );
            }
        }

        (hits, desired_cursor)
    }

    fn draw_empty_state(
        &mut self,
        area: RatatuiRect,
        config: &Config,
        theme: &Theme,
        glyphs: &Glyphs,
        snap: &UiSnapshot,
    ) {
        let (_, content) = config.layout_rects(area.width, area.height);
        if content.height == 0 || content.width == 0 {
            return;
        }
        let content_top = content.y;
        let content_h = content.height;

        let key_style = Style::default()
            .fg(theme_color(theme.fg))
            .bg(theme_color(theme.surface_alt))
            .add_modifier(Modifier::BOLD);
        let muted = Style::default().fg(theme_color(theme.fg_muted));
        let subtle = Style::default().fg(theme_color(theme.fg_subtle));
        let prefix = format_key_display(config.keys.prefix.primary());
        let switcher = format_key_display(config.keys.quick_switcher.primary());
        let palette = format_key_display(config.keys.command_palette.primary());
        let rule = glyphs.h_rule.repeat(24.min(content.width.saturating_sub(4) as usize));

        let prefix_cap = format!(" {prefix} c ");
        let switcher_cap = format!(" {switcher} ");
        let palette_cap = format!(" {palette} ");
        let arch_cap = format!(" {prefix} A ");
        let cap_w = [
            prefix_cap.width(),
            switcher_cap.width(),
            palette_cap.width(),
            arch_cap.width(),
        ]
        .into_iter()
        .max()
        .unwrap_or(0);
        let pad_after = |s: &str| -> String {
            let extra = cap_w.saturating_sub(s.width()) + 2;
            " ".repeat(extra)
        };

        let lines: [Vec<(String, Style)>; 7] = [
            vec![
                (
                    format!("{} ", glyphs.workspace),
                    Style::default().fg(theme_color(theme.accent)),
                ),
                (
                    "termul".to_string(),
                    Style::default()
                        .fg(theme_color(theme.fg))
                        .add_modifier(Modifier::BOLD),
                ),
            ],
            vec![(format!("No open tabs in {}", snap.window_name), muted)],
            vec![(rule, Style::default().fg(theme_color(theme.border_inactive)))],
            vec![
                (prefix_cap.clone(), key_style),
                (format!("{}New tab", pad_after(&prefix_cap)), subtle),
            ],
            vec![
                (switcher_cap.clone(), key_style),
                (
                    format!("{}Recent tabs", pad_after(&switcher_cap)),
                    subtle,
                ),
            ],
            vec![
                (palette_cap.clone(), key_style),
                (
                    format!("{}Command palette", pad_after(&palette_cap)),
                    subtle,
                ),
            ],
            vec![
                (arch_cap.clone(), key_style),
                (format!("{}Archive drawer", pad_after(&arch_cap)), subtle),
            ],
        ];
        let block_w = lines.iter().map(|l| spans_width(l)).max().unwrap_or(0);
        let start_x = content
            .x
            .saturating_add(content.width.saturating_sub(block_w) / 2);
        let start_y = content_top.saturating_add(content_h.saturating_sub(7) / 2);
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

    fn draw_viewport_padding(&mut self, area: RatatuiRect, config: &Config, theme: &Theme) {
        let pad = config.effective_padding(area.width, area.height);
        if pad.is_zero() {
            return;
        }
        let frame_style = Style::default()
            .fg(theme_color(theme.fg_subtle))
            .bg(theme_color(theme.frame_bg));
        if pad.top > 0 {
            fill_rect(
                &mut self.back,
                RatatuiRect::new(0, 0, area.width, pad.top),
                frame_style,
            );
        }
        if pad.bottom > 0 {
            let by = area.height.saturating_sub(pad.bottom);
            fill_rect(
                &mut self.back,
                RatatuiRect::new(0, by, area.width, pad.bottom),
                frame_style,
            );
        }
        let mid_y = pad.top;
        let mid_bottom = area.height.saturating_sub(pad.bottom);
        let mid_h = mid_bottom.saturating_sub(mid_y);
        if mid_h > 0 {
            if pad.left > 0 {
                fill_rect(
                    &mut self.back,
                    RatatuiRect::new(0, mid_y, pad.left, mid_h),
                    frame_style,
                );
            }
            if pad.right > 0 {
                let rx = area.width.saturating_sub(pad.right);
                fill_rect(
                    &mut self.back,
                    RatatuiRect::new(rx, mid_y, pad.right, mid_h),
                    frame_style,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_tab_bar(
        &mut self,
        area: RatatuiRect,
        config: &Config,
        theme: &Theme,
        glyphs: &Glyphs,
        snap: &UiSnapshot,
        overlay: &OverlayState,
        prefix_active: bool,
        tab_drag: Option<&TabDragOverlay>,
    ) -> HitRegions {
        let (bar_rect, _) = config.layout_rects(area.width, area.height);
        if bar_rect.width == 0 || bar_rect.height == 0 {
            return HitRegions::default();
        }
        if config.tab_bar_position.is_vertical() {
            self.draw_vertical_tab_bar(
                bar_rect,
                config,
                theme,
                glyphs,
                snap,
                overlay,
                prefix_active,
                tab_drag,
            )
        } else {
            self.draw_horizontal_tab_bar(
                bar_rect,
                config,
                theme,
                glyphs,
                snap,
                overlay,
                prefix_active,
                tab_drag,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_horizontal_tab_bar(
        &mut self,
        bar_rect: Rect,
        config: &Config,
        theme: &Theme,
        glyphs: &Glyphs,
        snap: &UiSnapshot,
        overlay: &OverlayState,
        prefix_active: bool,
        tab_drag: Option<&TabDragOverlay>,
    ) -> HitRegions {
        let bar_y = bar_rect.y;
        let mut hits = HitRegions {
            tab_bar_rect: bar_rect,
            ..Default::default()
        };

        let eff_pad = config.effective_padding(self.back.area.width, self.back.area.height);
        let dock_outer_bg = if !eff_pad.is_zero() {
            theme_color(theme.frame_bg)
        } else {
            RColor::Reset
        };
        let bar_bg = theme_color(theme.bar_bg);
        let rounded_dock = theme.bar_bg != ThemeColor::Reset && bar_rect.width >= 20;
        let (mut x, mut right_x) = if rounded_dock {
            fill_row(
                &mut self.back,
                bar_rect.x,
                bar_y,
                bar_rect.width,
                Style::default().fg(theme_color(theme.fg)).bg(dock_outer_bg),
            );
            let outer_pad = if eff_pad.left > 0 || eff_pad.right > 0 {
                0u16
            } else if bar_rect.width >= 30 {
                1u16
            } else {
                0
            };
            let cap_l = bar_rect.x.saturating_add(outer_pad);
            let cap_r = bar_rect.right().saturating_sub(outer_pad);
            if !glyphs.pill_l.is_empty() && cap_r > cap_l.saturating_add(4) {
                let cap_st = Style::default().fg(bar_bg).bg(dock_outer_bg);
                put_str(&mut self.back, cap_l, bar_y, glyphs.pill_l, cap_st, cap_r);
                let inner_start = cap_l.saturating_add(1);
                let inner_end = cap_r.saturating_sub(1);
                fill_row(
                    &mut self.back,
                    inner_start,
                    bar_y,
                    inner_end.saturating_sub(inner_start),
                    Style::default().fg(theme_color(theme.fg)).bg(bar_bg),
                );
                put_str(
                    &mut self.back,
                    inner_end,
                    bar_y,
                    glyphs.pill_r,
                    cap_st,
                    cap_r,
                );
                (inner_start, inner_end)
            } else {
                fill_row(
                    &mut self.back,
                    cap_l,
                    bar_y,
                    cap_r.saturating_sub(cap_l),
                    Style::default().fg(theme_color(theme.fg)).bg(bar_bg),
                );
                (cap_l, cap_r)
            }
        } else {
            fill_row(
                &mut self.back,
                bar_rect.x,
                bar_y,
                bar_rect.width,
                Style::default().fg(theme_color(theme.fg)).bg(bar_bg),
            );
            (bar_rect.x, bar_rect.right())
        };

        // 1. Archive badge (quiet text counter)
        let arch_fg = if snap.archive_count > 0 {
            theme.fg_muted
        } else {
            theme.fg_subtle
        };
        let arch_text = format!(" {} {} ", glyphs.archive, snap.archive_count);
        let arch_w = arch_text.width() as u16;
        if right_x > x.saturating_add(arch_w).saturating_add(2) {
            let start = right_x - arch_w;
            put_str(
                &mut self.back,
                start,
                bar_y,
                &arch_text,
                Style::default().fg(theme_color(arch_fg)).bg(bar_bg),
                right_x,
            );
            hits.archive_badge_rect = Some(Rect::new(start, bar_y, arch_w, 1));
            right_x = start.saturating_sub(1);
        }

        // 2. Favorite star badge
        let has_fav = snap.tabs.iter().any(|t| t.is_active && t.is_favorite);
        let star_text = format!(" {} ", glyphs.star);
        let star_w = star_text.width() as u16;
        if right_x > x.saturating_add(star_w).saturating_add(2) {
            let start = right_x - star_w;
            let star_fg = if has_fav {
                theme.warning
            } else {
                theme.fg_subtle
            };
            put_str(
                &mut self.back,
                start,
                bar_y,
                &star_text,
                Style::default().fg(theme_color(star_fg)).bg(bar_bg),
                right_x,
            );
            hits.favorite_badge_rect = Some(Rect::new(start, bar_y, star_w, 1));
            right_x = start.saturating_sub(1);
        }

        // 3. Soft-tinted rounded SSH context tag
        if config.ssh.enabled {
            if let Some(ref ssh) = snap.focused_ssh {
                let (tag_text, tag_fg, tag_bg) = format_ssh_tag(ssh, config, theme, glyphs);
                let spans = vec![(
                    tag_text,
                    Style::default()
                        .fg(theme_color(tag_fg))
                        .add_modifier(Modifier::BOLD),
                )];
                let tw = rounded_pill_width(&spans, tag_bg, glyphs);
                if right_x > x.saturating_add(tw).saturating_add(2) {
                    let start = right_x - tw;
                    draw_rounded_pill(
                        &mut self.back,
                        start,
                        bar_y,
                        &spans,
                        tag_bg,
                        theme.bar_bg,
                        glyphs,
                        right_x,
                    );
                    right_x = start.saturating_sub(1);
                }
            }
        }

        // 4. Soft-tinted rounded SYNC & ZOOM tags
        if snap.sync_typing {
            let spans = vec![(
                "SYNC".to_string(),
                Style::default()
                    .fg(theme_color(theme.warning))
                    .add_modifier(Modifier::BOLD),
            )];
            let tw = rounded_pill_width(&spans, theme.warning_bg, glyphs);
            if right_x > x.saturating_add(tw).saturating_add(2) {
                let start = right_x - tw;
                draw_rounded_pill(
                    &mut self.back,
                    start,
                    bar_y,
                    &spans,
                    theme.warning_bg,
                    theme.bar_bg,
                    glyphs,
                    right_x,
                );
                right_x = start.saturating_sub(1);
            }
        }
        if snap.zoomed {
            let spans = vec![(
                format!("{}ZOOM", icon_prefix(glyphs.zoom)),
                Style::default()
                    .fg(theme_color(theme.info))
                    .add_modifier(Modifier::BOLD),
            )];
            let tw = rounded_pill_width(&spans, theme.info_bg, glyphs);
            if right_x > x.saturating_add(tw).saturating_add(2) {
                let start = right_x - tw;
                draw_rounded_pill(
                    &mut self.back,
                    start,
                    bar_y,
                    &spans,
                    theme.info_bg,
                    theme.bar_bg,
                    glyphs,
                    right_x,
                );
                right_x = start.saturating_sub(1);
            }
        }

        // Far-left anchor: quiet workspace label OR tinted rounded PREFIX / SCROLLBACK pill
        if prefix_active {
            let spans = vec![
                (
                    format!("{} ", glyphs.notch),
                    Style::default().fg(theme_color(theme.warning)),
                ),
                (
                    "PREFIX".to_string(),
                    Style::default()
                        .fg(theme_color(theme.warning))
                        .add_modifier(Modifier::BOLD),
                ),
            ];
            let pw = rounded_pill_width(&spans, theme.warning_bg, glyphs);
            if x.saturating_add(pw) < right_x {
                x = draw_rounded_pill(
                    &mut self.back,
                    x,
                    bar_y,
                    &spans,
                    theme.warning_bg,
                    theme.bar_bg,
                    glyphs,
                    right_x,
                );
                x = x.saturating_add(1);
            }
        } else if let OverlayState::Scrollback(sb) = overlay {
            let (mode_lbl, is_visual) = scrollback_mode_label(sb);
            let (fg_c, bg_c) = if is_visual {
                (theme.info, theme.info_bg)
            } else {
                (theme.warning, theme.warning_bg)
            };
            let spans = vec![
                (
                    format!("{} ", glyphs.notch),
                    Style::default().fg(theme_color(fg_c)),
                ),
                (
                    mode_lbl.to_string(),
                    Style::default()
                        .fg(theme_color(fg_c))
                        .add_modifier(Modifier::BOLD),
                ),
            ];
            let pw = rounded_pill_width(&spans, bg_c, glyphs);
            if x.saturating_add(pw) < right_x {
                x = draw_rounded_pill(
                    &mut self.back,
                    x,
                    bar_y,
                    &spans,
                    bg_c,
                    theme.bar_bg,
                    glyphs,
                    right_x,
                );
                x = x.saturating_add(1);
            }
        } else {
            let win_spans = vec![
                (
                    format!(" {} ", glyphs.workspace),
                    Style::default()
                        .fg(theme_color(theme.fg_subtle))
                        .bg(bar_bg),
                ),
                (
                    format!("{} ", snap.window_name),
                    Style::default()
                        .fg(theme_color(theme.fg_muted))
                        .bg(bar_bg),
                ),
            ];
            let ww = spans_width(&win_spans);
            if x.saturating_add(ww) < right_x {
                x = put_spans(&mut self.back, x, bar_y, &win_spans, right_x);
            }
        }

        // Subtle divider between workspace anchor and tab strip
        let sep_w = glyphs.sep.width() as u16;
        if x.saturating_add(sep_w).saturating_add(1) < right_x {
            x = put_str_end(
                &mut self.back,
                x,
                bar_y,
                glyphs.sep,
                Style::default()
                    .fg(theme_color(theme.border_inactive))
                    .bg(bar_bg),
                right_x,
            );
            x = x.saturating_add(1);
        }

        if snap.tabs.is_empty() || x >= right_x {
            return hits;
        }

        let pin_sep = if glyphs.tier == GlyphTier::Ascii {
            " || "
        } else {
            " ┃ "
        };
        let pin_sep_w = pin_sep.width() as u16;
        let avail = right_x.saturating_sub(x);
        let chosen_max_title = [24usize, 18, 12, 8].into_iter().find(|&max_t| {
            let mut total_w = 0u16;
            for (i, tab) in snap.tabs.iter().enumerate() {
                if i > 0 && !tab.pinned && snap.tabs[i - 1].pinned {
                    total_w = total_w.saturating_add(pin_sep_w);
                }
                let spans = build_tab_spans(i, tab, max_t, prefix_active, false, false, theme, glyphs);
                total_w = total_w.saturating_add(spans_width(&spans));
            }
            total_w <= avail
        });

        let max_title = chosen_max_title.unwrap_or(8);
        let segs: Vec<TabRenderSeg> = snap
            .tabs
            .iter()
            .enumerate()
            .map(|(i, tab)| {
                let is_dragged = tab_drag.is_some_and(|d| d.dragged_tab == tab.id);
                let is_drop_target =
                    tab_drag.is_some_and(|d| d.target_index == Some(i) && d.dragged_tab != tab.id);
                let mut spans = build_tab_spans(
                    i,
                    tab,
                    max_title,
                    prefix_active,
                    is_dragged,
                    is_drop_target,
                    theme,
                    glyphs,
                );
                if is_dragged {
                    for (_, st) in &mut spans {
                        *st = st.add_modifier(Modifier::DIM | Modifier::ITALIC);
                    }
                }
                let w = spans_width(&spans);
                (i, spans, w)
            })
            .collect();

        let (slice_start, slice_end) = if chosen_max_title.is_some() {
            (0, snap.tabs.len())
        } else {
            let active_idx = snap.tabs.iter().position(|t| t.is_active).unwrap_or(0);
            window_horizontal_tabs(&snap.tabs, &segs, active_idx, avail, pin_sep_w)
        };

        if slice_start > 0 {
            let left_ind = format!("{}{} ", glyphs.chev_l, slice_start);
            x = put_str_end(
                &mut self.back,
                x,
                bar_y,
                &left_ind,
                Style::default()
                    .fg(theme_color(theme.fg_subtle))
                    .bg(bar_bg),
                right_x,
            );
        }

        for (i, mut spans, seg_w) in segs
            .into_iter()
            .skip(slice_start)
            .take(slice_end.saturating_sub(slice_start))
        {
            let tab = &snap.tabs[i];
            if i > slice_start
                && !tab.pinned
                && snap.tabs[i - 1].pinned
                && x.saturating_add(pin_sep_w) < right_x
            {
                x = put_str_end(
                    &mut self.back,
                    x,
                    bar_y,
                    pin_sep,
                    Style::default()
                        .fg(theme_color(theme.info))
                        .bg(bar_bg)
                        .add_modifier(Modifier::BOLD),
                    right_x,
                );
            }

            let is_dragged = tab_drag.is_some_and(|d| d.dragged_tab == tab.id);
            let is_drop_target =
                tab_drag.is_some_and(|d| d.target_index == Some(i) && d.dragged_tab != tab.id);
            let right_overflow_reserve = if slice_end < snap.tabs.len() { 5 } else { 0 };
            if x.saturating_add(seg_w).saturating_add(right_overflow_reserve) > right_x
                && i != slice_start
            {
                break;
            }

            let seg_bg = if is_dragged || is_drop_target {
                theme.surface_alt
            } else if tab.is_active {
                theme.tab_active_bg
            } else if tab.pinned {
                theme.tab_pinned_bg
            } else {
                theme.bar_bg
            };
            let seg_bg_color = theme_color(seg_bg);

            // Give active tabs and pinned tabs rounded pill end-caps when Nerd glyphs + distinct RGB bg are active.
            let round_caps = !glyphs.pill_l.is_empty()
                && seg_bg != theme.bar_bg
                && seg_bg != ThemeColor::Reset
                && spans.len() >= 2;
            if round_caps {
                let cap_st = Style::default().fg(seg_bg_color).bg(bar_bg);
                if spans[0].0.width() == 1 {
                    spans[0] = (glyphs.pill_l.to_string(), cap_st);
                }
                if let Some(last) = spans.last_mut() {
                    if last.0 == " " {
                        *last = (glyphs.pill_r.to_string(), cap_st);
                    }
                }
            }

            let styled_spans: Vec<(String, Style)> = spans
                .into_iter()
                .map(|(txt, st)| {
                    if st.bg.is_none() {
                        (txt, st.bg(seg_bg_color))
                    } else {
                        (txt, st)
                    }
                })
                .collect();

            let start_x = x;
            let end_x = put_spans(&mut self.back, start_x, bar_y, &styled_spans, right_x);
            if is_drop_target && start_x < end_x {
                let marker = if glyphs.tier == GlyphTier::Ascii {
                    "|"
                } else {
                    "┃"
                };
                if let Some(cell) = self.back.cell_mut((start_x, bar_y)) {
                    cell.set_skip(false);
                    cell.set_symbol(marker);
                    cell.set_style(
                        Style::default()
                            .fg(theme_color(theme.accent))
                            .bg(seg_bg_color)
                            .add_modifier(Modifier::BOLD),
                    );
                }
            }
            hits.tab_rects.push((
                tab.id.clone(),
                Rect::new(start_x, bar_y, end_x.saturating_sub(start_x), 1),
            ));
            x = end_x;
        }

        if slice_end < snap.tabs.len() {
            let hidden = snap.tabs.len() - slice_end;
            let more = format!(" +{hidden}");
            x = put_str_end(
                &mut self.back,
                x,
                bar_y,
                &more,
                Style::default()
                    .fg(theme_color(theme.fg_subtle))
                    .bg(bar_bg),
                right_x,
            );
        }

        // Contextual inline Prefix or Scrollback key hints in unused horizontal bar space
        if prefix_active && right_x.saturating_sub(x) >= 12 {
            let mut hx = x.saturating_add(2);
            let hints = [
                ("c", "new"),
                ("\\", "split"),
                ("-", "vsplit"),
                ("x", "close"),
                ("z", "zoom"),
                ("[", "scroll"),
                ("?", "keys"),
                ("p", "switch"),
                (":", "palette"),
                ("w", "win"),
            ];
            let k_style = Style::default()
                .fg(theme_color(theme.fg))
                .bg(bar_bg)
                .add_modifier(Modifier::BOLD);
            let l_style = Style::default().fg(theme_color(theme.fg_subtle)).bg(bar_bg);
            for (idx, (k, lbl)) in hints.iter().enumerate() {
                let piece_w = (k.width() + 1 + lbl.width() + if idx > 0 { 2 } else { 0 }) as u16;
                if hx.saturating_add(piece_w) >= right_x {
                    break;
                }
                if idx > 0 {
                    hx = put_str_end(&mut self.back, hx, bar_y, "  ", l_style, right_x);
                }
                hx = put_str_end(&mut self.back, hx, bar_y, k, k_style, right_x);
                hx = put_str_end(
                    &mut self.back,
                    hx,
                    bar_y,
                    &format!(" {lbl}"),
                    l_style,
                    right_x,
                );
            }
        } else if let OverlayState::Scrollback(sb) = overlay {
            if right_x.saturating_sub(x) >= 12 {
                let mut hx = x.saturating_add(2);
                let hints: &[(&str, &str)] = if sb.selection.is_some() {
                    &[
                        ("hjkl", "extend"),
                        ("y/↵", "copy"),
                        ("o", "swap"),
                        ("v", "char"),
                        ("V", "line"),
                        ("esc", "clear"),
                        ("q", "exit"),
                    ]
                } else {
                    &[
                        ("hjkl", "move"),
                        ("PgUp/Dn", "page"),
                        ("g/G", "top/bot"),
                        ("/", "find"),
                        ("v", "sel"),
                        ("V", "line"),
                        ("q", "exit"),
                    ]
                };
                let k_style = Style::default()
                    .fg(theme_color(theme.fg))
                    .bg(bar_bg)
                    .add_modifier(Modifier::BOLD);
                let l_style = Style::default().fg(theme_color(theme.fg_subtle)).bg(bar_bg);
                for (idx, (k, lbl)) in hints.iter().enumerate() {
                    let piece_w = (k.width() + 1 + lbl.width() + if idx > 0 { 2 } else { 0 }) as u16;
                    if hx.saturating_add(piece_w) >= right_x {
                        break;
                    }
                    if idx > 0 {
                        hx = put_str_end(&mut self.back, hx, bar_y, "  ", l_style, right_x);
                    }
                    hx = put_str_end(&mut self.back, hx, bar_y, k, k_style, right_x);
                    hx = put_str_end(
                        &mut self.back,
                        hx,
                        bar_y,
                        &format!(" {lbl}"),
                        l_style,
                        right_x,
                    );
                }
            }
        }

        hits
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_vertical_tab_bar(
        &mut self,
        bar_rect: Rect,
        config: &Config,
        theme: &Theme,
        glyphs: &Glyphs,
        snap: &UiSnapshot,
        overlay: &OverlayState,
        prefix_active: bool,
        tab_drag: Option<&TabDragOverlay>,
    ) -> HitRegions {
        let mut hits = HitRegions {
            tab_bar_rect: bar_rect,
            ..Default::default()
        };
        let eff_pad = config.effective_padding(self.back.area.width, self.back.area.height);
        let card_outer_bg = if !eff_pad.is_zero() {
            theme_color(theme.frame_bg)
        } else {
            RColor::Reset
        };
        let bar_bg = theme_color(theme.bar_bg);
        let rounded_card = glyphs.rounded && bar_rect.width >= 10 && bar_rect.height >= 6;
        let (content_rect, inner_x, inner_right) = if rounded_card {
            fill_rect(
                &mut self.back,
                RatatuiRect::new(bar_rect.x, bar_rect.y, bar_rect.width, bar_rect.height),
                Style::default().fg(theme_color(theme.fg)).bg(card_outer_bg),
            );
            let border_st = Style::default()
                .fg(theme_color(theme.border_inactive))
                .bg(card_outer_bg);
            let x0 = bar_rect.x;
            let x1 = bar_rect.right().saturating_sub(1);
            let y0 = bar_rect.y;
            let y1 = bar_rect.bottom().saturating_sub(1);
            put_str(&mut self.back, x0, y0, "╭", border_st, bar_rect.right());
            put_str(&mut self.back, x1, y0, "╮", border_st, bar_rect.right());
            put_str(&mut self.back, x0, y1, "╰", border_st, bar_rect.right());
            put_str(&mut self.back, x1, y1, "╯", border_st, bar_rect.right());
            for cx in (x0 + 1)..x1 {
                put_str(&mut self.back, cx, y0, "─", border_st, bar_rect.right());
                put_str(&mut self.back, cx, y1, "─", border_st, bar_rect.right());
            }
            for cy in (y0 + 1)..y1 {
                put_str(&mut self.back, x0, cy, "│", border_st, bar_rect.right());
                put_str(&mut self.back, x1, cy, "│", border_st, bar_rect.right());
            }
            let interior = Rect::new(
                bar_rect.x + 1,
                bar_rect.y + 1,
                bar_rect.width.saturating_sub(2),
                bar_rect.height.saturating_sub(2),
            );
            fill_rect(
                &mut self.back,
                RatatuiRect::new(interior.x, interior.y, interior.width, interior.height),
                Style::default().fg(theme_color(theme.fg)).bg(bar_bg),
            );
            (interior, interior.x, interior.right())
        } else {
            for r in bar_rect.y..bar_rect.bottom() {
                fill_row(
                    &mut self.back,
                    bar_rect.x,
                    r,
                    bar_rect.width,
                    Style::default().fg(theme_color(theme.fg)).bg(bar_bg),
                );
            }
            let (ix, ir, sep_x) = if bar_rect.width >= 2 {
                match config.tab_bar_position {
                    TabBarPosition::Left => (
                        bar_rect.x,
                        bar_rect.right().saturating_sub(1),
                        Some(bar_rect.right().saturating_sub(1)),
                    ),
                    TabBarPosition::Right => (
                        bar_rect.x.saturating_add(1),
                        bar_rect.right(),
                        Some(bar_rect.x),
                    ),
                    _ => (bar_rect.x, bar_rect.right(), None),
                }
            } else {
                (bar_rect.x, bar_rect.right(), None)
            };
            if let Some(sx) = sep_x {
                for r in bar_rect.y..bar_rect.bottom() {
                    if let Some(cell) = self.back.cell_mut((sx, r)) {
                        cell.set_skip(false);
                        cell.set_symbol(glyphs.sep);
                        cell.set_style(
                            Style::default()
                                .fg(theme_color(theme.border_inactive))
                                .bg(bar_bg),
                        );
                    }
                }
            }
            (bar_rect, ix, ir)
        };

        let inner_w = inner_right.saturating_sub(inner_x);
        if inner_w == 0 || content_rect.height == 0 {
            return hits;
        }

        // Header row: quiet workspace name (or tinted PREFIX / SCROLLBACK)
        if prefix_active {
            let pbg = theme_color(theme.warning_bg);
            fill_row(
                &mut self.back,
                inner_x,
                content_rect.y,
                inner_w,
                Style::default().bg(pbg),
            );
            let label = truncate_width(&format!("{} PREFIX", glyphs.notch), inner_w as usize);
            put_str(
                &mut self.back,
                inner_x,
                content_rect.y,
                &label,
                Style::default()
                    .fg(theme_color(theme.warning))
                    .bg(pbg)
                    .add_modifier(Modifier::BOLD),
                inner_right,
            );
        } else if let OverlayState::Scrollback(sb) = overlay {
            let (mode_lbl, is_visual) = scrollback_mode_label(sb);
            let (fg_c, bg_c) = if is_visual {
                (theme.info, theme.info_bg)
            } else {
                (theme.warning, theme.warning_bg)
            };
            let sbg = theme_color(bg_c);
            fill_row(
                &mut self.back,
                inner_x,
                content_rect.y,
                inner_w,
                Style::default().bg(sbg),
            );
            let label = truncate_width(&format!("{} {mode_lbl}", glyphs.notch), inner_w as usize);
            put_str(
                &mut self.back,
                inner_x,
                content_rect.y,
                &label,
                Style::default()
                    .fg(theme_color(fg_c))
                    .bg(sbg)
                    .add_modifier(Modifier::BOLD),
                inner_right,
            );
        } else {
            let win_label = truncate_width(
                &format!(" {} {}", glyphs.workspace, snap.window_name),
                inner_w as usize,
            );
            put_str(
                &mut self.back,
                inner_x,
                content_rect.y,
                &win_label,
                Style::default()
                    .fg(theme_color(theme.fg_muted))
                    .bg(bar_bg)
                    .add_modifier(Modifier::BOLD),
                inner_right,
            );
        }
        if content_rect.height >= 4 {
            let rule_y = content_rect.y.saturating_add(1);
            let rule = glyphs.h_rule.repeat(inner_w as usize);
            put_str(
                &mut self.back,
                inner_x,
                rule_y,
                &rule,
                Style::default()
                    .fg(theme_color(theme.border_inactive))
                    .bg(bar_bg),
                inner_right,
            );
        }

        // Footer rows from bottom upward (badges + optional status tags)
        let mut footer_top = content_rect.bottom();
        let min_footer_top = content_rect.y.saturating_add(1);
        if footer_top > min_footer_top {
            footer_top -= 1;
            let fy = footer_top;
            let has_fav = snap.tabs.iter().any(|t| t.is_active && t.is_favorite);
            let star_fg = if has_fav {
                theme.warning
            } else {
                theme.fg_subtle
            };
            let star_text = format!(" {} ", glyphs.star);
            let star_w = (star_text.width() as u16).min(inner_w);
            put_str(
                &mut self.back,
                inner_x,
                fy,
                &star_text,
                Style::default().fg(theme_color(star_fg)).bg(bar_bg),
                inner_right,
            );
            hits.favorite_badge_rect = Some(Rect::new(inner_x, fy, star_w, 1));

            let arch_fg = if snap.archive_count > 0 {
                theme.fg_muted
            } else {
                theme.fg_subtle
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
                    Style::default().fg(theme_color(arch_fg)).bg(bar_bg),
                    inner_right,
                );
                hits.archive_badge_rect = Some(Rect::new(ax, fy, arch_w, 1));
            }
        }

        // Soft-tinted status tags in sidebar footer
        let mut status_lines: Vec<(String, ThemeColor, ThemeColor)> = Vec::new();
        if config.ssh.enabled {
            if let Some(ref ssh) = snap.focused_ssh {
                status_lines.push(format_ssh_tag(ssh, config, theme, glyphs));
            }
        }
        if snap.sync_typing {
            status_lines.push(("SYNC".to_string(), theme.warning, theme.warning_bg));
        }
        if snap.zoomed {
            status_lines.push((
                format!("{}ZOOM", icon_prefix(glyphs.zoom)),
                theme.info,
                theme.info_bg,
            ));
        }
        for (text, fg_color, bg_color) in status_lines.into_iter().rev() {
            if footer_top <= min_footer_top {
                break;
            }
            footer_top -= 1;
            let sy = footer_top;
            let bgc = theme_color(bg_color);
            let fgc = theme_color(fg_color);
            fill_row(&mut self.back, inner_x, sy, inner_w, Style::default().bg(bgc));
            let line = truncate_width(&format!(" {text}"), inner_w as usize);
            put_str(
                &mut self.back,
                inner_x,
                sy,
                &line,
                Style::default()
                    .fg(fgc)
                    .bg(bgc)
                    .add_modifier(Modifier::BOLD),
                inner_right,
            );
        }

        let tabs_start = content_rect
            .y
            .saturating_add(if content_rect.height >= 4 { 2 } else { 1 });
        if footer_top > tabs_start.saturating_add(1) {
            footer_top -= 1;
            let rule = glyphs.h_rule.repeat(inner_w as usize);
            put_str(
                &mut self.back,
                inner_x,
                footer_top,
                &rule,
                Style::default()
                    .fg(theme_color(theme.border_inactive))
                    .bg(bar_bg),
                inner_right,
            );
        }
        let tabs_avail = footer_top.saturating_sub(tabs_start) as usize;
        if tabs_avail == 0 || snap.tabs.is_empty() {
            return hits;
        }

        let active_idx = snap.tabs.iter().position(|t| t.is_active).unwrap_or(0);
        let (slice_start, slice_end) = window_slice(snap.tabs.len(), active_idx, tabs_avail);
        let max_title = inner_w.saturating_sub(6).max(3) as usize;
        let mut ry = tabs_start;
        let visible_count = slice_end.saturating_sub(slice_start);
        let has_pinned_vis = (slice_start..slice_end).any(|idx| snap.tabs[idx].pinned);
        let has_unpinned_vis = (slice_start..slice_end).any(|idx| !snap.tabs[idx].pinned);
        let slack = tabs_avail.saturating_sub(visible_count);
        let draw_group_headers =
            (has_pinned_vis && has_unpinned_vis && slack >= 2) || (has_pinned_vis && !has_unpinned_vis && slack >= 1);
        let draw_pinned_break = has_pinned_vis && has_unpinned_vis && slack == 1;

        let draw_sidebar_section =
            |back: &mut Buffer, y: u16, label: &str, color: ThemeColor| {
                let prefix = format!(" {label} ");
                let mut sx = put_str_end(
                    back,
                    inner_x,
                    y,
                    &prefix,
                    Style::default()
                        .fg(theme_color(color))
                        .bg(bar_bg)
                        .add_modifier(Modifier::BOLD),
                    inner_right,
                );
                let rem = inner_right.saturating_sub(sx).saturating_sub(1) as usize;
                if rem > 0 {
                    let rule = glyphs.h_rule.repeat(rem);
                    sx = put_str_end(
                        back,
                        sx,
                        y,
                        &rule,
                        Style::default()
                            .fg(theme_color(theme.border_inactive))
                            .bg(bar_bg),
                        inner_right,
                    );
                }
                let _ = sx;
            };

        if draw_group_headers && has_pinned_vis && ry < footer_top {
            let hdr = format!("{}PINNED", icon_prefix(glyphs.pin));
            draw_sidebar_section(&mut self.back, ry, &hdr, theme.info);
            ry = ry.saturating_add(1);
        }

        for (i, tab) in snap
            .tabs
            .iter()
            .enumerate()
            .skip(slice_start)
            .take(visible_count)
        {
            if ry >= footer_top {
                break;
            }
            if i > slice_start && !tab.pinned && snap.tabs[i - 1].pinned {
                if draw_group_headers {
                    draw_sidebar_section(&mut self.back, ry, "TABS", theme.fg_subtle);
                    ry = ry.saturating_add(1);
                } else if draw_pinned_break {
                    let rule_w = inner_w.saturating_sub(2) as usize;
                    if rule_w > 0 {
                        let sep_sym = if glyphs.tier == GlyphTier::Ascii { "-" } else { "━" };
                        let rule = format!(" {}", sep_sym.repeat(rule_w));
                        put_str(
                            &mut self.back,
                            inner_x,
                            ry,
                            &rule,
                            Style::default()
                                .fg(theme_color(theme.info))
                                .bg(bar_bg),
                            inner_right,
                        );
                    }
                    ry = ry.saturating_add(1);
                }
                if ry >= footer_top {
                    break;
                }
            }
            let is_dragged = tab_drag.is_some_and(|d| d.dragged_tab == tab.id);
            let is_drop_target =
                tab_drag.is_some_and(|d| d.target_index == Some(i) && d.dragged_tab != tab.id);
            let active_accent = tab.is_active && !is_dragged && !is_drop_target;
            let reverse_active = active_accent && theme.tab_active_bg == ThemeColor::Reset;
            let bg = if is_dragged || is_drop_target {
                theme.surface_alt
            } else if tab.is_active {
                theme.tab_active_bg
            } else if tab.pinned {
                theme.tab_pinned_bg
            } else {
                theme.bar_bg
            };
            let bgc = theme_color(bg);
            let mut row_bg_style = Style::default().bg(bgc);
            if reverse_active {
                row_bg_style = row_bg_style.add_modifier(Modifier::REVERSED);
            }
            fill_row(
                &mut self.back,
                inner_x,
                ry,
                inner_w,
                row_bg_style,
            );

            let mut spans = build_vertical_tab_spans(
                i,
                tab,
                max_title,
                prefix_active,
                is_dragged,
                is_drop_target,
                theme,
                glyphs,
            );
            for (_, st) in &mut spans {
                if is_dragged {
                    *st = st.add_modifier(Modifier::DIM | Modifier::ITALIC);
                }
                if reverse_active {
                    *st = st.add_modifier(Modifier::REVERSED);
                }
                if st.bg.is_none() {
                    *st = st.bg(bgc);
                }
            }
            put_spans(&mut self.back, inner_x, ry, &spans, inner_right);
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
                    Style::default()
                        .fg(theme_color(theme.fg_subtle))
                        .bg(bar_bg),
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
        let (_, content_rect) = config.layout_rects(self.back.area.width, self.back.area.height);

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
        let ascii = glyphs.tier == GlyphTier::Ascii;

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

                let sym = if ascii {
                    match (u, d, l, r) {
                        (true, true, false, false) => "|",
                        (false, false, true, true) => "-",
                        _ if (u || d) && (l || r) => "+",
                        _ if v => "|",
                        _ => "-",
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

                let xu = x as u16;
                let yu = y as u16;
                if !content_rect.contains(xu, yu) {
                    continue;
                }
                let is_active = focused_rect.is_some_and(|fr| {
                    xu >= fr.x.saturating_sub(1)
                        && xu <= fr.right()
                        && yu >= fr.y.saturating_sub(1)
                        && yu <= fr.bottom()
                });
                let color = if is_active {
                    theme_color(theme.border_active)
                } else {
                    theme_color(theme.border_inactive)
                };
                if let Some(cell) = self.back.cell_mut((xu, yu)) {
                    cell.set_skip(false);
                    cell.set_symbol(sym);
                    cell.set_style(Style::default().fg(color).bg(RColor::Reset));
                }
            }
        }

        // Directional 1-cell focus ticks pointing INTO the focused split on adjacent straight borders
        if snap.splits.len() > 1 {
            if let Some(fr) = focused_rect {
                let tick_style = Style::default()
                    .fg(theme_color(theme.accent))
                    .bg(RColor::Reset)
                    .add_modifier(Modifier::BOLD);
                let try_tick = |back: &mut Buffer, tx: u16, ty: u16, expected: &str, glyph: &str| {
                    if let Some(cell) = back.cell_mut((tx, ty)) {
                        if cell.symbol() == expected {
                            cell.set_symbol(glyph);
                            cell.set_style(tick_style);
                        }
                    }
                };
                let straight_v = if ascii { "|" } else { "│" };
                let straight_h = if ascii { "-" } else { "─" };
                let (_, content) = config.layout_rects(self.back.area.width, self.back.area.height);
                if fr.x > content.x && fr.height >= 3 {
                    let ty = fr.y.saturating_add((fr.height / 3).max(1));
                    try_tick(&mut self.back, fr.x - 1, ty, straight_v, glyphs.focus_r);
                }
                if fr.right() < content.right() && fr.height >= 3 {
                    let ty = fr.y.saturating_add((fr.height / 3).max(1));
                    try_tick(&mut self.back, fr.right(), ty, straight_v, glyphs.focus_l);
                }
                if fr.y > content.y && fr.width >= 4 {
                    let tx = fr.x.saturating_add(2);
                    try_tick(&mut self.back, tx, fr.y - 1, straight_h, glyphs.focus_d);
                }
                if fr.bottom() < content.bottom() && fr.width >= 4 {
                    let tx = fr.x.saturating_add(2);
                    try_tick(&mut self.back, tx, fr.bottom(), straight_h, glyphs.focus_u);
                }
            }
        }
    }

    fn draw_split_badges(
        &mut self,
        config: &Config,
        snap: &UiSnapshot,
        overlay: &OverlayState,
        theme: &Theme,
        glyphs: &Glyphs,
    ) {
        let (_, content) = config.layout_rects(self.back.area.width, self.back.area.height);

        for split in &snap.splits {
            let has_top_border = split.rect.y > content.y
                && self.back.cell((split.rect.x, split.rect.y - 1)).is_some_and(|c| {
                    matches!(
                        c.symbol(),
                        "─" | "┼" | "├" | "┤" | "┬" | "┴" | "-" | "+" | "▾" | "v"
                    )
                });

            let mut top_right_taken = 0u16;

            // Unfocused SSH split badge (border-embedded or top-right corner, never col 1 of prompt)
            if !split.focused {
                if let Some(ref ssh) = split.ssh {
                    let badge = format!(" {} {} ", glyphs.ssh, ssh.alias);
                    let bw = badge.width() as u16;
                    if split.rect.width >= bw + 4 {
                        let (fg_c, bg_c) = ssh_tint_for_alias(&ssh.alias, config, theme);
                        if has_top_border {
                            // Start at col + 4 so we never clobber a directional focus tick at +2
                            let bx = split.rect.x.saturating_add(4);
                            if bx.saturating_add(bw) <= split.rect.right() {
                                put_str(
                                    &mut self.back,
                                    bx,
                                    split.rect.y - 1,
                                    &badge,
                                    Style::default()
                                        .fg(theme_color(fg_c))
                                        .bg(RColor::Reset)
                                        .add_modifier(Modifier::BOLD),
                                    split.rect.right(),
                                );
                            }
                        } else {
                            let bx = split
                                .rect
                                .right()
                                .saturating_sub(bw.saturating_add(1))
                                .max(split.rect.x);
                            put_str(
                                &mut self.back,
                                bx,
                                split.rect.y,
                                &badge,
                                Style::default()
                                    .fg(theme_color(fg_c))
                                    .bg(theme_color(bg_c))
                                    .add_modifier(Modifier::BOLD),
                                split.rect.right(),
                            );
                            top_right_taken = bw.saturating_add(1);
                        }
                    }
                }
            }

            // Scrollback mode / offset badge
            if let Some(grid) = self.split_grids.get(&split.id) {
                if let OverlayState::Scrollback(sb) = overlay {
                    if sb.split_id == split.id && split.rect.width > 12 {
                        let (mode_lbl, is_visual) = scrollback_mode_label(sb);
                        let (fg_c, bg_c) = if is_visual {
                            (theme.info, theme.info_bg)
                        } else {
                            (theme.warning, theme.warning_bg)
                        };
                        let mut suffix = String::new();
                        if let Some(kind) = sb.pending_find {
                            let k = match kind {
                                CharFindKind::Forward => 'f',
                                CharFindKind::Backward => 'F',
                                CharFindKind::TillForward => 't',
                                CharFindKind::TillBackward => 'T',
                            };
                            suffix.push_str(&format!(" [{k}_]"));
                        } else if sb.pending_yank {
                            suffix.push_str(" [y]");
                        } else if !sb.count_buf.is_empty() {
                            suffix.push_str(&format!(" [{}]", sb.count_buf));
                        }
                        let badge = format!(
                            " {mode_lbl} {}/{}{} ",
                            grid.display_offset, grid.history_size, suffix
                        );
                        let bw = badge.width() as u16;
                        if has_top_border && split.rect.width >= bw + 4 {
                            let bx = split
                                .rect
                                .right()
                                .saturating_sub(bw.saturating_add(1))
                                .max(split.rect.x);
                            put_str(
                                &mut self.back,
                                bx,
                                split.rect.y - 1,
                                &badge,
                                Style::default()
                                    .fg(theme_color(fg_c))
                                    .bg(RColor::Reset)
                                    .add_modifier(Modifier::BOLD),
                                split.rect.right(),
                            );
                        } else if !sb.search_input_active {
                            let right_edge = split.rect.right().saturating_sub(top_right_taken);
                            if right_edge > split.rect.x + bw {
                                let bx = right_edge.saturating_sub(bw).max(split.rect.x);
                                put_str(
                                    &mut self.back,
                                    bx,
                                    split.rect.y,
                                    &badge,
                                    Style::default()
                                        .fg(theme_color(fg_c))
                                        .bg(theme_color(bg_c))
                                        .add_modifier(Modifier::BOLD),
                                    right_edge,
                                );
                            }
                        }
                        continue;
                    }
                }
                if grid.display_offset > 0 && split.rect.width > 12 {
                    let badge = format!(" {}{} ", icon_prefix(glyphs.scroll_up), grid.display_offset);
                    let bw = badge.width() as u16;
                    if has_top_border && split.rect.width >= bw + 4 {
                        let bx = split
                            .rect
                            .right()
                            .saturating_sub(bw.saturating_add(1))
                            .max(split.rect.x);
                        put_str(
                            &mut self.back,
                            bx,
                            split.rect.y - 1,
                            &badge,
                            Style::default()
                                .fg(theme_color(theme.warning))
                                .bg(RColor::Reset)
                                .add_modifier(Modifier::BOLD),
                            split.rect.right(),
                        );
                    } else {
                        let right_edge = split.rect.right().saturating_sub(top_right_taken);
                        if right_edge > split.rect.x + bw {
                            let bx = right_edge.saturating_sub(bw).max(split.rect.x);
                            put_str(
                                &mut self.back,
                                bx,
                                split.rect.y,
                                &badge,
                                Style::default()
                                    .fg(theme_color(theme.warning))
                                    .bg(theme_color(theme.warning_bg))
                                    .add_modifier(Modifier::BOLD),
                                right_edge,
                            );
                        }
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_overlay(
        &mut self,
        area: RatatuiRect,
        config: &Config,
        theme: &Theme,
        glyphs: &Glyphs,
        snap: &UiSnapshot,
        overlay: &OverlayState,
        hits: &mut HitRegions,
    ) -> Option<(u16, u16, CursorShape)> {
        match overlay {
            OverlayState::None => None,
            OverlayState::RecentTabSwitcher {
                selected,
                hold_cycling,
            } => {
                let tabs = recent_tab_list(snap);
                let sel = (*selected).min(tabs.len().saturating_sub(1));
                let modal = modal_rect(
                    area,
                    (area.width * 7 / 10).clamp(56, 100),
                    (area.height * 3 / 5).clamp(10, 22),
                    true,
                );
                let badge = (!tabs.is_empty()).then(|| format!("{}/{}", sel + 1, tabs.len()));
                let hints = if *hold_cycling {
                    [
                        ("p/tab", "next"),
                        ("⇧", "prev"),
                        ("release", "switch"),
                    ]
                } else {
                    [
                        (glyphs.up_down, "navigate"),
                        (glyphs.enter, "switch"),
                        ("esc", "close"),
                    ]
                };
                let layout = draw_modal(
                    &mut self.back,
                    area,
                    modal,
                    theme,
                    glyphs,
                    &ModalSpec {
                        title: if *hold_cycling {
                            "Recent Tabs (release modifier to switch)"
                        } else {
                            "Recent Tabs"
                        },
                        icon: glyphs.workspace,
                        badge,
                        danger: false,
                        input: None,
                        hints: &hints,
                    },
                );
                let body = layout.body;
                if tabs.is_empty() {
                    draw_empty_modal_msg(&mut self.back, body, "No open tabs", theme);
                } else if body.height > 0 && body.width > 0 {
                    let show_preview = body.width >= 68 && body.height >= 7;
                    let (list_rect, preview_rect) = if show_preview {
                        let lw = (body.width * 56 / 100).max(28);
                        (
                            RatatuiRect::new(body.x, body.y, lw, body.height),
                            Some(RatatuiRect::new(
                                body.x.saturating_add(lw + 1),
                                body.y,
                                body.width.saturating_sub(lw + 1),
                                body.height,
                            )),
                        )
                    } else {
                        (body, None)
                    };

                    let vis = list_rect.height as usize;
                    let (start, end) = window_slice(tabs.len(), sel, vis);
                    for (row_idx, (i, tab)) in tabs
                        .iter()
                        .enumerate()
                        .skip(start)
                        .take(end - start)
                        .enumerate()
                    {
                        let row_rect = RatatuiRect::new(
                            list_rect.x,
                            list_rect.y.saturating_add(row_idx as u16),
                            list_rect.width,
                            1,
                        );
                        let is_sel = i == sel;
                        let is_cur = tab.id == snap.active_tab;
                        let idx_label = if i < 9 {
                            format!("{} ", i + 1)
                        } else {
                            "  ".to_string()
                        };
                        let dot = if is_cur { glyphs.dot_on } else { glyphs.dot_off };
                        let dot_color = if is_cur { theme.info } else { theme.fg_muted };
                        let base_fg = if is_sel {
                            theme.selection_fg
                        } else {
                            theme.fg
                        };
                        let left = vec![
                            (idx_label, Style::default().fg(theme_color(theme.fg_muted))),
                            (dot.to_string(), Style::default().fg(theme_color(dot_color))),
                            ("  ".to_string(), Style::default()),
                            (tab.title.clone(), Style::default().fg(theme_color(base_fg))),
                        ];
                        let right = if show_preview {
                            Vec::new()
                        } else {
                            let prefix = if is_cur {
                                "current · "
                            } else if tab.pinned {
                                "pinned · "
                            } else {
                                ""
                            };
                            vec![(
                                format!("{prefix}{} split(s)", tab.split_count),
                                Style::default().fg(theme_color(theme.fg_muted)),
                            )]
                        };
                        draw_list_row(
                            &mut self.back,
                            row_rect,
                            theme,
                            glyphs,
                            is_sel,
                            &left,
                            &right,
                        );
                    }

                    let sb_x = if show_preview {
                        list_rect.right()
                    } else {
                        modal.right().saturating_sub(1)
                    };
                    draw_scrollbar(
                        &mut self.back,
                        sb_x,
                        list_rect,
                        tabs.len(),
                        start,
                        vis,
                        theme,
                        glyphs,
                    );

                    if let (Some(prect), Some(sel_tab)) = (preview_rect, tabs.get(sel)) {
                        let sub = if sel_tab.pinned {
                            format!("pinned · {} split(s)", sel_tab.split_count)
                        } else {
                            format!("{} split(s)", sel_tab.split_count)
                        };
                        let (badge_txt, bfg, bbg) = if sel_tab.id == snap.active_tab {
                            (
                                format!("{} Current", glyphs.dot_on),
                                theme.info,
                                theme.info_bg,
                            )
                        } else {
                            (
                                format!("{} Recent", glyphs.dot_off),
                                theme.fg_muted,
                                theme.surface_alt,
                            )
                        };
                        draw_preview_card(
                            &mut self.back,
                            prect,
                            &sel_tab.title,
                            &sub,
                            Some((&badge_txt, bfg, bbg)),
                            sel_tab.preview.as_ref(),
                            config,
                            theme,
                            glyphs,
                        );
                    }
                }
                None
            }
            OverlayState::SshPicker { query, selected } => {
                let hosts = filter_ssh_hosts(snap, query.as_str());
                let sel = (*selected).min(hosts.len().saturating_sub(1));
                let modal = modal_rect(
                    area,
                    (area.width * 3 / 5).clamp(52, 88),
                    (area.height * 3 / 5).clamp(10, 24),
                    true,
                );
                let badge = (!hosts.is_empty()).then(|| format!("{}/{}", sel + 1, hosts.len()));
                let hints = [
                    (glyphs.up_down, "navigate"),
                    (glyphs.enter, "connect"),
                    ("esc", "close"),
                ];
                let layout = draw_modal(
                    &mut self.back,
                    area,
                    modal,
                    theme,
                    glyphs,
                    &ModalSpec {
                        title: "Pick SSH Host",
                        icon: glyphs.ssh,
                        badge,
                        danger: false,
                        input: Some((query, "Filter SSH config hosts…")),
                        hints: &hints,
                    },
                );
                let body = layout.body;
                if hosts.is_empty() {
                    let msg = if snap.ssh_hosts.is_empty() {
                        "No SSH hosts in ~/.ssh/config"
                    } else {
                        "No matching SSH hosts"
                    };
                    draw_empty_modal_msg(&mut self.back, body, msg, theme);
                } else if body.height > 0 && body.width > 0 {
                    let vis = body.height as usize;
                    let (start, end) = window_slice(hosts.len(), sel, vis);
                    for (row_idx, (i, host)) in hosts
                        .iter()
                        .enumerate()
                        .skip(start)
                        .take(end - start)
                        .enumerate()
                    {
                        let is_sel = i == sel;
                        let color = ssh_color_for_alias(host, config, theme);
                        let base_fg = if is_sel {
                            theme.selection_fg
                        } else {
                            theme.fg
                        };
                        let base_st = Style::default().fg(theme_color(base_fg));
                        let match_st = Style::default()
                            .fg(theme_color(theme.accent))
                            .add_modifier(Modifier::BOLD);
                        let indices = fuzzy_match_indices(host, query.as_str());
                        let mut left = vec![
                            (glyphs.ssh.to_string(), Style::default().fg(theme_color(color))),
                            ("  ".to_string(), Style::default()),
                        ];
                        left.extend(highlight_spans(host, &indices, base_st, match_st));
                        let right = vec![(
                            format!("ssh {host}"),
                            Style::default().fg(theme_color(theme.fg_subtle)),
                        )];
                        let row_rect = RatatuiRect::new(
                            body.x,
                            body.y.saturating_add(row_idx as u16),
                            body.width,
                            1,
                        );
                        draw_list_row(&mut self.back, row_rect, theme, glyphs, is_sel, &left, &right);
                    }
                    draw_scrollbar(
                        &mut self.back,
                        modal.right().saturating_sub(1),
                        body,
                        hosts.len(),
                        start,
                        vis,
                        theme,
                        glyphs,
                    );
                }
                layout.cursor.map(|(cx, cy)| (cx, cy, CursorShape::Beam))
            }
            OverlayState::FavoriteManager { query, selected } => {
                let favs = filter_favorites(snap, query.as_str());
                let sel = (*selected).min(favs.len().saturating_sub(1));
                let modal = modal_rect(
                    area,
                    (area.width * 7 / 10).clamp(58, 104),
                    (area.height * 3 / 5).clamp(11, 24),
                    true,
                );
                let badge = Some(snap.favorites.len().to_string());
                let hints = [
                    (glyphs.enter, "spawn"),
                    ("^N", "save"),
                    ("^R", "rename"),
                    ("del/^D", "delete"),
                    ("esc", "close"),
                ];
                let layout = draw_modal(
                    &mut self.back,
                    area,
                    modal,
                    theme,
                    glyphs,
                    &ModalSpec {
                        title: "Favorites",
                        icon: glyphs.star,
                        badge,
                        danger: false,
                        input: Some((query, "Filter favorites…")),
                        hints: &hints,
                    },
                );
                let body = layout.body;
                if favs.is_empty() {
                    draw_empty_modal_msg(
                        &mut self.back,
                        body,
                        "No saved favorites (press ^N to save tab)",
                        theme,
                    );
                } else if body.height > 0 && body.width > 0 {
                    let show_preview = body.width >= 68 && body.height >= 7;
                    let (list_rect, preview_rect) = if show_preview {
                        let lw = (body.width * 56 / 100).max(26);
                        (
                            RatatuiRect::new(body.x, body.y, lw, body.height),
                            Some(RatatuiRect::new(
                                body.x.saturating_add(lw + 1),
                                body.y,
                                body.width.saturating_sub(lw + 1),
                                body.height,
                            )),
                        )
                    } else {
                        (body, None)
                    };
                    let vis = list_rect.height as usize;
                    let (start, end) = window_slice(favs.len(), sel, vis);
                    for (row_idx, (i, fav)) in favs
                        .iter()
                        .enumerate()
                        .skip(start)
                        .take(end - start)
                        .enumerate()
                    {
                        let is_sel = i == sel;
                        let base_fg = if is_sel {
                            theme.selection_fg
                        } else {
                            theme.fg
                        };
                        let base_st = Style::default().fg(theme_color(base_fg));
                        let match_st = Style::default()
                            .fg(theme_color(theme.accent))
                            .add_modifier(Modifier::BOLD);
                        let indices = fuzzy_match_indices(&fav.name, query.as_str());
                        let mut left = vec![
                            (
                                glyphs.star.to_string(),
                                Style::default().fg(theme_color(theme.warning)),
                            ),
                            ("  ".to_string(), Style::default()),
                        ];
                        left.extend(highlight_spans(&fav.name, &indices, base_st, match_st));
                        let right = if show_preview {
                            Vec::new()
                        } else {
                            vec![(
                                format!("{} split(s)", fav.split_count),
                                Style::default().fg(theme_color(theme.fg_muted)),
                            )]
                        };
                        let row_rect = RatatuiRect::new(
                            list_rect.x,
                            list_rect.y.saturating_add(row_idx as u16),
                            list_rect.width,
                            1,
                        );
                        draw_list_row(
                            &mut self.back,
                            row_rect,
                            theme,
                            glyphs,
                            is_sel,
                            &left,
                            &right,
                        );
                    }
                    draw_scrollbar(
                        &mut self.back,
                        if show_preview {
                            list_rect.right()
                        } else {
                            modal.right().saturating_sub(1)
                        },
                        list_rect,
                        favs.len(),
                        start,
                        vis,
                        theme,
                        glyphs,
                    );
                    if let (Some(prect), Some(fav)) = (preview_rect, favs.get(sel)) {
                        draw_preview_card(
                            &mut self.back,
                            prect,
                            &fav.name,
                            &format!("{} split(s)", fav.split_count),
                            Some((
                                &format!("{} Blueprint", glyphs.star),
                                theme.warning,
                                theme.warning_bg,
                            )),
                            fav.preview.as_ref(),
                            config,
                            theme,
                            glyphs,
                        );
                    }
                }
                layout.cursor.map(|(cx, cy)| (cx, cy, CursorShape::Beam))
            }
            OverlayState::Settings { selected } => {
                let sel = (*selected).min(SETTINGS_ROW_COUNT.saturating_sub(1));
                let modal = modal_rect(
                    area,
                    (area.width * 3 / 5).clamp(58, 86),
                    23,
                    false,
                );
                let hints = [
                    (glyphs.up_down, "select"),
                    (glyphs.enter, "change/open"),
                    ("o", "config file"),
                    ("esc", "close"),
                ];
                let layout = draw_modal(
                    &mut self.back,
                    area,
                    modal,
                    theme,
                    glyphs,
                    &ModalSpec {
                        title: "Settings",
                        icon: glyphs.prompt,
                        badge: None,
                        danger: false,
                        input: None,
                        hints: &hints,
                    },
                );
                let body = layout.body;
                let nerd_label = match config.nerd_fonts {
                    NerdFontsMode::Auto => "auto",
                    NerdFontsMode::True => "true",
                    NerdFontsMode::False => "false",
                };
                let bar_label = match config.tab_bar_position {
                    TabBarPosition::Bottom => "bottom",
                    TabBarPosition::Top => "top",
                    TabBarPosition::Left => "left",
                    TabBarPosition::Right => "right",
                };
                let side_pad_label = if config.padding.left == config.padding.right {
                    match config.padding.left {
                        0 => "off".to_string(),
                        1 => "1 col".to_string(),
                        n => format!("{n} cols"),
                    }
                } else {
                    format!("{}/{} cols", config.padding.left, config.padding.right)
                };
                let bottom_pad_label = match config.padding.bottom {
                    0 => "off".to_string(),
                    1 => "1 row".to_string(),
                    n => format!("{n} rows"),
                };
                let cfg_path_str = ccore::paths::config_path().display().to_string();

                enum SettingControl {
                    ThemeCycle(String),
                    Cycle(String),
                    Toggle(bool, Option<String>),
                    Action(String),
                }
                struct SettingRow {
                    idx: usize,
                    label: &'static str,
                    control: SettingControl,
                }
                enum SettingsLine {
                    Header(&'static str),
                    Row(SettingRow),
                }

                let lines = [
                    SettingsLine::Header("APPEARANCE"),
                    SettingsLine::Row(SettingRow {
                        idx: 0,
                        label: "Theme",
                        control: SettingControl::ThemeCycle(config.theme.clone()),
                    }),
                    SettingsLine::Row(SettingRow {
                        idx: 1,
                        label: "Tab Bar Position",
                        control: SettingControl::Cycle(bar_label.to_string()),
                    }),
                    SettingsLine::Row(SettingRow {
                        idx: 2,
                        label: "Sidebar Width",
                        control: SettingControl::Cycle(format!("{} cols", config.tab_bar_width)),
                    }),
                    SettingsLine::Row(SettingRow {
                        idx: 3,
                        label: "Side Padding (L/R)",
                        control: SettingControl::Cycle(side_pad_label),
                    }),
                    SettingsLine::Row(SettingRow {
                        idx: 4,
                        label: "Bottom Padding",
                        control: SettingControl::Cycle(bottom_pad_label),
                    }),
                    SettingsLine::Row(SettingRow {
                        idx: 5,
                        label: "Nerd Fonts",
                        control: SettingControl::Cycle(nerd_label.to_string()),
                    }),
                    SettingsLine::Row(SettingRow {
                        idx: 6,
                        label: "Dim Inactive Splits",
                        control: SettingControl::Toggle(config.dim_inactive_splits, None),
                    }),
                    SettingsLine::Header("BEHAVIOR"),
                    SettingsLine::Row(SettingRow {
                        idx: 7,
                        label: "Auto-Archive Tabs",
                        control: SettingControl::Toggle(
                            config.archive.enabled,
                            config
                                .archive
                                .enabled
                                .then(|| config.archive.idle_timeout.clone()),
                        ),
                    }),
                    SettingsLine::Row(SettingRow {
                        idx: 8,
                        label: "Restore Tabs on Reboot",
                        control: SettingControl::Toggle(config.persistence.restore_on_reboot, None),
                    }),
                    SettingsLine::Row(SettingRow {
                        idx: 9,
                        label: "SSH Context Indicator",
                        control: SettingControl::Toggle(config.ssh.enabled, None),
                    }),
                    SettingsLine::Row(SettingRow {
                        idx: 10,
                        label: "Vim Navigator (Ctrl+h/j/k/l)",
                        control: SettingControl::Toggle(config.vim_navigator, None),
                    }),
                    SettingsLine::Row(SettingRow {
                        idx: 11,
                        label: "Sync Terminal Title",
                        control: SettingControl::Toggle(config.set_titles, None),
                    }),
                    SettingsLine::Row(SettingRow {
                        idx: 12,
                        label: "Use Pane Title (OSC 0/2)",
                        control: SettingControl::Toggle(config.use_pane_title, None),
                    }),
                    SettingsLine::Row(SettingRow {
                        idx: 13,
                        label: "Confirm Multiline Paste",
                        control: SettingControl::Toggle(config.confirm_paste_newlines, None),
                    }),
                    SettingsLine::Row(SettingRow {
                        idx: 14,
                        label: "Focus Follows Mouse (Hover)",
                        control: SettingControl::Toggle(config.focus_follows_mouse, None),
                    }),
                    SettingsLine::Header("CONFIGURATION"),
                    SettingsLine::Row(SettingRow {
                        idx: 15,
                        label: "Open config.toml",
                        control: SettingControl::Action(cfg_path_str),
                    }),
                ];

                hits.settings_row_rects = vec![Rect::new(0, 0, 0, 0); SETTINGS_ROW_COUNT];

                if body.height > 0 && body.width > 0 {
                    // Compact mode on very short terminals: skip section headers so all 9 rows remain accessible
                    let compact = (body.height as usize) < lines.len();
                    let render_items: Vec<&SettingsLine> = lines
                        .iter()
                        .filter(|l| !compact || matches!(l, SettingsLine::Row(_)))
                        .collect();
                    let sel_line_pos = render_items
                        .iter()
                        .position(|l| matches!(l, SettingsLine::Row(r) if r.idx == sel))
                        .unwrap_or(0);
                    let vis = body.height as usize;
                    let (start, end) = window_slice(render_items.len(), sel_line_pos, vis);

                    for (row_idx, item) in render_items
                        .iter()
                        .skip(start)
                        .take(end - start)
                        .enumerate()
                    {
                        let ry = body.y.saturating_add(row_idx as u16);
                        let row_rect = RatatuiRect::new(body.x, ry, body.width, 1);
                        match item {
                            SettingsLine::Header(title) => {
                                draw_section_header(&mut self.back, row_rect, title, theme, glyphs);
                            }
                            SettingsLine::Row(row) => {
                                let core_rect = Rect::new(body.x, ry, body.width, 1);
                                hits.settings_row_rects[row.idx] = core_rect;
                                let is_sel = row.idx == sel;
                                let label_fg = if is_sel {
                                    theme.selection_fg
                                } else {
                                    theme.fg
                                };
                                let (left, right) = match &row.control {
                                    SettingControl::ThemeCycle(val) => {
                                        let mut r_spans = Vec::new();
                                        for sw in theme.swatches() {
                                            r_spans.push((
                                                format!("{} ", glyphs.swatch),
                                                Style::default().fg(theme_color(sw)),
                                            ));
                                        }
                                        let val_st = if is_sel {
                                            Style::default()
                                                .fg(theme_color(theme.accent))
                                                .add_modifier(Modifier::BOLD)
                                        } else {
                                            Style::default().fg(theme_color(theme.fg_muted))
                                        };
                                        r_spans.push((
                                            format!("{} {} {}", glyphs.chev_l, val, glyphs.chev_r),
                                            val_st,
                                        ));
                                        (
                                            vec![(
                                                row.label.to_string(),
                                                Style::default().fg(theme_color(label_fg)),
                                            )],
                                            r_spans,
                                        )
                                    }
                                    SettingControl::Cycle(val) => {
                                        let val_st = if is_sel {
                                            Style::default()
                                                .fg(theme_color(theme.accent))
                                                .add_modifier(Modifier::BOLD)
                                        } else {
                                            Style::default().fg(theme_color(theme.fg_muted))
                                        };
                                        (
                                            vec![(
                                                row.label.to_string(),
                                                Style::default().fg(theme_color(label_fg)),
                                            )],
                                            vec![(
                                                format!("{} {} {}", glyphs.chev_l, val, glyphs.chev_r),
                                                val_st,
                                            )],
                                        )
                                    }
                                    SettingControl::Toggle(on, extra) => {
                                        let (dot, fg, txt) = if *on {
                                            let t = match extra {
                                                Some(ex) => format!("On {} {ex}", glyphs.bullet),
                                                None => "On".to_string(),
                                            };
                                            (glyphs.dot_on, theme.success, t)
                                        } else {
                                            (glyphs.dot_off, theme.fg_subtle, "Off".to_string())
                                        };
                                        (
                                            vec![(
                                                row.label.to_string(),
                                                Style::default().fg(theme_color(label_fg)),
                                            )],
                                            vec![
                                                (
                                                    format!("{dot} "),
                                                    Style::default().fg(theme_color(fg)),
                                                ),
                                                (txt, Style::default().fg(theme_color(fg))),
                                            ],
                                        )
                                    }
                                    SettingControl::Action(path) => {
                                        hits.settings_config_btn_rect = Some(core_rect);
                                        (
                                            vec![(
                                                format!("{} {}", glyphs.arrow_ne, row.label),
                                                Style::default()
                                                    .fg(theme_color(theme.accent))
                                                    .add_modifier(Modifier::BOLD),
                                            )],
                                            vec![(
                                                truncate_width(
                                                    path,
                                                    body.width.saturating_sub(24) as usize,
                                                ),
                                                Style::default().fg(theme_color(theme.fg_subtle)),
                                            )],
                                        )
                                    }
                                };
                                draw_list_row(
                                    &mut self.back,
                                    row_rect,
                                    theme,
                                    glyphs,
                                    is_sel,
                                    &left,
                                    &right,
                                );
                            }
                        }
                    }
                }
                None
            }
            OverlayState::CommandPalette { query, selected } => {
                let entries = filter_palette_entries(query.as_str());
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
                        danger: false,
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
                        let is_sel = i == sel;
                        let base_fg = if is_sel {
                            theme.selection_fg
                        } else {
                            theme.fg
                        };
                        let base_st = Style::default().fg(theme_color(base_fg));
                        let match_st = Style::default()
                            .fg(theme_color(theme.accent))
                            .add_modifier(Modifier::BOLD);
                        let indices = fuzzy_match_indices(entry.name, query.as_str());
                        let mut left = highlight_spans(entry.name, &indices, base_st, match_st);
                        if !entry.description.is_empty() {
                            let desc_base = Style::default().fg(theme_color(theme.fg_subtle));
                            let desc_indices = fuzzy_match_indices(entry.description, query.as_str());
                            left.push(("  (".to_string(), desc_base));
                            left.extend(highlight_spans(
                                entry.description,
                                &desc_indices,
                                desc_base,
                                match_st,
                            ));
                            left.push((")".to_string(), desc_base));
                        }
                        let right = if entry.shortcut.is_empty() {
                            Vec::new()
                        } else {
                            let fg = if is_sel {
                                theme.fg
                            } else {
                                theme.fg_muted
                            };
                            vec![(
                                format!(" {} ", entry.shortcut),
                                Style::default()
                                    .fg(theme_color(fg))
                                    .bg(theme_color(theme.surface_alt)),
                            )]
                        };
                        let row_rect = RatatuiRect::new(
                            body.x,
                            body.y.saturating_add(row_idx as u16),
                            body.width,
                            1,
                        );
                        draw_list_row(
                            &mut self.back,
                            row_rect,
                            theme,
                            glyphs,
                            is_sel,
                            &left,
                            &right,
                        );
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
                let items = filter_archived_tabs(snap, query.as_str());
                let sel = (*selected).min(items.len().saturating_sub(1));
                let modal = modal_rect(
                    area,
                    (area.width * 7 / 10).clamp(60, 108),
                    (area.height * 3 / 5).clamp(11, 26),
                    true,
                );
                let badge = Some(format!("{} tabs", snap.archive_count));
                let hints = [
                    (glyphs.enter, "restore"),
                    ("del/^D", "delete"),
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
                        danger: false,
                        input: Some((query, "Filter archived tabs…")),
                        hints: &hints,
                    },
                );
                let body = layout.body;
                if items.is_empty() {
                    draw_empty_modal_msg(&mut self.back, body, "No archived tabs", theme);
                } else if body.height > 0 && body.width > 0 {
                    let show_preview = body.width >= 68 && body.height >= 7;
                    let (list_rect, preview_rect) = if show_preview {
                        let lw = (body.width * 56 / 100).max(28);
                        (
                            RatatuiRect::new(body.x, body.y, lw, body.height),
                            Some(RatatuiRect::new(
                                body.x.saturating_add(lw + 1),
                                body.y,
                                body.width.saturating_sub(lw + 1),
                                body.height,
                            )),
                        )
                    } else {
                        (body, None)
                    };

                    let vis = list_rect.height as usize;
                    let (start, end) = window_slice(items.len(), sel, vis);
                    for (row_idx, (i, (arch, status))) in items
                        .iter()
                        .enumerate()
                        .skip(start)
                        .take(end - start)
                        .enumerate()
                    {
                        let is_sel = i == sel;
                        let (dot_sym, dot_col) = if arch.warm {
                            (glyphs.dot_on, theme.success)
                        } else {
                            (glyphs.dot_off, theme.fg_subtle)
                        };
                        let base_fg = if is_sel {
                            theme.selection_fg
                        } else {
                            theme.fg
                        };
                        let base_st = Style::default().fg(theme_color(base_fg));
                        let match_st = Style::default()
                            .fg(theme_color(theme.accent))
                            .add_modifier(Modifier::BOLD);
                        let indices = fuzzy_match_indices(&arch.title, query.as_str());
                        let mut left = vec![
                            (dot_sym.to_string(), Style::default().fg(theme_color(dot_col))),
                            ("  ".to_string(), Style::default()),
                        ];
                        left.extend(highlight_spans(&arch.title, &indices, base_st, match_st));
                        left.push((
                            format!("  {}", arch.window_name),
                            Style::default().fg(theme_color(theme.fg_subtle)),
                        ));
                        let clean_status = status.trim_start_matches(['●', '○']).trim();
                        let right = if show_preview {
                            Vec::new()
                        } else {
                            vec![(
                                clean_status.to_string(),
                                Style::default().fg(theme_color(theme.fg_muted)),
                            )]
                        };
                        let row_rect = RatatuiRect::new(
                            list_rect.x,
                            list_rect.y.saturating_add(row_idx as u16),
                            list_rect.width,
                            1,
                        );
                        draw_list_row(
                            &mut self.back,
                            row_rect,
                            theme,
                            glyphs,
                            is_sel,
                            &left,
                            &right,
                        );
                    }
                    draw_scrollbar(
                        &mut self.back,
                        if show_preview {
                            list_rect.right()
                        } else {
                            modal.right().saturating_sub(1)
                        },
                        list_rect,
                        items.len(),
                        start,
                        vis,
                        theme,
                        glyphs,
                    );
                    if let (Some(prect), Some((arch, status))) = (preview_rect, items.get(sel)) {
                        let (badge_txt, bfg, bbg) = if arch.warm {
                            (format!("{} Warm", glyphs.dot_on), theme.success, theme.success_bg)
                        } else {
                            (format!("{} Cold", glyphs.dot_off), theme.fg_muted, theme.surface_alt)
                        };
                        let clean_status = status.trim_start_matches(['●', '○']).trim();
                        let sub = format!("{} · {}", arch.window_name, clean_status);
                        draw_preview_card(
                            &mut self.back,
                            prect,
                            &arch.title,
                            &sub,
                            Some((&badge_txt, bfg, bbg)),
                            arch.preview.as_ref(),
                            config,
                            theme,
                            glyphs,
                        );
                    }
                }
                layout.cursor.map(|(cx, cy)| (cx, cy, CursorShape::Beam))
            }
            OverlayState::VisibleScreenSearch {
                query,
                mode,
                results,
                selected,
                error,
                ..
            } => {
                let total = visible_search_total_matches(results);
                draw_tab_screen_search_bar(
                    &mut self.back,
                    area,
                    config,
                    theme,
                    glyphs,
                    hits,
                    *mode,
                    error.as_deref(),
                    query,
                    total,
                    *selected,
                )
            }
            OverlayState::Scrollback(sb) => {
                if sb.search_input_active {
                    let prefix_sym = if sb.search_dir == Some(ScrollbackSearchDir::Backward) {
                        "?"
                    } else {
                        "/"
                    };
                    draw_floating_search_pill(
                        &mut self.back,
                        area,
                        config,
                        theme,
                        glyphs,
                        snap,
                        hits,
                        &sb.split_id,
                        prefix_sym,
                        None,
                        sb.search_mode,
                        sb.search_error.as_deref(),
                        &sb.search_query,
                        sb.search_matches.len(),
                        sb.search_selected.unwrap_or(0),
                        true,
                    )
                } else {
                    None
                }
            }
            OverlayState::WindowSwitcher { query, selected } => {
                let entries = filter_window_switcher(snap, query.as_str());
                let sel = (*selected).min(entries.len().saturating_sub(1));
                let modal = modal_rect(
                    area,
                    (area.width * 7 / 10).clamp(58, 108),
                    (area.height * 3 / 5).clamp(11, 26),
                    true,
                );
                let total_tabs: usize = snap.windows.iter().map(|w| w.tab_count).sum();
                let badge = Some(format!("{}w · {}t", snap.windows.len(), total_tabs));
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
                        title: "Windows & Tabs",
                        icon: glyphs.workspace,
                        badge,
                        danger: false,
                        input: Some((query, "Filter windows or tabs, or type to create…")),
                        hints: &hints,
                    },
                );
                let body = layout.body;
                if entries.is_empty() {
                    if !query.is_empty() && body.height > 0 && body.width > 0 {
                        let left = vec![(
                            format!("+ Create window “{}”", query.as_str()),
                            Style::default().fg(theme_color(theme.accent)),
                        )];
                        let row_rect = RatatuiRect::new(body.x, body.y, body.width, 1);
                        draw_list_row(&mut self.back, row_rect, theme, glyphs, true, &left, &[]);
                    } else {
                        draw_empty_modal_msg(&mut self.back, body, "No matches", theme);
                    }
                } else if body.height > 0 && body.width > 0 {
                    let show_preview = body.width >= 68 && body.height >= 7;
                    let (list_rect, preview_rect) = if show_preview {
                        let lw = (body.width * 56 / 100).max(28);
                        (
                            RatatuiRect::new(body.x, body.y, lw, body.height),
                            Some(RatatuiRect::new(
                                body.x.saturating_add(lw + 1),
                                body.y,
                                body.width.saturating_sub(lw + 1),
                                body.height,
                            )),
                        )
                    } else {
                        (body, None)
                    };

                    let vis = list_rect.height as usize;
                    let (start, end) = window_slice(entries.len(), sel, vis);
                    let empty_query = query.as_str().trim().is_empty();
                    for (row_idx, (i, entry)) in entries
                        .iter()
                        .enumerate()
                        .skip(start)
                        .take(end - start)
                        .enumerate()
                    {
                        let is_sel = i == sel;
                        let base_fg = if is_sel {
                            theme.selection_fg
                        } else {
                            theme.fg
                        };
                        let base_st = Style::default().fg(theme_color(base_fg));
                        let match_st = Style::default()
                            .fg(theme_color(theme.accent))
                            .add_modifier(Modifier::BOLD);

                        let (left, right) = match entry {
                            WindowSwitcherEntry::Window(w) => {
                                let (dot_sym, dot_col) = if w.is_current {
                                    (glyphs.dot_on, theme.accent)
                                } else {
                                    (glyphs.dot_off, theme.fg_subtle)
                                };
                                let win_st = base_st.add_modifier(Modifier::BOLD);
                                let indices = fuzzy_match_indices(&w.name, query.as_str());
                                let mut left = vec![
                                    (
                                        dot_sym.to_string(),
                                        Style::default().fg(theme_color(dot_col)),
                                    ),
                                    ("  ".to_string(), Style::default()),
                                ];
                                left.extend(highlight_spans(&w.name, &indices, win_st, match_st));
                                let tab_word = if w.tab_count == 1 { "tab" } else { "tabs" };
                                let right = vec![(
                                    format!("{} {tab_word}", w.tab_count),
                                    Style::default().fg(theme_color(theme.fg_muted)),
                                )];
                                (left, right)
                            }
                            WindowSwitcherEntry::Tab {
                                window,
                                tab,
                                tab_index,
                                is_last_in_window,
                            } => {
                                let is_cur = window.is_current && tab.is_active;
                                let (dot_sym, dot_col) = if is_cur {
                                    (glyphs.dot_on, theme.info)
                                } else {
                                    (glyphs.dot_off, theme.fg_subtle)
                                };
                                let indices = fuzzy_match_indices(&tab.title, query.as_str());
                                let mut left = Vec::new();
                                if empty_query {
                                    let branch = if *is_last_in_window {
                                        "  └─ "
                                    } else {
                                        "  ├─ "
                                    };
                                    left.push((
                                        branch.to_string(),
                                        Style::default().fg(theme_color(theme.fg_subtle)),
                                    ));
                                    left.push((
                                        dot_sym.to_string(),
                                        Style::default().fg(theme_color(dot_col)),
                                    ));
                                    left.push((
                                        format!(" {tab_index} "),
                                        Style::default().fg(theme_color(theme.fg_muted)),
                                    ));
                                } else {
                                    left.push((
                                        dot_sym.to_string(),
                                        Style::default().fg(theme_color(dot_col)),
                                    ));
                                    left.push(("  ".to_string(), Style::default()));
                                }
                                if tab.pinned {
                                    left.push((
                                        format!("{} ", glyphs.pin),
                                        Style::default().fg(theme_color(theme.accent)),
                                    ));
                                }
                                left.extend(highlight_spans(
                                    &tab.title,
                                    &indices,
                                    base_st,
                                    match_st,
                                ));
                                let right = if empty_query {
                                    if show_preview {
                                        Vec::new()
                                    } else {
                                        vec![(
                                            format!("{} split(s)", tab.split_count),
                                            Style::default().fg(theme_color(theme.fg_muted)),
                                        )]
                                    }
                                } else if show_preview {
                                    vec![(
                                        window.name.clone(),
                                        Style::default().fg(theme_color(theme.fg_muted)),
                                    )]
                                } else {
                                    vec![(
                                        format!("{} · {}s", window.name, tab.split_count),
                                        Style::default().fg(theme_color(theme.fg_muted)),
                                    )]
                                };
                                (left, right)
                            }
                        };

                        let row_rect = RatatuiRect::new(
                            list_rect.x,
                            list_rect.y.saturating_add(row_idx as u16),
                            list_rect.width,
                            1,
                        );
                        draw_list_row(
                            &mut self.back,
                            row_rect,
                            theme,
                            glyphs,
                            is_sel,
                            &left,
                            &right,
                        );
                    }
                    let sb_x = if show_preview {
                        list_rect.right()
                    } else {
                        modal.right().saturating_sub(1)
                    };
                    draw_scrollbar(
                        &mut self.back,
                        sb_x,
                        list_rect,
                        entries.len(),
                        start,
                        vis,
                        theme,
                        glyphs,
                    );

                    if let (Some(prect), Some(sel_entry)) = (preview_rect, entries.get(sel)) {
                        match sel_entry {
                            WindowSwitcherEntry::Tab { window, tab, .. } => {
                                let sub = if tab.pinned {
                                    format!("{} · pinned · {} split(s)", window.name, tab.split_count)
                                } else {
                                    format!("{} · {} split(s)", window.name, tab.split_count)
                                };
                                let (badge_txt, bfg, bbg) = if window.is_current && tab.is_active {
                                    (
                                        format!("{} Current", glyphs.dot_on),
                                        theme.info,
                                        theme.info_bg,
                                    )
                                } else if tab.is_active {
                                    (
                                        format!("{} Active", glyphs.dot_on),
                                        theme.accent,
                                        theme.surface_alt,
                                    )
                                } else {
                                    (
                                        format!("{} Open", glyphs.dot_off),
                                        theme.fg_muted,
                                        theme.surface_alt,
                                    )
                                };
                                draw_preview_card(
                                    &mut self.back,
                                    prect,
                                    &tab.title,
                                    &sub,
                                    Some((&badge_txt, bfg, bbg)),
                                    tab.preview.as_ref(),
                                    config,
                                    theme,
                                    glyphs,
                                );
                            }
                            WindowSwitcherEntry::Window(w) => {
                                let tab_word = if w.tab_count == 1 { "tab" } else { "tabs" };
                                let sub = format!("{} {tab_word}", w.tab_count);
                                let (badge_txt, bfg, bbg) = if w.is_current {
                                    (
                                        format!("{} Current", glyphs.dot_on),
                                        theme.info,
                                        theme.info_bg,
                                    )
                                } else {
                                    (
                                        format!("{} Window", glyphs.dot_off),
                                        theme.fg_muted,
                                        theme.surface_alt,
                                    )
                                };
                                let active_preview = w
                                    .tabs
                                    .iter()
                                    .find(|t| t.is_active)
                                    .or_else(|| w.tabs.first())
                                    .and_then(|t| t.preview.as_ref());
                                draw_preview_card(
                                    &mut self.back,
                                    prect,
                                    &w.name,
                                    &sub,
                                    Some((&badge_txt, bfg, bbg)),
                                    active_preview,
                                    config,
                                    theme,
                                    glyphs,
                                );
                            }
                        }
                    }
                }
                layout.cursor.map(|(cx, cy)| (cx, cy, CursorShape::Beam))
            }
            OverlayState::MoveTabPicker { query, selected } => {
                let filtered = filter_move_tab_windows(snap, query.as_str());
                let sel = (*selected).min(filtered.len().saturating_sub(1));
                let modal = modal_rect(
                    area,
                    (area.width * 3 / 5).clamp(56, 96),
                    (area.height * 3 / 5).clamp(10, 26),
                    true,
                );
                let active_title = snap
                    .tabs
                    .iter()
                    .find(|t| t.is_active)
                    .map(|t| truncate_width(&t.title, 24));
                let hints = [
                    (glyphs.enter, "move"),
                    (glyphs.shift_enter, "move & switch"),
                    ("esc", "close"),
                ];
                let layout = draw_modal(
                    &mut self.back,
                    area,
                    modal,
                    theme,
                    glyphs,
                    &ModalSpec {
                        title: "Move Tab to Window",
                        icon: glyphs.workspace,
                        badge: active_title,
                        danger: false,
                        input: Some((query, "Filter or type new window name…")),
                        hints: &hints,
                    },
                );
                let body = layout.body;
                if filtered.is_empty() {
                    let trimmed = query.as_str().trim();
                    if !trimmed.is_empty() && trimmed != snap.window_name && body.height > 0 && body.width > 0 {
                        let left = vec![(
                            format!("+ Create window “{}” & move tab", trimmed),
                            Style::default().fg(theme_color(theme.accent)),
                        )];
                        let row_rect = RatatuiRect::new(body.x, body.y, body.width, 1);
                        draw_list_row(&mut self.back, row_rect, theme, glyphs, true, &left, &[]);
                    } else {
                        draw_empty_modal_msg(
                            &mut self.back,
                            body,
                            "No other windows — type a new name and press Enter",
                            theme,
                        );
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
                        let is_sel = i == sel;
                        let base_fg = if is_sel {
                            theme.selection_fg
                        } else {
                            theme.fg
                        };
                        let base_st = Style::default().fg(theme_color(base_fg));
                        let match_st = Style::default()
                            .fg(theme_color(theme.accent))
                            .add_modifier(Modifier::BOLD);
                        let indices = fuzzy_match_indices(&w.name, query.as_str());
                        let mut left = vec![
                            (glyphs.dot_off.to_string(), Style::default().fg(theme_color(theme.fg_subtle))),
                            ("  ".to_string(), Style::default()),
                        ];
                        left.extend(highlight_spans(&w.name, &indices, base_st, match_st));
                        let right = vec![(
                            format!("{} tabs", w.tab_count),
                            Style::default().fg(theme_color(theme.fg_muted)),
                        )];
                        let row_rect = RatatuiRect::new(
                            body.x,
                            body.y.saturating_add(row_idx as u16),
                            body.width,
                            1,
                        );
                        draw_list_row(
                            &mut self.back,
                            row_rect,
                            theme,
                            glyphs,
                            is_sel,
                            &left,
                            &right,
                        );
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
            OverlayState::PanePicker {
                mode,
                query,
                selected,
                axis,
            } => {
                let tabs = filter_pane_picker_tabs(snap, query.as_str());
                let sel = (*selected).min(tabs.len().saturating_sub(1));
                let modal = modal_rect(
                    area,
                    (area.width * 7 / 10).clamp(60, 108),
                    (area.height * 3 / 5).clamp(11, 26),
                    true,
                );
                let title = match mode {
                    PaneTransferMode::Join => "Join Pane from Tab",
                    PaneTransferMode::Send => "Send Pane to Tab",
                };
                let badge = Some(match axis {
                    Axis::Horizontal => "Split: Right".to_string(),
                    Axis::Vertical => "Split: Down".to_string(),
                });
                let hints = [
                    (glyphs.enter, "move"),
                    ("Tab", "orientation"),
                    ("esc", "close"),
                ];
                let layout = draw_modal(
                    &mut self.back,
                    area,
                    modal,
                    theme,
                    glyphs,
                    &ModalSpec {
                        title,
                        icon: glyphs.workspace,
                        badge,
                        danger: false,
                        input: Some((query, "Filter target tab…")),
                        hints: &hints,
                    },
                );
                let body = layout.body;
                if tabs.is_empty() {
                    draw_empty_modal_msg(&mut self.back, body, "No other open tabs", theme);
                } else if body.height > 0 && body.width > 0 {
                    let show_preview = body.width >= 68 && body.height >= 7;
                    let (list_rect, preview_rect) = if show_preview {
                        let lw = (body.width * 56 / 100).max(26);
                        (
                            RatatuiRect::new(body.x, body.y, lw, body.height),
                            Some(RatatuiRect::new(
                                body.x.saturating_add(lw + 1),
                                body.y,
                                body.width.saturating_sub(lw + 1),
                                body.height,
                            )),
                        )
                    } else {
                        (body, None)
                    };
                    let vis = list_rect.height as usize;
                    let (start, end) = window_slice(tabs.len(), sel, vis);
                    for (row_idx, (i, t)) in tabs
                        .iter()
                        .enumerate()
                        .skip(start)
                        .take(end - start)
                        .enumerate()
                    {
                        let is_sel = i == sel;
                        let base_fg = if is_sel {
                            theme.selection_fg
                        } else {
                            theme.fg
                        };
                        let base_st = Style::default().fg(theme_color(base_fg));
                        let match_st = Style::default()
                            .fg(theme_color(theme.accent))
                            .add_modifier(Modifier::BOLD);
                        let indices = fuzzy_match_indices(&t.title, query.as_str());
                        let mut left = vec![
                            (
                                glyphs.bullet.to_string(),
                                Style::default().fg(theme_color(theme.info)),
                            ),
                            ("  ".to_string(), Style::default()),
                        ];
                        left.extend(highlight_spans(&t.title, &indices, base_st, match_st));
                        let right = if show_preview {
                            Vec::new()
                        } else {
                            vec![(
                                format!("{} split(s)", t.split_count),
                                Style::default().fg(theme_color(theme.fg_muted)),
                            )]
                        };
                        let row_rect = RatatuiRect::new(
                            list_rect.x,
                            list_rect.y.saturating_add(row_idx as u16),
                            list_rect.width,
                            1,
                        );
                        draw_list_row(
                            &mut self.back,
                            row_rect,
                            theme,
                            glyphs,
                            is_sel,
                            &left,
                            &right,
                        );
                    }
                    draw_scrollbar(
                        &mut self.back,
                        if show_preview {
                            list_rect.right()
                        } else {
                            modal.right().saturating_sub(1)
                        },
                        list_rect,
                        tabs.len(),
                        start,
                        vis,
                        theme,
                        glyphs,
                    );
                    if let (Some(prect), Some(t)) = (preview_rect, tabs.get(sel)) {
                        draw_preview_card(
                            &mut self.back,
                            prect,
                            &t.title,
                            &format!("{} split(s)", t.split_count),
                            t.pinned.then_some((
                                &format!("{} Pinned", glyphs.pin),
                                theme.info,
                                theme.info_bg,
                            )),
                            t.preview.as_ref(),
                            config,
                            theme,
                            glyphs,
                        );
                    }
                }
                layout.cursor.map(|(cx, cy)| (cx, cy, CursorShape::Beam))
            }
            OverlayState::PathPicker {
                query,
                items,
                selected,
                loading,
                ..
            } => {
                let filtered = filter_extracted_items(items, query.as_str());
                let sel = (*selected).min(filtered.len().saturating_sub(1));
                let modal = modal_rect(
                    area,
                    (area.width * 4 / 5).clamp(62, 114),
                    (area.height * 4 / 5).clamp(12, 30),
                    true,
                );
                let badge = if *loading {
                    Some("…".to_string())
                } else {
                    Some(filtered.len().to_string())
                };
                let hints = [
                    (glyphs.enter, "open"),
                    ("^Y", "copy"),
                    ("Tab", "paste"),
                    ("esc", "close"),
                ];
                let layout = draw_modal(
                    &mut self.back,
                    area,
                    modal,
                    theme,
                    glyphs,
                    &ModalSpec {
                        title: "Path & URL Picker",
                        icon: glyphs.search,
                        badge,
                        danger: false,
                        input: Some((query, "Filter paths or URLs…")),
                        hints: &hints,
                    },
                );
                let body = layout.body;
                if *loading {
                    draw_empty_modal_msg(&mut self.back, body, "Scanning pane output…", theme);
                } else if filtered.is_empty() {
                    draw_empty_modal_msg(&mut self.back, body, "No paths or URLs found", theme);
                } else if body.height > 0 && body.width > 0 {
                    let vis = body.height as usize;
                    let (start, end) = window_slice(filtered.len(), sel, vis);
                    let max_ctx_w = ((body.width as usize) / 3).clamp(10, 38);
                    for (row_idx, (i, item)) in filtered
                        .iter()
                        .enumerate()
                        .skip(start)
                        .take(end - start)
                        .enumerate()
                    {
                        let is_sel = i == sel;
                        let base_fg = if is_sel {
                            theme.selection_fg
                        } else {
                            theme.fg
                        };
                        let base_st = Style::default().fg(theme_color(base_fg));
                        let match_st = Style::default()
                            .fg(theme_color(theme.accent))
                            .add_modifier(Modifier::BOLD);
                        let (kind_sym, kind_col, exists_mark) = match item.kind {
                            ExtractedItemKind::Url => (glyphs.ssh, theme.info, ""),
                            ExtractedItemKind::FilePath => (
                                glyphs.bullet,
                                if item.exists {
                                    theme.success
                                } else {
                                    theme.fg_muted
                                },
                                if item.exists { "✓ " } else { "  " },
                            ),
                        };
                        let indices = fuzzy_match_indices(&item.display, query.as_str());
                        let mut left = vec![
                            (
                                kind_sym.to_string(),
                                Style::default().fg(theme_color(kind_col)),
                            ),
                            (
                                format!(" {exists_mark}"),
                                Style::default().fg(theme_color(theme.success)),
                            ),
                        ];
                        left.extend(highlight_spans(&item.display, &indices, base_st, match_st));
                        let right = if body.width >= 56 && !item.context.is_empty() {
                            vec![(
                                truncate_width(&item.context, max_ctx_w),
                                Style::default().fg(theme_color(theme.fg_subtle)),
                            )]
                        } else {
                            Vec::new()
                        };
                        let row_rect = RatatuiRect::new(
                            body.x,
                            body.y.saturating_add(row_idx as u16),
                            body.width,
                            1,
                        );
                        draw_list_row(
                            &mut self.back,
                            row_rect,
                            theme,
                            glyphs,
                            is_sel,
                            &left,
                            &right,
                        );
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
            OverlayState::KeyBindings { query, selected } => {
                let items = filter_key_bindings(config, query.as_str());
                let sel = (*selected).min(items.len().saturating_sub(1));
                let modal = modal_rect(
                    area,
                    (area.width * 4 / 5).clamp(62, 114),
                    (area.height * 4 / 5).clamp(12, 32),
                    false,
                );
                let badge = (!items.is_empty()).then(|| format!("{}/{}", sel + 1, items.len()));
                let hints = [(glyphs.up_down, "scroll"), ("esc", "close")];
                let layout = draw_modal(
                    &mut self.back,
                    area,
                    modal,
                    theme,
                    glyphs,
                    &ModalSpec {
                        title: "Keyboard Shortcuts",
                        icon: glyphs.prompt,
                        badge,
                        danger: false,
                        input: Some((query, "Filter key bindings…")),
                        hints: &hints,
                    },
                );
                let body = layout.body;
                if items.is_empty() {
                    draw_empty_modal_msg(&mut self.back, body, "No matching shortcuts", theme);
                } else if body.height > 0 && body.width > 0 {
                    enum KbRow<'a> {
                        Header(&'static str),
                        Item(usize, &'a KeyBindingItem),
                    }
                    let mut rows: Vec<KbRow<'_>> = Vec::new();
                    let mut last_cat = "";
                    let mut sel_row = 0usize;
                    for (i, item) in items.iter().enumerate() {
                        if query.is_empty() && item.category != last_cat {
                            rows.push(KbRow::Header(item.category));
                            last_cat = item.category;
                        }
                        if i == sel {
                            sel_row = rows.len();
                        }
                        rows.push(KbRow::Item(i, item));
                    }
                    let vis = body.height as usize;
                    let (start, end) = window_slice(rows.len(), sel_row, vis);
                    for (row_idx, row) in rows.iter().skip(start).take(end - start).enumerate() {
                        let row_rect = RatatuiRect::new(
                            body.x,
                            body.y.saturating_add(row_idx as u16),
                            body.width,
                            1,
                        );
                        match row {
                            KbRow::Header(cat) => {
                                draw_section_header(&mut self.back, row_rect, cat, theme, glyphs);
                            }
                            KbRow::Item(i, item) => {
                                let is_sel = *i == sel;
                                let base_fg = if is_sel {
                                    theme.selection_fg
                                } else {
                                    theme.fg
                                };
                                let base_st = Style::default().fg(theme_color(base_fg));
                                let match_st = Style::default()
                                    .fg(theme_color(theme.accent))
                                    .add_modifier(Modifier::BOLD);
                                let indices = fuzzy_match_indices(&item.action, query.as_str());
                                let left =
                                    highlight_spans(&item.action, &indices, base_st, match_st);
                                let right_fg = if is_sel {
                                    theme.fg
                                } else {
                                    theme.accent
                                };
                                let right = vec![(
                                    format!(" {} ", item.shortcut),
                                    Style::default()
                                        .fg(theme_color(right_fg))
                                        .bg(theme_color(theme.surface_alt)),
                                )];
                                draw_list_row(
                                    &mut self.back,
                                    row_rect,
                                    theme,
                                    glyphs,
                                    is_sel,
                                    &left,
                                    &right,
                                );
                            }
                        }
                    }
                    draw_scrollbar(
                        &mut self.back,
                        modal.right().saturating_sub(1),
                        body,
                        rows.len(),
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
                    PromptKind::RenameFavorite { current_name, .. } => {
                        ("Rename Favorite", glyphs.star, current_name.as_str())
                    }
                    PromptKind::CreateWindow => ("New Window", glyphs.prompt, ""),
                    PromptKind::RenameWindow { current_name, .. } => {
                        ("Rename Window", glyphs.prompt, current_name.as_str())
                    }
                };
                let modal = modal_rect(area, 56, 6, false);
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
                        danger: false,
                        input: None,
                        hints: &hints,
                    },
                );
                let inner = layout.body;
                if inner.height > 0 && inner.width > 2 {
                    let field_y = inner.y.saturating_add(inner.height / 2);
                    let field_x = inner.x;
                    let field_w = inner.width;
                    let field_max = field_x.saturating_add(field_w);
                    let field_bg = theme_color(theme.surface_alt);
                    fill_row(
                        &mut self.back,
                        field_x,
                        field_y,
                        field_w,
                        Style::default().bg(field_bg).fg(theme_color(theme.fg)),
                    );
                    let avail_cols = field_w.saturating_sub(2).max(1) as usize;
                    let (visible, cursor_col) = input.visible_window(avail_cols);
                    if input.is_empty() && !placeholder.is_empty() {
                        put_str(
                            &mut self.back,
                            field_x,
                            field_y,
                            &format!(" {placeholder}"),
                            Style::default()
                                .fg(theme_color(theme.fg_subtle))
                                .bg(field_bg)
                                .add_modifier(Modifier::ITALIC),
                            field_max,
                        );
                    } else {
                        put_str(
                            &mut self.back,
                            field_x,
                            field_y,
                            &format!(" {visible}"),
                            Style::default().fg(theme_color(theme.fg)).bg(field_bg),
                            field_max,
                        );
                    }
                    let cx = field_x
                        .saturating_add(1)
                        .saturating_add(cursor_col)
                        .min(inner.right().saturating_sub(1).max(inner.x))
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
            OverlayState::GlobalSearch {
                query,
                hits: gs_hits,
                selected,
                loading,
            } => {
                let sel = (*selected).min(gs_hits.len().saturating_sub(1));
                let modal = modal_rect(
                    area,
                    (area.width * 4 / 5).clamp(64, 118),
                    (area.height * 4 / 5).clamp(12, 30),
                    true,
                );
                let badge = if *loading {
                    Some("…".to_string())
                } else if query.is_empty() {
                    None
                } else if gs_hits.is_empty() {
                    Some("0".to_string())
                } else {
                    let mut distinct_tabs: Vec<&TabId> = Vec::new();
                    for h in gs_hits {
                        if !distinct_tabs.contains(&&h.tab_id) {
                            distinct_tabs.push(&h.tab_id);
                        }
                    }
                    let h_s = if gs_hits.len() == 1 { "" } else { "s" };
                    let t_s = if distinct_tabs.len() == 1 { "" } else { "s" };
                    Some(format!(
                        "{} hit{h_s} · {} tab{t_s}",
                        gs_hits.len(),
                        distinct_tabs.len()
                    ))
                };
                let hints = [
                    (glyphs.enter, "jump"),
                    ("↑/↓", "select"),
                    ("esc", "close"),
                ];
                let layout = draw_modal(
                    &mut self.back,
                    area,
                    modal,
                    theme,
                    glyphs,
                    &ModalSpec {
                        title: "Global Search",
                        icon: glyphs.search,
                        badge,
                        danger: false,
                        input: Some((query, "Search visible screen across open tabs…")),
                        hints: &hints,
                    },
                );
                let body = layout.body;
                if *loading {
                    draw_empty_modal_msg(&mut self.back, body, "Searching open tabs…", theme);
                } else if query.is_empty() {
                    draw_empty_modal_msg(
                        &mut self.back,
                        body,
                        "Type to search visible screen content across open tabs",
                        theme,
                    );
                } else if gs_hits.is_empty() {
                    draw_empty_modal_msg(
                        &mut self.back,
                        body,
                        "No matches on screen in open tabs",
                        theme,
                    );
                } else if body.height > 0 && body.width > 0 {
                    let vis = body.height as usize;
                    let (start, end) = window_slice(gs_hits.len(), sel, vis);
                    let max_label_w = ((body.width as usize) / 3).clamp(16, 36);
                    for (row_idx, (i, hit)) in gs_hits
                        .iter()
                        .enumerate()
                        .skip(start)
                        .take(end - start)
                        .enumerate()
                    {
                        let is_sel = i == sel;
                        let base_fg = if is_sel {
                            theme.selection_fg
                        } else {
                            theme.fg
                        };
                        let base_st = Style::default().fg(theme_color(base_fg));
                        let label_fg = if is_sel {
                            theme.selection_fg
                        } else {
                            theme.info
                        };
                        let label_st = Style::default()
                            .fg(theme_color(label_fg))
                            .add_modifier(Modifier::BOLD);
                        let sep_st = Style::default().fg(theme_color(theme.fg_subtle));
                        let match_st = Style::default()
                            .fg(theme_color(theme.accent))
                            .add_modifier(Modifier::BOLD);

                        let mut label = if hit.is_current_window {
                            format!("#{} {}", hit.tab_index, hit.tab_title)
                        } else {
                            format!("{}:#{} {}", hit.window_name, hit.tab_index, hit.tab_title)
                        };
                        if hit.split_count > 1 {
                            label.push_str(&format!(" · {}/{}", hit.split_index, hit.split_count));
                        }
                        let label_trunc = truncate_width(&label, max_label_w);

                        let mut left = vec![
                            (format!("[{label_trunc}]"), label_st),
                            (" │ ".to_string(), sep_st),
                        ];
                        left.extend(highlight_substring_ci(
                            &hit.preview,
                            &hit.matched_text,
                            base_st,
                            match_st,
                        ));

                        let row_rect = RatatuiRect::new(
                            body.x,
                            body.y.saturating_add(row_idx as u16),
                            body.width,
                            1,
                        );
                        draw_list_row(
                            &mut self.back,
                            row_rect,
                            theme,
                            glyphs,
                            is_sel,
                            &left,
                            &[],
                        );
                    }
                    draw_scrollbar(
                        &mut self.back,
                        modal.right().saturating_sub(1),
                        body,
                        gs_hits.len(),
                        start,
                        vis,
                        theme,
                        glyphs,
                    );
                }
                layout.cursor.map(|(cx, cy)| (cx, cy, CursorShape::Beam))
            }
            OverlayState::PasteConfirm { text, scroll, .. } => {
                let total_lines = paste_confirm_line_count(text);
                let max_modal_h = (area.height.saturating_mul(3) / 4)
                    .clamp(10, 24)
                    .min(area.height.max(1));
                let desired_h = (total_lines as u16)
                    .saturating_add(9)
                    .clamp(10, 24)
                    .min(max_modal_h);
                let modal = modal_rect(
                    area,
                    (area.width * 3 / 5).clamp(56, 84),
                    desired_h,
                    false,
                );
                let use_borderless =
                    theme.borderless_modals && modal.width >= 10 && modal.height >= 5;
                let est_inner_h = if use_borderless {
                    let header_y = if modal.height >= 7 { 1u16 } else { 0u16 };
                    let footer_h = if modal.height >= 5 { 1u16 } else { 0u16 };
                    let body_bottom = modal.height.saturating_sub(footer_h);
                    let mut body_y = header_y.saturating_add(1);
                    if body_bottom.saturating_sub(body_y) >= 4 {
                        body_y = body_y.saturating_add(1);
                    }
                    body_bottom.saturating_sub(body_y)
                } else {
                    modal.height.saturating_sub(2)
                };
                let est_btn_reserved = if est_inner_h >= 4 { 2u16 } else { 0u16 };
                let est_preview_rows = est_inner_h
                    .saturating_sub(2)
                    .saturating_sub(est_btn_reserved) as usize;
                let is_scrollable = total_lines > est_preview_rows && est_preview_rows > 0;
                let preview_est = summarize_paste_window(text, *scroll, est_preview_rows.max(1));
                let nl_suffix = if preview_est.newline_count == 1 {
                    ""
                } else {
                    "s"
                };
                let badge = if is_scrollable {
                    let first = preview_est.scroll + 1;
                    let last = (preview_est.scroll + preview_est.lines.len())
                        .min(preview_est.total_lines);
                    Some(format!(
                        "{} newline{nl_suffix} · {first}-{last}/{}",
                        preview_est.newline_count, preview_est.total_lines
                    ))
                } else {
                    Some(format!("{} newline{nl_suffix}", preview_est.newline_count))
                };
                let y_hint = format!("y/{}", glyphs.enter);
                let hints_scroll = [
                    (y_hint.as_str(), "paste"),
                    ("↑/↓", "scroll"),
                    ("n/esc", "cancel"),
                ];
                let hints_plain = [(y_hint.as_str(), "paste"), ("n/esc", "cancel")];
                let hints: &[(&str, &str)] = if is_scrollable {
                    &hints_scroll
                } else {
                    &hints_plain
                };
                let layout = draw_modal(
                    &mut self.back,
                    area,
                    modal,
                    theme,
                    glyphs,
                    &ModalSpec {
                        title: "Paste contains Enter?",
                        icon: glyphs.warn,
                        badge,
                        danger: true,
                        input: None,
                        hints,
                    },
                );
                let inner = layout.body;
                if inner.height > 0 && inner.width > 0 {
                    let bg = theme_color(theme.overlay_bg);
                    let cur_y = inner.y.saturating_add(2);
                    let btn_reserved: u16 = if inner.height >= 4 { 2 } else { 0 };
                    let preview_limit = inner.bottom().saturating_sub(btn_reserved);
                    let preview_rows = preview_limit.saturating_sub(cur_y) as usize;
                    hits.paste_confirm_visible_lines = preview_rows;

                    let preview = summarize_paste_window(text, *scroll, preview_rows.max(1));
                    let warn_msg = format!(
                        "Pasting {} newline{nl_suffix} ({} chars) may run commands immediately.",
                        preview.newline_count, preview.char_count
                    );
                    let warn_trunc = truncate_width(&warn_msg, inner.width as usize);
                    put_str(
                        &mut self.back,
                        inner.x,
                        inner.y,
                        &warn_trunc,
                        Style::default().fg(theme_color(theme.fg)).bg(bg),
                        inner.right(),
                    );

                    let num_w = preview.total_lines.to_string().len().max(2);
                    let mut row_y = cur_y;
                    for (line_no, line_text, has_nl) in &preview.lines {
                        if row_y >= preview_limit {
                            break;
                        }
                        let num_prefix = format!("{line_no:>num_w$} │ ");
                        let prefix_w = num_prefix.width();
                        let nl_w = if *has_nl { 2 } else { 0 };
                        let avail_w = (inner.width as usize).saturating_sub(prefix_w + nl_w);
                        let line_trunc = truncate_width(line_text, avail_w);
                        let mut spans = vec![
                            (
                                num_prefix,
                                Style::default().fg(theme_color(theme.fg_subtle)).bg(bg),
                            ),
                            (
                                line_trunc,
                                Style::default().fg(theme_color(theme.fg)).bg(bg),
                            ),
                        ];
                        if *has_nl {
                            spans.push((
                                " ↵".to_string(),
                                Style::default().fg(theme_color(theme.warning)).bg(bg),
                            ));
                        }
                        put_spans(&mut self.back, inner.x, row_y, &spans, inner.right());
                        row_y = row_y.saturating_add(1);
                    }

                    if preview.total_lines > preview_rows && preview_rows > 0 {
                        let preview_rect = RatatuiRect::new(
                            inner.x,
                            cur_y,
                            inner.width,
                            preview_rows as u16,
                        );
                        draw_scrollbar(
                            &mut self.back,
                            modal.right().saturating_sub(1),
                            preview_rect,
                            preview.total_lines,
                            preview.scroll,
                            preview_rows,
                            theme,
                            glyphs,
                        );
                    }

                    let btn_y = inner.bottom().saturating_sub(1);
                    if btn_y > inner.y && btn_y < inner.bottom() {
                        let btn_spans = vec![
                            (
                                " y  Paste ".to_string(),
                                Style::default()
                                    .fg(theme_color(theme.danger))
                                    .bg(theme_color(theme.danger_bg))
                                    .add_modifier(Modifier::BOLD),
                            ),
                            ("   ".to_string(), Style::default().bg(bg)),
                            (
                                " n  Cancel ".to_string(),
                                Style::default()
                                    .fg(theme_color(theme.fg_muted))
                                    .bg(theme_color(theme.surface_alt)),
                            ),
                        ];
                        let total_w = spans_width(&btn_spans);
                        let bx = inner
                            .x
                            .saturating_add(inner.width.saturating_sub(total_w) / 2);
                        put_spans(&mut self.back, bx, btn_y, &btn_spans, inner.right());
                    }
                }
                None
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
                let modal = modal_rect(area, 56, 8, false);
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
                        danger: true,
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
                            .fg(theme_color(theme.fg))
                            .bg(theme_color(theme.overlay_bg)),
                        inner.right(),
                    );
                    if let Some(by) = btn_y {
                        if by < inner.bottom() {
                            let btn_spans = vec![
                                (
                                    confirm_label.to_string(),
                                    Style::default()
                                        .fg(theme_color(theme.danger))
                                        .bg(theme_color(theme.danger_bg))
                                        .add_modifier(Modifier::BOLD),
                                ),
                                (
                                    "   ".to_string(),
                                    Style::default().bg(theme_color(theme.overlay_bg)),
                                ),
                                (
                                    " n  Cancel ".to_string(),
                                    Style::default()
                                        .fg(theme_color(theme.fg_muted))
                                        .bg(theme_color(theme.surface_alt)),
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
            OverlayState::SetupKeysConfirm {
                terminal,
                config_path,
                missing,
                file_exists,
            } => {
                let term_name = terminal.display_name();
                let title = if *file_exists {
                    format!("Update {term_name} keybindings?")
                } else {
                    format!("Set up {term_name} keybindings?")
                };
                let modal = modal_rect(area, 64, 11, false);
                let y_hint = format!("y/{}", glyphs.enter);
                let hints = [
                    (y_hint.as_str(), "apply"),
                    ("n/esc", "later"),
                    ("s", "skip version"),
                ];
                let layout = draw_modal(
                    &mut self.back,
                    area,
                    modal,
                    theme,
                    glyphs,
                    &ModalSpec {
                        title: &title,
                        icon: glyphs.prompt,
                        badge: None,
                        danger: false,
                        input: None,
                        hints: &hints,
                    },
                );
                let inner = layout.body;
                let bg = theme_color(theme.overlay_bg);
                if inner.height > 0 && inner.width > 0 {
                    let count = missing.len();
                    let noun = if count == 1 { "binding" } else { "bindings" };
                    let summary = format!("Missing {count} {noun} from latest setup-keys:");
                    let missing_line = missing.join(", ");
                    let raw_path = config_path.display().to_string();
                    let display_path = if let Some(home) = ccore::host_info::home_dir() {
                        let home_str = home.display().to_string();
                        if !home_str.is_empty() && raw_path.starts_with(&home_str) {
                            format!("~{}", &raw_path[home_str.len()..])
                        } else {
                            raw_path
                        }
                    } else {
                        raw_path
                    };
                    let path_line = format!("File: {display_path}");
                    let prompt_line = format!(
                        "Run `termul setup-keys {} --apply` now?",
                        terminal.cli_name()
                    );

                    let mut y = inner.y;
                    let draw_row = |buf: &mut Buffer,
                                    row_y: u16,
                                    text: &str,
                                    fg: termul_core::ThemeColor,
                                    bold: bool| {
                        let trunc = truncate_width(text, inner.width as usize);
                        let mut style = Style::default().fg(theme_color(fg)).bg(bg);
                        if bold {
                            style = style.add_modifier(Modifier::BOLD);
                        }
                        put_str(buf, inner.x, row_y, &trunc, style, inner.right());
                    };

                    if y < inner.bottom() {
                        draw_row(&mut self.back, y, &summary, theme.fg, false);
                        y = y.saturating_add(1);
                    }
                    if y < inner.bottom() {
                        draw_row(&mut self.back, y, &missing_line, theme.accent, true);
                        y = y.saturating_add(1);
                    }
                    if inner.height >= 6 && y < inner.bottom() {
                        y = y.saturating_add(1);
                    }
                    if y < inner.bottom() {
                        draw_row(&mut self.back, y, &path_line, theme.fg_muted, false);
                        y = y.saturating_add(1);
                    }
                    if y < inner.bottom() {
                        draw_row(&mut self.back, y, &prompt_line, theme.fg, false);
                    }

                    let btn_y = inner.bottom().saturating_sub(1);
                    if btn_y > inner.y.saturating_add(1) && btn_y < inner.bottom() {
                        let btn_spans = vec![
                            (
                                " y  Apply ".to_string(),
                                Style::default()
                                    .fg(theme_color(theme.accent))
                                    .bg(theme_color(theme.surface_alt))
                                    .add_modifier(Modifier::BOLD),
                            ),
                            ("  ".to_string(), Style::default().bg(bg)),
                            (
                                " n  Later ".to_string(),
                                Style::default()
                                    .fg(theme_color(theme.fg_muted))
                                    .bg(theme_color(theme.surface_alt)),
                            ),
                            ("  ".to_string(), Style::default().bg(bg)),
                            (
                                " s  Skip version ".to_string(),
                                Style::default()
                                    .fg(theme_color(theme.fg_subtle))
                                    .bg(theme_color(theme.surface_alt)),
                            ),
                        ];
                        let total_w = spans_width(&btn_spans);
                        let bx = inner
                            .x
                            .saturating_add(inner.width.saturating_sub(total_w) / 2);
                        put_spans(&mut self.back, bx, btn_y, &btn_spans, inner.right());
                    }
                }
                None
            }
        }
    }

    fn flush_to_stdout(&mut self, cursor: Option<(u16, u16, CursorShape)>) -> Result<()> {
        self.out_buf.clear();
        queue!(self.out_buf, Hide)?;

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
                                &mut self.out_buf,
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
                    &mut self.out_buf,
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

        queue!(self.out_buf, ResetColor, SetAttribute(Attribute::Reset))?;

        if let Some((cx, cy, shape)) = cursor {
            let ct_shape = match shape {
                CursorShape::Block => SetCursorStyle::DefaultUserShape,
                CursorShape::Underline => SetCursorStyle::SteadyUnderScore,
                CursorShape::Beam => SetCursorStyle::SteadyBar,
                CursorShape::Hidden => SetCursorStyle::DefaultUserShape,
            };
            if shape != CursorShape::Hidden {
                queue!(self.out_buf, MoveTo(cx, cy), ct_shape, Show)?;
            }
        }

        {
            let mut out = stdout().lock();
            out.write_all(&self.out_buf)?;
            out.flush()?;
        }
        if self.out_buf.capacity() > 256 * 1024 {
            self.out_buf.shrink_to(64 * 1024);
        }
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
    if cell.symbol().len() == 1 && cell.symbol().as_bytes()[0].is_ascii() {
        *last_pos = Some((x.saturating_add(1), y));
    } else {
        // Non-ASCII glyphs (emoji, box-drawing, Nerd Font icons) can differ in width
        // between unicode-width and the outer terminal; force explicit MoveTo next cell.
        *last_pos = None;
    }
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
        RColor::Indexed(0) => CtColor::Black,
        RColor::Indexed(1) => CtColor::DarkRed,
        RColor::Indexed(2) => CtColor::DarkGreen,
        RColor::Indexed(3) => CtColor::DarkYellow,
        RColor::Indexed(4) => CtColor::DarkBlue,
        RColor::Indexed(5) => CtColor::DarkMagenta,
        RColor::Indexed(6) => CtColor::DarkCyan,
        RColor::Indexed(7) => CtColor::Grey,
        RColor::Indexed(8) => CtColor::DarkGrey,
        RColor::Indexed(9) => CtColor::Red,
        RColor::Indexed(10) => CtColor::Green,
        RColor::Indexed(11) => CtColor::Yellow,
        RColor::Indexed(12) => CtColor::Blue,
        RColor::Indexed(13) => CtColor::Magenta,
        RColor::Indexed(14) => CtColor::Cyan,
        RColor::Indexed(15) => CtColor::White,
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

type TabRenderSeg = (usize, Vec<(String, Style)>, u16);

#[allow(clippy::too_many_arguments)]
fn build_tab_spans(
    idx: usize,
    tab: &termul_proto::TabSummary,
    max_title: usize,
    prefix_active: bool,
    is_dragged: bool,
    is_drop_target: bool,
    theme: &Theme,
    glyphs: &Glyphs,
) -> Vec<(String, Style)> {
    let active_accent = tab.is_active && !is_dragged && !is_drop_target;
    let reverse_active = active_accent && theme.tab_active_bg == ThemeColor::Reset;
    let mut spans = Vec::new();
    spans.push((" ".to_string(), Style::default()));
    if idx < 9 {
        let idx_style = if active_accent {
            let st = Style::default()
                .fg(theme_color(theme.tab_active_fg))
                .add_modifier(Modifier::BOLD);
            if prefix_active {
                st.add_modifier(Modifier::UNDERLINED)
            } else {
                st
            }
        } else if prefix_active {
            Style::default()
                .fg(theme_color(theme.warning))
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme_color(theme.fg_subtle))
        };
        spans.push((format!("{} ", idx + 1), idx_style));
    }
    if tab.pinned {
        let pin_fg = if active_accent {
            theme.tab_active_fg
        } else {
            theme.info
        };
        spans.push((
            icon_prefix(glyphs.pin),
            Style::default().fg(theme_color(pin_fg)),
        ));
    }
    let title_limit = if tab.pinned {
        max_title.min(12)
    } else {
        max_title
    };
    let title_style = if active_accent {
        Style::default()
            .fg(theme_color(theme.tab_active_fg))
            .add_modifier(Modifier::BOLD)
    } else if tab.is_active {
        Style::default()
            .fg(theme_color(theme.fg))
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme_color(theme.fg_muted))
    };
    spans.push((truncate_width(&tab.title, title_limit), title_style));

    if tab.is_favorite {
        let star_fg = if active_accent {
            theme.tab_active_fg
        } else {
            theme.warning
        };
        spans.push((
            format!(" {}", glyphs.star),
            Style::default().fg(theme_color(star_fg)),
        ));
    }
    if tab.split_count > 1 {
        let split_fg = if active_accent {
            theme.tab_active_fg
        } else {
            theme.fg_subtle
        };
        spans.push((
            format!(" {}{}", glyphs.bullet, tab.split_count),
            Style::default().fg(theme_color(split_fg)),
        ));
    }
    spans.push((" ".to_string(), Style::default()));
    if reverse_active {
        for (_, st) in &mut spans {
            *st = st.add_modifier(Modifier::REVERSED);
        }
    }
    spans
}

#[allow(clippy::too_many_arguments)]
fn build_vertical_tab_spans(
    idx: usize,
    tab: &termul_proto::TabSummary,
    max_title: usize,
    prefix_active: bool,
    is_dragged: bool,
    is_drop_target: bool,
    theme: &Theme,
    glyphs: &Glyphs,
) -> Vec<(String, Style)> {
    let active_accent = tab.is_active && !is_dragged && !is_drop_target;
    let mut spans = Vec::new();
    let lead = if is_dragged {
        ("↕ ".to_string(), Style::default().fg(theme_color(theme.warning)))
    } else if is_drop_target {
        (
            format!("{} ", glyphs.focus_r),
            Style::default()
                .fg(theme_color(theme.accent))
                .add_modifier(Modifier::BOLD),
        )
    } else if active_accent {
        (
            format!("{} ", glyphs.focus_r),
            Style::default()
                .fg(theme_color(theme.tab_active_fg))
                .add_modifier(Modifier::BOLD),
        )
    } else {
        ("  ".to_string(), Style::default())
    };
    spans.push(lead);

    if idx < 9 {
        let idx_style = if active_accent {
            let st = Style::default()
                .fg(theme_color(theme.tab_active_fg))
                .add_modifier(Modifier::BOLD);
            if prefix_active {
                st.add_modifier(Modifier::UNDERLINED)
            } else {
                st
            }
        } else if prefix_active {
            Style::default()
                .fg(theme_color(theme.warning))
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme_color(theme.fg_subtle))
        };
        spans.push((format!("{} ", idx + 1), idx_style));
    }
    if tab.pinned {
        let pin_fg = if active_accent {
            theme.tab_active_fg
        } else {
            theme.info
        };
        spans.push((
            icon_prefix(glyphs.pin),
            Style::default().fg(theme_color(pin_fg)),
        ));
    }
    let title_style = if active_accent {
        Style::default()
            .fg(theme_color(theme.tab_active_fg))
            .add_modifier(Modifier::BOLD)
    } else if tab.is_active {
        Style::default()
            .fg(theme_color(theme.fg))
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme_color(theme.fg_muted))
    };
    spans.push((truncate_width(&tab.title, max_title), title_style));

    if tab.is_favorite {
        let star_fg = if active_accent {
            theme.tab_active_fg
        } else {
            theme.warning
        };
        spans.push((
            format!(" {}", glyphs.star),
            Style::default().fg(theme_color(star_fg)),
        ));
    }
    if tab.split_count > 1 {
        let split_fg = if active_accent {
            theme.tab_active_fg
        } else {
            theme.fg_subtle
        };
        spans.push((
            format!(" {}{}", glyphs.bullet, tab.split_count),
            Style::default().fg(theme_color(split_fg)),
        ));
    }
    spans
}

fn window_horizontal_tabs(
    tabs: &[termul_proto::TabSummary],
    segs: &[TabRenderSeg],
    active_idx: usize,
    avail: u16,
    sep_w: u16,
) -> (usize, usize) {
    let n = tabs.len();
    if n == 0 || avail == 0 {
        return (0, 0);
    }
    let active = active_idx.min(n - 1);
    let mut start = active;
    let mut end = active + 1;

    let slice_width = |s: usize, e: usize| -> u16 {
        let mut w: u16 = 0;
        if s > 0 {
            w = w.saturating_add(4); // `‹N `
        }
        for i in s..e {
            if i > s && !tabs[i].pinned && tabs[i - 1].pinned {
                w = w.saturating_add(sep_w);
            }
            w = w.saturating_add(segs[i].2);
        }
        if e < n {
            w = w.saturating_add(4); // ` +N`
        }
        w
    };

    loop {
        let can_right = end < n && slice_width(start, end + 1) <= avail;
        let can_left = start > 0 && slice_width(start - 1, end) <= avail;
        if !can_right && !can_left {
            break;
        }
        if can_right {
            end += 1;
        }
        if can_left {
            start -= 1;
        }
    }
    (start, end)
}

fn highlight_substring_ci(
    text: &str,
    needle: &str,
    base_st: Style,
    match_st: Style,
) -> Vec<(String, Style)> {
    if needle.is_empty() {
        return vec![(text.to_string(), base_st)];
    }
    let needle_lower = needle.to_lowercase();
    let mut lower = String::with_capacity(text.len());
    let mut byte_map: Vec<(usize, usize)> = Vec::with_capacity(text.len());
    for (orig_b, ch) in text.char_indices() {
        for lc in ch.to_lowercase() {
            let lb = lower.len();
            lower.push(lc);
            byte_map.push((lb, orig_b));
        }
    }
    let Some(start_lb) = lower.find(&needle_lower) else {
        return vec![(text.to_string(), base_st)];
    };
    let end_lb = start_lb + needle_lower.len();
    let start_orig = byte_map
        .iter()
        .find(|&&(lb, _)| lb >= start_lb)
        .map(|&(_, ob)| ob)
        .unwrap_or(0);
    let end_orig = byte_map
        .iter()
        .find(|&&(lb, _)| lb >= end_lb)
        .map(|&(_, ob)| ob)
        .unwrap_or(text.len());
    let mut spans = Vec::with_capacity(3);
    if start_orig > 0 {
        spans.push((text[..start_orig].to_string(), base_st));
    }
    if end_orig > start_orig {
        spans.push((text[start_orig..end_orig].to_string(), match_st));
    }
    if end_orig < text.len() {
        spans.push((text[end_orig..].to_string(), base_st));
    }
    spans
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
            .fg(theme_color(theme.fg_muted))
            .bg(theme_color(theme.overlay_bg)),
        body.right(),
    );
}

fn format_ssh_tag(
    ssh: &SshContext,
    config: &Config,
    theme: &Theme,
    glyphs: &Glyphs,
) -> (String, ThemeColor, ThemeColor) {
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
    let (fg_color, bg_color) = ssh_tint_for_alias(&ssh.alias, config, theme);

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
        fg_color,
        bg_color,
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

fn scrollback_mode_label(sb: &ScrollbackState) -> (&'static str, bool) {
    match sb.selection {
        None => ("SCROLL", false),
        Some(ScrollbackSelectionKind::Char) => ("VISUAL", true),
        Some(ScrollbackSelectionKind::Line) => ("V-LINE", true),
        Some(ScrollbackSelectionKind::Block) => ("V-BLOCK", true),
    }
}

/// Draws the dedicated tab-level on-screen search bar centered at the top of the whole tab
/// (independent of any single split's search box).
#[allow(clippy::too_many_arguments)]
fn draw_tab_screen_search_bar(
    back: &mut Buffer,
    area: RatatuiRect,
    config: &Config,
    theme: &Theme,
    glyphs: &Glyphs,
    hits: &mut HitRegions,
    mode: SearchMode,
    error: Option<&str>,
    input: &TextInput,
    matches_len: usize,
    selected: usize,
) -> Option<(u16, u16, CursorShape)> {
    let content = config.layout_rects(area.width, area.height).1;
    let bar_y = content.y.min(area.height.saturating_sub(1));
    let content_right = content.right().min(area.width);
    let content_w = content_right.saturating_sub(content.x);
    if content_w == 0 {
        return None;
    }
    let (bar_x, bar_w) = if content_w >= 36 {
        let bw = (content_w * 2 / 5).clamp(36, 56).min(content_w.saturating_sub(2));
        let bx = content
            .x
            .saturating_add(content_w.saturating_sub(bw) / 2);
        (bx, bw)
    } else {
        (content.x, content_w)
    };
    let bar_right = bar_x.saturating_add(bar_w).min(content_right);
    let actual_w = bar_right.saturating_sub(bar_x);
    let bar_rect = Rect::new(bar_x, bar_y, actual_w, 1);
    hits.search_pill_rect = Some(bar_rect);
    let scope = if actual_w >= 40 {
        "TAB · SCREEN"
    } else {
        "SCREEN"
    };
    draw_search_pill_box(
        back,
        area,
        bar_rect,
        content.x,
        theme,
        glyphs,
        glyphs.search,
        Some(scope),
        mode,
        error,
        input,
        matches_len,
        selected,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn draw_floating_search_pill(
    back: &mut Buffer,
    area: RatatuiRect,
    config: &Config,
    theme: &Theme,
    glyphs: &Glyphs,
    snap: &UiSnapshot,
    hits: &mut HitRegions,
    split_id: &SplitId,
    prefix_sym: &str,
    scope_badge: Option<&str>,
    mode: SearchMode,
    error: Option<&str>,
    input: &TextInput,
    matches_len: usize,
    selected: usize,
    is_focused: bool,
) -> Option<(u16, u16, CursorShape)> {
    let split_rect = snap
        .splits
        .iter()
        .find(|s| &s.id == split_id)
        .map(|s| s.rect)
        .unwrap_or_else(|| config.layout_rects(area.width, area.height).1);
    let pill_y = split_rect.y.min(area.height.saturating_sub(1));
    let split_right = split_rect.right().min(area.width);
    let split_w = split_right.saturating_sub(split_rect.x);
    if split_w == 0 {
        return None;
    }
    let (pill_x, pill_w) = if split_w >= 30 {
        let pw = (split_w * 3 / 5).clamp(28, 46).min(split_w.saturating_sub(2));
        let px = split_right
            .saturating_sub(pw.saturating_add(1))
            .max(split_rect.x);
        (px, pw)
    } else {
        (split_rect.x, split_w)
    };
    let pill_right = pill_x.saturating_add(pill_w).min(split_right);
    let actual_w = pill_right.saturating_sub(pill_x);
    let pill_rect = Rect::new(pill_x, pill_y, actual_w, 1);
    hits.search_pill_rects.push((split_id.clone(), pill_rect));
    if is_focused {
        hits.search_pill_rect = Some(pill_rect);
    }
    draw_search_pill_box(
        back,
        area,
        pill_rect,
        split_rect.x,
        theme,
        glyphs,
        prefix_sym,
        scope_badge,
        mode,
        error,
        input,
        matches_len,
        selected,
        is_focused,
    )
}

#[allow(clippy::too_many_arguments)]
fn draw_search_pill_box(
    back: &mut Buffer,
    area: RatatuiRect,
    pill_rect: Rect,
    min_cursor_x: u16,
    theme: &Theme,
    glyphs: &Glyphs,
    prefix_sym: &str,
    scope_badge: Option<&str>,
    mode: SearchMode,
    error: Option<&str>,
    input: &TextInput,
    matches_len: usize,
    selected: usize,
    is_focused: bool,
) -> Option<(u16, u16, CursorShape)> {
    let pill_x = pill_rect.x;
    let pill_y = pill_rect.y;
    let pill_w = pill_rect.width;
    let actual_w = pill_rect.width;
    let pill_right = pill_x.saturating_add(actual_w);
    let sel = selected.min(matches_len.saturating_sub(1));
    let bg = theme_color(theme.overlay_bg);
    let text_fg = if is_focused {
        theme_color(theme.fg)
    } else {
        theme_color(theme.fg_muted)
    };
    let notch_fg = if is_focused {
        theme_color(theme.accent)
    } else {
        theme_color(theme.border_inactive)
    };
    let use_caps = !glyphs.pill_l.is_empty() && theme.overlay_bg != ThemeColor::Reset && actual_w >= 6;
    let (inner_left, inner_right) = if use_caps {
        let cap_st = Style::default().fg(bg).bg(RColor::Reset);
        put_str(back, pill_x, pill_y, glyphs.pill_l, cap_st, pill_right);
        let il = pill_x.saturating_add(1);
        let ir = pill_right.saturating_sub(1);
        fill_row(
            back,
            il,
            pill_y,
            ir.saturating_sub(il),
            Style::default().bg(bg).fg(text_fg),
        );
        put_str(back, ir, pill_y, glyphs.pill_r, cap_st, pill_right);
        (il, ir)
    } else {
        fill_row(
            back,
            pill_x,
            pill_y,
            actual_w,
            Style::default().bg(bg).fg(text_fg),
        );
        (pill_x, pill_right)
    };

    let adaptive = theme.overlay_bg == ThemeColor::Reset;
    let mut cx_left = put_str_end(
        back,
        inner_left,
        pill_y,
        glyphs.notch,
        Style::default()
            .fg(notch_fg)
            .bg(bg)
            .add_modifier(Modifier::BOLD),
        inner_right,
    );
    cx_left = put_str_end(
        back,
        cx_left,
        pill_y,
        &format!(" {prefix_sym} "),
        Style::default().fg(theme_color(theme.fg_muted)).bg(bg),
        inner_right,
    );
    let badge_label = match (scope_badge, mode.short_badge()) {
        (Some(scope), Some(m)) => Some(format!("{scope} · {m}")),
        (Some(scope), None) => Some(scope.to_string()),
        (None, Some(m)) => Some(m.to_string()),
        (None, None) => None,
    };
    if let Some(badge) = badge_label {
        cx_left = put_str_end(
            back,
            cx_left,
            pill_y,
            &format!("[{badge}] "),
            Style::default()
                .fg(theme_color(if is_focused {
                    theme.info
                } else {
                    theme.fg_subtle
                }))
                .bg(bg)
                .add_modifier(Modifier::BOLD),
            inner_right,
        );
    }

    let (count_str, count_style) = if error.is_some() {
        (
            "ERR".to_string(),
            Style::default()
                .fg(theme_color(theme.danger))
                .bg(bg)
                .add_modifier(Modifier::BOLD),
        )
    } else if matches_len == 0 {
        let st = if input.is_empty() && matches!(mode, SearchMode::Plain | SearchMode::Regex) {
            Style::default().fg(theme_color(theme.fg_subtle)).bg(bg)
        } else {
            Style::default()
                .fg(theme_color(theme.danger))
                .bg(bg)
                .add_modifier(Modifier::BOLD)
        };
        ("0/0".to_string(), st)
    } else {
        (
            format!("{}/{}", sel + 1, matches_len),
            Style::default()
                .fg(theme_color(theme.fg_muted))
                .bg(bg)
                .add_modifier(Modifier::BOLD),
        )
    };

    let mut right_spans: Vec<(String, Style)> = vec![(format!(" {count_str} "), count_style)];
    if pill_w >= 34 {
        right_spans.push((
            format!("{} {} ", glyphs.enter, glyphs.shift_enter),
            Style::default().fg(theme_color(theme.fg_subtle)).bg(bg),
        ));
    }
    if adaptive {
        right_spans.push((
            glyphs.sep.to_string(),
            Style::default().fg(theme_color(theme.overlay_border)).bg(bg),
        ));
    }
    let rw = spans_width(&right_spans);
    let right_start = if inner_right.saturating_sub(cx_left) > rw + 3 {
        let rx = inner_right - rw;
        put_spans(back, rx, pill_y, &right_spans, inner_right);
        rx
    } else {
        inner_right
    };

    let q_max = right_start.saturating_sub(1).max(cx_left).min(inner_right);
    let avail_cols = q_max.saturating_sub(cx_left).max(1) as usize;
    let (visible, cursor_col) = input.visible_window(avail_cols);
    if input.is_empty() {
        let placeholder = match mode {
            SearchMode::Plain => "Find…",
            SearchMode::Regex => "Regex…",
            SearchMode::Preset(_) => "Filter…",
        };
        put_str(
            back,
            cx_left,
            pill_y,
            placeholder,
            Style::default()
                .fg(theme_color(theme.fg_subtle))
                .bg(bg)
                .add_modifier(Modifier::ITALIC),
            q_max,
        );
    } else {
        put_str(
            back,
            cx_left,
            pill_y,
            &visible,
            Style::default().fg(text_fg).bg(bg),
            q_max,
        );
    }

    if !is_focused {
        return None;
    }
    let cx = cx_left
        .saturating_add(cursor_col)
        .min(q_max.saturating_sub(1).max(cx_left))
        .min(area.width.saturating_sub(1))
        .max(min_cursor_x);
    Some((cx, pill_y, CursorShape::Beam))
}

fn rgb_luma(c: Rgb) -> u16 {
    (c.0 as u16 * 54 + c.1 as u16 * 183 + c.2 as u16 * 19) / 256
}

fn is_low_contrast_indexed(idx: u8, is_light: bool) -> bool {
    if is_light {
        matches!(idx, 7 | 15 | 248..=255)
    } else {
        matches!(idx, 0 | 8 | 232..=244)
    }
}

fn apply_inactive_dim(mut style: Style, already_dim: bool, theme: &Theme) -> Style {
    if already_dim {
        return style;
    }

    if style.add_modifier.contains(Modifier::REVERSED) {
        if style.fg.is_none() && style.bg.is_none() {
            return style.add_modifier(Modifier::DIM);
        }
        if let Some(base) = theme.scrim_base {
            if let Some(RColor::Rgb(r, g, b)) = style.fg {
                let d = blend_rgb(Rgb(r, g, b), base, 36);
                style = style.fg(RColor::Rgb(d.0, d.1, d.2));
            }
            if let Some(RColor::Rgb(r, g, b)) = style.bg {
                let d = blend_rgb(Rgb(r, g, b), base, 36);
                style = style.bg(RColor::Rgb(d.0, d.1, d.2));
            }
        }
        return style;
    }

    match style.fg {
        Some(RColor::Rgb(r, g, b)) => {
            if let Some(base) = theme.scrim_base {
                let src_fg = Rgb(r, g, b);
                match style.bg {
                    Some(RColor::Rgb(br, bg_g, bb)) => {
                        let src_bg = Rgb(br, bg_g, bb);
                        let new_fg = blend_rgb(src_fg, base, 48);
                        let new_bg = blend_rgb(src_bg, base, 48);
                        if rgb_luma(new_fg).abs_diff(rgb_luma(new_bg)) >= 36 {
                            style = style
                                .fg(RColor::Rgb(new_fg.0, new_fg.1, new_fg.2))
                                .bg(RColor::Rgb(new_bg.0, new_bg.1, new_bg.2));
                        }
                    }
                    None => {
                        let new_fg = blend_rgb(src_fg, base, 56);
                        if rgb_luma(new_fg).abs_diff(rgb_luma(base)) >= 52 {
                            style = style.fg(RColor::Rgb(new_fg.0, new_fg.1, new_fg.2));
                        }
                    }
                    Some(_) => {}
                }
            } else if style.bg.is_none() {
                style = style.add_modifier(Modifier::DIM);
            }
        }
        Some(RColor::Indexed(i)) => {
            if style.bg.is_none() && !is_low_contrast_indexed(i, theme.is_light) {
                style = style.add_modifier(Modifier::DIM);
            }
        }
        Some(_) => {}
        None => match style.bg {
            None => {
                style = style.add_modifier(Modifier::DIM);
            }
            Some(RColor::Rgb(br, bg_g, bb)) => {
                if let Some(base) = theme.scrim_base {
                    let new_bg = blend_rgb(Rgb(br, bg_g, bb), base, 40);
                    style = style.bg(RColor::Rgb(new_bg.0, new_bg.1, new_bg.2));
                }
            }
            Some(_) => {}
        },
    }
    style
}

#[allow(clippy::too_many_arguments)]
fn draw_split_grid(
    back: &mut Buffer,
    rect: termul_core::Rect,
    grid: &SplitGrid,
    selection: Option<&SelectionOverlay>,
    search: Option<(&[SearchHit], Option<usize>)>,
    scrollback_cursor: Option<(u16, u16)>,
    dim_inactive: bool,
    theme: &Theme,
) {
    let rows = rect.height.min(grid.rows);
    let cols = rect.width.min(grid.cols);

    for r in 0..rows {
        let cell_line_offset = r as i64 - grid.display_offset as i64;
        // Slice hits for this row once via binary search (O(log N)) instead of scanning all hits per cell.
        let row_hits: Option<(&[SearchHit], Option<usize>)> = search.map(|(hits, active_idx)| {
            let start = hits.partition_point(|h| (h.line_offset as i64) < cell_line_offset);
            let mut end = start;
            while end < hits.len() && (hits[end].line_offset as i64) == cell_line_offset {
                end += 1;
            }
            let local_active =
                active_idx.and_then(|ai| (ai >= start && ai < end).then(|| ai - start));
            (&hits[start..end], local_active)
        });
        let mut prev_was_wide = false;
        for c in 0..cols {
            let gcell = &grid.cells[r as usize * grid.cols as usize + c as usize];
            let bx = rect.x.saturating_add(c);
            let by = rect.y.saturating_add(r);

            let is_sb_cursor = scrollback_cursor == Some((c, r));
            let is_selected =
                selection.is_some_and(|sel| cell_in_selection(c, cell_line_offset, sel))
                    || (gcell.flags & FLAG_SELECTED) != 0;
            let search_match = row_hits.and_then(|(rh, local_active)| {
                let mut any_match = false;
                for (idx, hit) in rh.iter().enumerate() {
                    if c >= hit.start_col && c < hit.end_col {
                        if local_active == Some(idx) {
                            return Some(true);
                        }
                        any_match = true;
                    }
                }
                any_match.then_some(false)
            });

            if (gcell.flags & FLAG_WIDE_CHAR_SPACER) != 0 && prev_was_wide {
                if let Some(cell) = back.cell_mut((bx, by)) {
                    cell.set_symbol(" ");
                    cell.set_skip(true);
                }
                prev_was_wide = false;
                continue;
            }

            let mut style = Style::default();
            if is_sb_cursor {
                if theme.accent_fg != ThemeColor::Reset {
                    style = style
                        .fg(theme_color(theme.accent_fg))
                        .bg(theme_color(theme.accent));
                } else {
                    style = style.add_modifier(Modifier::REVERSED);
                }
            } else if is_selected {
                style = style
                    .fg(theme_color(theme.selection_fg))
                    .bg(theme_color(theme.selection_bg));
            } else if let Some(is_active_hit) = search_match {
                if is_active_hit {
                    style = style
                        .fg(theme_color(theme.accent_fg))
                        .bg(theme_color(theme.accent))
                        .add_modifier(Modifier::BOLD);
                } else {
                    style = style
                        .fg(theme_color(theme.search_match_fg))
                        .bg(theme_color(theme.search_match_bg));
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

            if dim_inactive && !is_selected && !is_sb_cursor && search_match.is_none() {
                style = apply_inactive_dim(style, (gcell.flags & FLAG_DIM) != 0, theme);
            }

            // Sanitize control / zero-width chars, and never emit a width-2 glyph at the final
            // column of a split (which would overwrite the split border or wrap the terminal).
            let raw_ch = if (gcell.flags & FLAG_WIDE_CHAR_SPACER) != 0
                || gcell.ch == '\0'
                || gcell.ch.is_control()
            {
                ' '
            } else {
                gcell.ch
            };
            let cw = if raw_ch.is_ascii() {
                1
            } else {
                unicode_width::UnicodeWidthChar::width(raw_ch).unwrap_or(0)
            };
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
                prev_was_wide = true;
            } else {
                prev_was_wide = false;
            }
        }
    }
}

fn cell_in_selection(col: u16, line: i64, sel: &SelectionOverlay) -> bool {
    let (sr, sc, er, ec) = if (sel.start_row, sel.start_col) <= (sel.end_row, sel.end_col) {
        (sel.start_row as i64, sel.start_col, sel.end_row as i64, sel.end_col)
    } else {
        (sel.end_row as i64, sel.end_col, sel.start_row as i64, sel.start_col)
    };
    if line < sr || line > er {
        return false;
    }
    if sr == er {
        return col >= sc && col <= ec;
    }
    if line == sr {
        col >= sc
    } else if line == er {
        col <= ec
    } else {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use termul_core::PaddingConfig;

    #[test]
    fn overlay_window_slice_keeps_selected_visible() {
        assert_eq!(window_slice(3, 1, 10), (0, 3));
        assert_eq!(window_slice(20, 0, 5), (0, 5));
        assert_eq!(window_slice(20, 10, 5), (8, 13));
        assert_eq!(window_slice(20, 19, 5), (15, 20));
    }

    #[test]
    fn search_match_highlights_cells() {
        let theme = Theme::obsidian();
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
            matched_text: "ell".into(),
        }];
        let mut back = Buffer::empty(RatatuiRect::new(0, 0, 10, 2));
        draw_split_grid(&mut back, rect, &grid, None, Some((&hits, Some(0))), None, false, &theme);

        // Matched cell (col 2, row 0) uses active search highlight
        let matched = back.cell((2, 0)).unwrap();
        assert_eq!(matched.bg, theme_color(theme.accent));
        // Unmatched cell (col 0, row 0) keeps default bg
        let unmatched = back.cell((0, 0)).unwrap();
        assert_ne!(unmatched.bg, theme_color(theme.accent));
    }

    #[test]
    fn selection_overlay_tracks_scrolled_grid_lines() {
        let sel = SelectionOverlay {
            split_id: SplitId::from("s1"),
            start_col: 4,
            start_row: -5,
            end_col: 10,
            end_row: 2,
        };
        assert!(!cell_in_selection(3, -5, &sel));
        assert!(cell_in_selection(4, -5, &sel));
        assert!(cell_in_selection(0, -3, &sel));
        assert!(cell_in_selection(79, 0, &sel));
        assert!(cell_in_selection(10, 2, &sel));
        assert!(!cell_in_selection(11, 2, &sel));
        assert!(!cell_in_selection(0, 3, &sel));

        let reversed = SelectionOverlay {
            split_id: SplitId::from("s1"),
            start_col: 10,
            start_row: 2,
            end_col: 4,
            end_row: -5,
        };
        assert!(cell_in_selection(4, -5, &reversed));
        assert!(!cell_in_selection(3, -5, &reversed));
        assert!(cell_in_selection(0, -1, &reversed));
        assert!(cell_in_selection(10, 2, &reversed));
        assert!(!cell_in_selection(11, 2, &reversed));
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
                tabs: Vec::new(),
            }],
            active_tab: TabId::from("t1"),
            tabs: vec![TabSummary {
                id: TabId::from("t1"),
                title: "shell".into(),
                pinned: false,
                is_favorite: false,
                split_count: 1,
                is_active: true,
                preview: None,
            }],
            focused_split: SplitId::from("s1"),
            zoomed: false,
            sync_typing: false,
            splits: vec![SplitLayoutInfo {
                id: SplitId::from("s1"),
                rect: termul_core::Rect::new(0, 1, 20, 4),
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
                split_count: 1,
                preview: None,
            }],
            favorites: vec![],
            ssh_hosts: vec![],
            recent_tabs: vec![],
        }
    }

    #[test]
    fn utf8_multibyte_notification_truncation_never_panics() {
        let mut r = Renderer::new(12, 5);
        let cfg = Config::default();
        let snap = test_snapshot();
        // Multi-byte UTF-8 chars (em-dash, stars, emoji, CJK) exceeding narrow terminal width
        let notice = "★ Tab ‘日本語🚀’ — archived successfully!";
        let _ = r.compose_frame(12, 5, &cfg, Some(&snap), &OverlayState::None, false, None, None, Some(notice));
        let _ = r.compose_frame(4, 2, &cfg, Some(&snap), &OverlayState::None, false, None, None, Some(notice));
        let _ = r.compose_frame(1, 1, &cfg, Some(&snap), &OverlayState::None, false, None, None, Some(notice));
    }

    #[test]
    fn tiny_terminal_overlays_never_underflow_or_panic() {
        let cfg = Config::default();
        let snap = test_snapshot();
        let overlays = vec![
            OverlayState::None,
            OverlayState::PinnedCloseConfirm,
            OverlayState::PasteConfirm {
                split_id: SplitId::from("s1"),
                text: "echo 日本語🚀\n\x1b[31mnext line\r\nthird\nfourth\nfifth\nsixth\n".into(),
                scroll: 0,
            },
            OverlayState::GlobalSearch {
                query: "err".into(),
                hits: vec![termul_proto::GlobalSearchHit {
                    window_id: termul_core::WindowId::from("w1"),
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
                    end_col: 3,
                    preview: "error: something broke".into(),
                    matched_text: "err".into(),
                }],
                selected: 0,
                loading: false,
            },
            OverlayState::DeleteWindowConfirm {
                window_id: termul_core::WindowId::from("w1"),
                window_name: "work".into(),
            },
            OverlayState::SetupKeysConfirm {
                terminal: crate::setup_keys::TerminalKind::Alacritty,
                config_path: std::path::PathBuf::from("/tmp/alacritty.toml"),
                missing: vec!["Shift+Enter", "Cmd+P"],
                file_exists: true,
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
            OverlayState::RecentTabSwitcher {
                selected: 99, // intentionally OOB
                hold_cycling: false,
            },
            OverlayState::SshPicker {
                query: "".into(),
                selected: 99,
            },
            OverlayState::FavoriteManager {
                query: "".into(),
                selected: 99,
            },
            OverlayState::Settings { selected: 8 },
            OverlayState::CommandPalette {
                query: "new".into(),
                selected: 99,
            },
            OverlayState::ArchiveDrawer {
                query: "".into(),
                selected: 99,
            },
            OverlayState::WindowSwitcher {
                query: TextInput::default(),
                selected: 99,
            },
            OverlayState::MoveTabPicker {
                query: TextInput::default(),
                selected: 99,
            },
            OverlayState::PanePicker {
                mode: PaneTransferMode::Join,
                query: "sh".into(),
                selected: 99,
                axis: Axis::Horizontal,
            },
            OverlayState::PathPicker {
                split_id: SplitId::from("s1"),
                query: "rs".into(),
                items: vec![termul_proto::ExtractedItem {
                    kind: ExtractedItemKind::FilePath,
                    display: "src/main.rs:10".into(),
                    target: "/tmp/src/main.rs".into(),
                    line: Some(10),
                    exists: true,
                    context: "fn main()".into(),
                }],
                selected: 99,
                loading: false,
            },
            OverlayState::KeyBindings {
                query: "scroll".into(),
                selected: 99,
            },
            OverlayState::VisibleScreenSearch {
                tab_id: TabId::from("t1"),
                query: "err".into(),
                mode: SearchMode::Regex,
                results: vec![],
                selected: 5,
                error: Some("invalid".into()),
                return_to_scrollback: None,
            },
            OverlayState::Scrollback(Box::new(ScrollbackState::new(SplitId::from("s1")))),
            OverlayState::Scrollback(Box::new(ScrollbackState {
                split_id: SplitId::from("s1"),
                selection: Some(ScrollbackSelectionKind::Line),
                search_input_active: true,
                search_dir: Some(ScrollbackSearchDir::Backward),
                search_query: "err".into(),
                ..Default::default()
            })),
        ];

        for &(w, h) in &[(1u16, 1u16), (2, 2), (10, 3), (12, 4), (20, 5)] {
            let mut r = Renderer::new(w, h);
            for ov in &overlays {
                let (_, cursor) = r.compose_frame(w, h, &cfg, Some(&snap), ov, true, None, None, Some("hi"));
                if let Some((cx, cy, _)) = cursor {
                    assert!(cx < w, "cursor x {cx} out of bounds for width {w}");
                    assert!(cy < h, "cursor y {cy} out of bounds for height {h}");
                }
            }
        }
    }

    #[test]
    fn wide_char_at_split_edge_and_scroll_badge_clamp_and_put_str_cleanup() {
        let theme = Theme::obsidian();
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
            None,
            false,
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
            2000,
            true,
        );
        r.compose_frame(30, 5, &Config::default(), Some(&snap), &OverlayState::None, false, None, None, None);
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
                tabs: Vec::new(),
            }],
            tabs: vec![
                TabSummary {
                    id: TabId::from("t1"),
                    title: "shell".into(),
                    pinned: true,
                    is_favorite: false,
                    split_count: 1,
                    is_active: true,
                    preview: None,
                },
                TabSummary {
                    id: TabId::from("t2"),
                    title: "logs".into(),
                    pinned: false,
                    is_favorite: true,
                    split_count: 2,
                    is_active: false,
                    preview: None,
                },
            ],
            active_tab: TabId::from("t1"),
            splits: Vec::new(),
            borders: Vec::new(),
            focused_split: SplitId::from("s1"),
            zoomed: false,
            sync_typing: false,
            focused_ssh: None,
            archive_count: 3,
            archived_tabs: Vec::new(),
            favorites: Vec::new(),
            ssh_hosts: Vec::new(),
            recent_tabs: Vec::new(),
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
            let (bar_rect, content_rect) = cfg.layout_rects(100, 30);
            snap.splits = vec![SplitLayoutInfo {
                id: SplitId::from("s1"),
                rect: content_rect,
                focused: true,
                cwd: "/tmp".into(),
                process_name: "zsh".into(),
                ssh: None,
                pending_reconnect_cmd: None,
                mouse_mode: termul_proto::MouseMode::None,
                pane_title: None,
            }];

            let mut r = Renderer::new(100, 30);
            let (hits, _) = r.compose_frame(
                100,
                30,
                &cfg,
                Some(&snap),
                &OverlayState::None,
                true,
                None,
                None,
                Some("saved"),
            );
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
            let _ = r_tiny.compose_frame(
                12,
                6,
                &cfg,
                Some(&snap),
                &OverlayState::None,
                false,
                None,
                None,
                None,
            );
            let mut r_one = Renderer::new(1, 1);
            let _ = r_one.compose_frame(
                1,
                1,
                &cfg,
                Some(&snap),
                &OverlayState::None,
                false,
                None,
                None,
                None,
            );
        }

        // Settings modal sets clickable row & config button rects; tab drag renders insertion indicator
        let mut r_settings = Renderer::new(100, 30);
        let (settings_hits, _) = r_settings.compose_frame(
            100,
            30,
            &Config::default(),
            Some(&snap),
            &OverlayState::Settings {
                selected: SETTINGS_ROW_COUNT - 1,
            },
            false,
            None,
            None,
            None,
        );
        assert_eq!(settings_hits.settings_row_rects.len(), SETTINGS_ROW_COUNT);
        assert!(settings_hits.settings_config_btn_rect.is_some());

        let drag_ov = TabDragOverlay {
            dragged_tab: TabId::from("t1"),
            target_index: Some(1),
        };
        let _ = r_settings.compose_frame(
            100,
            30,
            &Config::default(),
            Some(&snap),
            &OverlayState::None,
            false,
            None,
            Some(&drag_ov),
            None,
        );
        let left_cfg = Config {
            tab_bar_position: TabBarPosition::Left,
            ..Default::default()
        };
        let _ = r_settings.compose_frame(
            100,
            30,
            &left_cfg,
            Some(&snap),
            &OverlayState::None,
            false,
            None,
            Some(&drag_ov),
            None,
        );
    }

    #[test]
    fn horizontal_tab_overflow_keeps_active_tab_visible() {
        use termul_proto::TabSummary;
        let mut snap = test_snapshot();
        snap.tabs = (0..12)
            .map(|i| TabSummary {
                id: TabId::from(format!("t{i}")),
                title: format!("service-{i:02}"),
                pinned: i == 0,
                is_favorite: false,
                split_count: 1,
                is_active: i == 6,
                preview: None,
            })
            .collect();
        snap.active_tab = TabId::from("t6");

        let mut r = Renderer::new(72, 12);
        let (hits, _) = r.compose_frame(
            72,
            12,
            &Config::default(),
            Some(&snap),
            &OverlayState::None,
            false,
            None,
            None,
            None,
        );
        assert!(
            hits.tab_rects.iter().any(|(id, _)| id == &TabId::from("t6")),
            "active tab t6 must stay visible when horizontal tabs overflow"
        );
        let bar_text: String = (0..72)
            .map(|x| r.back.cell((x, hits.tab_bar_rect.y)).unwrap().symbol().to_string())
            .collect();
        assert!(bar_text.contains('‹') || bar_text.contains('<'), "bar_text={bar_text:?}");
        assert!(bar_text.contains('+'), "bar_text={bar_text:?}");
    }

    #[test]
    fn backdrop_scrim_and_inactive_split_dimming_and_directional_borders() {
        use termul_core::{BorderSegment, Rect};
        use termul_proto::{MouseMode, SplitLayoutInfo};

        let mut snap = test_snapshot();
        snap.splits = vec![
            SplitLayoutInfo {
                id: SplitId::from("s1"),
                rect: Rect::new(0, 0, 19, 10),
                focused: false,
                cwd: "/tmp".into(),
                process_name: "zsh".into(),
                ssh: None,
                pending_reconnect_cmd: None,
                mouse_mode: MouseMode::None,
                pane_title: None,
            },
            SplitLayoutInfo {
                id: SplitId::from("s2"),
                rect: Rect::new(20, 0, 20, 10),
                focused: true,
                cwd: "/tmp".into(),
                process_name: "cargo".into(),
                ssh: None,
                pending_reconnect_cmd: None,
                mouse_mode: MouseMode::None,
                pane_title: None,
            },
        ];
        snap.borders = vec![BorderSegment {
            axis: Axis::Horizontal,
            x: 19,
            y: 0,
            len: 10,
            branch_path: vec![],
            parent_rect: Rect::new(0, 0, 40, 10),
        }];

        let mut r = Renderer::new(40, 11);
        seed_lines(&mut r, &SplitId::from("s1"), 19, 10, &["inactive"]);
        seed_lines(&mut r, &SplitId::from("s2"), 20, 10, &["focused"]);

        let cfg = Config {
            padding: PaddingConfig::ZERO,
            ..Default::default()
        };
        r.compose_frame(
            40,
            11,
            &cfg,
            Some(&snap),
            &OverlayState::None,
            false,
            None,
            None,
            None,
        );
        assert!(r.back.cell((0, 0)).unwrap().modifier.contains(Modifier::DIM));
        assert!(!r.back.cell((20, 0)).unwrap().modifier.contains(Modifier::DIM));
        // Directional tick pointing right into focused split s2 on border col 19
        let border_col: String = (0..10)
            .map(|y| r.back.cell((19, y)).unwrap().symbol().to_string())
            .collect();
        assert!(border_col.contains('▸'), "expected focus tick in {border_col:?}");

        // ASCII borders use | and >
        let ascii_cfg = Config {
            nerd_fonts: NerdFontsMode::False,
            ..Default::default()
        };
        r.compose_frame(
            40,
            11,
            &ascii_cfg,
            Some(&snap),
            &OverlayState::None,
            false,
            None,
            None,
            None,
        );
        let ascii_border: String = (0..10)
            .map(|y| r.back.cell((19, y)).unwrap().symbol().to_string())
            .collect();
        assert!(ascii_border.contains('|'));
        assert!(ascii_border.contains('>'));

        // Modal backdrop scrim dims underlying cells outside modal across obsidian, paper, terminal
        for theme_name in ["obsidian", "paper", "terminal"] {
            let tcfg = Config {
                theme: theme_name.to_string(),
                ..Default::default()
            };
            r.compose_frame(
                40,
                11,
                &tcfg,
                Some(&snap),
                &OverlayState::CommandPalette {
                    query: TextInput::default(),
                    selected: 0,
                },
                false,
                None,
                None,
                None,
            );
            assert!(
                r.back.cell((0, 0)).unwrap().modifier.contains(Modifier::DIM),
                "expected backdrop scrim DIM on {theme_name}"
            );
        }
    }

    #[test]
    fn floating_scrollback_search_stays_at_top_right_of_split() {
        let mut r = Renderer::new(80, 20);
        let mut snap = test_snapshot();
        snap.splits[0].rect = termul_core::Rect::new(0, 0, 80, 19);
        let mut searches = HashMap::new();
        searches.insert(
            SplitId::from("s1"),
            SplitSearchState {
                query: "err".into(),
                mode: SearchMode::Plain,
                matches: vec![],
                selected: 0,
                error: None,
            },
        );
        let glyphs = Glyphs::resolve(Config::default().nerd_fonts);
        let (_, cursor) = r.compose_frame_with_glyphs_and_searches(
            80,
            20,
            &Config::default(),
            Some(&snap),
            &OverlayState::None,
            &searches,
            false,
            None,
            None,
            None,
            &glyphs,
        );
        let (cx, cy, _) = cursor.expect("search cursor");
        assert_eq!(cy, 0, "floating Find pill must anchor on split row 0");
        assert!(cx > 25, "floating Find pill must sit near top-right of split");
    }

    #[test]
    fn scrollback_mode_renders_badge_cursor_selection_and_search_pill() {
        let theme = Theme::obsidian();
        let cfg = Config {
            padding: PaddingConfig::ZERO,
            ..Default::default()
        };
        let mut snap = test_snapshot();
        snap.splits[0].rect = termul_core::Rect::new(0, 0, 80, 19);

        let mut r = Renderer::new(80, 20);
        let cells = vec![
            DirtyCell {
                col: 0,
                row: 1,
                ch: 'A',
                fg: CellColor::Default,
                bg: CellColor::Default,
                flags: 0,
            },
            DirtyCell {
                col: 1,
                row: 1,
                ch: 'B',
                fg: CellColor::Default,
                bg: CellColor::Default,
                flags: FLAG_SELECTED,
            },
            DirtyCell {
                col: 2,
                row: 1,
                ch: 'C',
                fg: CellColor::Default,
                bg: CellColor::Default,
                flags: FLAG_SELECTED,
            },
        ];
        r.apply_grid_damage(
            SplitId::from("s1"),
            80,
            19,
            CursorState {
                col: 1,
                row: 1,
                shape: CursorShape::Block,
                visible: true,
            },
            &cells,
            12,
            100,
            true,
        );

        let sb = ScrollbackState::new(SplitId::from("s1"));
        r.compose_frame(
            80,
            20,
            &cfg,
            Some(&snap),
            &OverlayState::Scrollback(Box::new(sb)),
            false,
            None,
            None,
            None,
        );
        let top_row: String = (0..80)
            .map(|x| r.back.cell((x, 0)).unwrap().symbol().to_string())
            .collect();
        assert!(
            top_row.contains("SCROLL 12/100"),
            "expected SCROLL 12/100 badge in {top_row:?}"
        );
        let bar_row: String = (0..80)
            .map(|x| r.back.cell((x, 19)).unwrap().symbol().to_string())
            .collect();
        assert!(bar_row.contains("SCROLL"), "expected SCROLL in bar {bar_row:?}");
        // Scrollback cursor cell (col 1, row 1) gets accent bg; selected cell (col 2, row 1) gets selection_bg
        assert_eq!(r.back.cell((1, 1)).unwrap().bg, theme_color(theme.accent));
        assert_eq!(
            r.back.cell((2, 1)).unwrap().bg,
            theme_color(theme.selection_bg)
        );

        // Visual mode + inline backward `?` search pill
        let sb_vis = ScrollbackState {
            split_id: SplitId::from("s1"),
            selection: Some(ScrollbackSelectionKind::Char),
            search_input_active: true,
            search_dir: Some(ScrollbackSearchDir::Backward),
            search_query: "foo".into(),
            ..Default::default()
        };
        let (_, search_cursor) = r.compose_frame(
            80,
            20,
            &cfg,
            Some(&snap),
            &OverlayState::Scrollback(Box::new(sb_vis)),
            false,
            None,
            None,
            None,
        );
        let top_row2: String = (0..80)
            .map(|x| r.back.cell((x, 0)).unwrap().symbol().to_string())
            .collect();
        assert!(top_row2.contains("? "), "expected ? search prefix in {top_row2:?}");
        assert!(top_row2.contains("foo"), "expected query in {top_row2:?}");
        let bar_row2: String = (0..80)
            .map(|x| r.back.cell((x, 19)).unwrap().symbol().to_string())
            .collect();
        assert!(bar_row2.contains("VISUAL"), "expected VISUAL in bar {bar_row2:?}");
        let (cx, cy, _) = search_cursor.expect("inline search cursor");
        assert_eq!(cy, 0);
        assert!(cx > 25);
    }

    #[test]
    fn rounded_status_bar_and_pinned_tab_separation() {
        use termul_proto::TabSummary;
        let theme = Theme::obsidian();
        let cfg = Config::default();
        let g_nerd = Glyphs::for_tier(GlyphTier::Nerd);
        let mut snap = test_snapshot();
        snap.tabs = vec![
            TabSummary {
                id: TabId::from("p1"),
                title: "pinned-db".into(),
                pinned: true,
                is_favorite: false,
                split_count: 1,
                is_active: false,
                preview: None,
            },
            TabSummary {
                id: TabId::from("u1"),
                title: "work".into(),
                pinned: false,
                is_favorite: false,
                split_count: 1,
                is_active: true,
                preview: None,
            },
        ];

        let mut r = Renderer::new(100, 20);
        let (bar_rect, _) = cfg.layout_rects(100, 20);
        r.compose_frame_with_glyphs(
            100,
            20,
            &cfg,
            Some(&snap),
            &OverlayState::None,
            false,
            None,
            None,
            None,
            &g_nerd,
        );
        let bar_row: String = (0..100)
            .map(|x| r.back.cell((x, bar_rect.y)).unwrap().symbol().to_string())
            .collect();
        assert!(bar_row.contains('\u{e0b6}'), "expected left rounded cap in {bar_row:?}");
        assert!(bar_row.contains('\u{e0b4}'), "expected right rounded cap in {bar_row:?}");
        assert!(bar_row.contains('┃'), "expected pinned/unpinned separator in {bar_row:?}");
        assert_ne!(theme.tab_pinned_bg, theme.bar_bg);
        assert_eq!(
            r.back.cell((0, 0)).unwrap().bg,
            theme_color(theme.frame_bg)
        );
        assert_eq!(
            r.back.cell((0, 19)).unwrap().bg,
            theme_color(theme.frame_bg)
        );

        // Vertical Left sidebar draws rounded frame and PINNED/TABS headers
        let left_cfg = Config {
            tab_bar_position: TabBarPosition::Left,
            ..Default::default()
        };
        let (left_bar, _) = left_cfg.layout_rects(100, 20);
        let mut rv = Renderer::new(100, 20);
        rv.compose_frame_with_glyphs(
            100,
            20,
            &left_cfg,
            Some(&snap),
            &OverlayState::None,
            false,
            None,
            None,
            None,
            &g_nerd,
        );
        let top_side: String = (left_bar.x..left_bar.right())
            .map(|x| rv.back.cell((x, left_bar.y)).unwrap().symbol().to_string())
            .collect();
        let bot_side: String = (left_bar.x..left_bar.right())
            .map(|x| {
                rv.back
                    .cell((x, left_bar.bottom().saturating_sub(1)))
                    .unwrap()
                    .symbol()
                    .to_string()
            })
            .collect();
        assert!(top_side.starts_with('╭') && top_side.ends_with('╮'), "top={top_side:?}");
        assert!(bot_side.starts_with('╰') && bot_side.ends_with('╯'), "bot={bot_side:?}");
        assert_eq!(
            rv.back.cell((left_bar.x, left_bar.y)).unwrap().bg,
            theme_color(theme.frame_bg)
        );
        let side_plain = buffer_to_plain(&rv.back);
        assert!(side_plain.contains("PINNED"));
        assert!(side_plain.contains("TABS"));

        // KeyBindings overlay renders Keyboard Shortcuts title
        r.compose_frame_with_glyphs(
            100,
            24,
            &cfg,
            Some(&snap),
            &OverlayState::KeyBindings {
                query: TextInput::default(),
                selected: 0,
            },
            false,
            None,
            None,
            None,
            &g_nerd,
        );
        let kb_plain = buffer_to_plain(&r.back);
        assert!(kb_plain.contains("Keyboard Shortcuts"));
        assert!(kb_plain.contains("GENERAL & OVERLAYS"));

        // Mid-string cursor positioning inside TextPrompt
        let mut mid = TextInput::new("abcd");
        mid.move_left();
        mid.move_left();
        let (_, c_end) = r.compose_frame_with_glyphs(
            80,
            20,
            &cfg,
            Some(&snap),
            &OverlayState::TextPrompt {
                kind: PromptKind::CreateWindow,
                input: TextInput::new("abcd"),
            },
            false,
            None,
            None,
            None,
            &g_nerd,
        );
        let (_, c_mid) = r.compose_frame_with_glyphs(
            80,
            20,
            &cfg,
            Some(&snap),
            &OverlayState::TextPrompt {
                kind: PromptKind::CreateWindow,
                input: mid,
            },
            false,
            None,
            None,
            None,
            &g_nerd,
        );
        assert_eq!(c_end.unwrap().0 - c_mid.unwrap().0, 2);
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
            0,
            true,
        );
    }

    #[test]
    #[ignore]
    fn design_preview() {
        use termul_core::{BorderSegment, FavoriteId, Rect, WindowId};
        use termul_proto::{
            ArchivedTabSummary, FavoriteSummary, MouseMode, PreviewNode, SplitLayoutInfo,
            TabSummary, WindowSummary,
        };

        let sample_tree = PreviewNode::Branch {
            axis: Axis::Horizontal,
            ratio: 0.5,
            first: Box::new(PreviewNode::Leaf {
                label: "cargo".into(),
                cwd: "~/c2/src/termul".into(),
                ssh_alias: None,
                focused: false,
            }),
            second: Box::new(PreviewNode::Branch {
                axis: Axis::Vertical,
                ratio: 0.5,
                first: Box::new(PreviewNode::Leaf {
                    label: "prod-db".into(),
                    cwd: "/var/log".into(),
                    ssh_alias: Some("prod-db".into()),
                    focused: true,
                }),
                second: Box::new(PreviewNode::Leaf {
                    label: "staging-db".into(),
                    cwd: "/srv/app".into(),
                    ssh_alias: Some("staging-db".into()),
                    focused: false,
                }),
            }),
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
                    tabs: Vec::new(),
                },
                WindowSummary {
                    id: WindowId::from("w2"),
                    name: "ops".into(),
                    tab_count: 2,
                    is_current: false,
                    tabs: Vec::new(),
                },
                WindowSummary {
                    id: WindowId::from("w3"),
                    name: "playground".into(),
                    tab_count: 1,
                    is_current: false,
                    tabs: Vec::new(),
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
                    preview: None,
                },
                TabSummary {
                    id: TabId::from("t2"),
                    title: "db".into(),
                    pinned: true,
                    is_favorite: true,
                    split_count: 1,
                    is_active: false,
                    preview: None,
                },
                TabSummary {
                    id: TabId::from("t3"),
                    title: "termul · cargo".into(),
                    pinned: false,
                    is_favorite: false,
                    split_count: 3,
                    is_active: true,
                    preview: Some(sample_tree.clone()),
                },
                TabSummary {
                    id: TabId::from("t4"),
                    title: "logs".into(),
                    pinned: false,
                    is_favorite: false,
                    split_count: 1,
                    is_active: false,
                    preview: None,
                },
                TabSummary {
                    id: TabId::from("t5"),
                    title: "notes".into(),
                    pinned: false,
                    is_favorite: false,
                    split_count: 1,
                    is_active: false,
                    preview: None,
                },
            ],
            focused_split: SplitId::from("sb"),
            zoomed: false,
            sync_typing: false,
            splits: vec![
                SplitLayoutInfo {
                    id: SplitId::from("sa"),
                    rect: Rect::new(0, 0, 55, 29),
                    focused: false,
                    cwd: "~/c2/src/termul".into(),
                    process_name: "cargo".into(),
                    ssh: None,
                    pending_reconnect_cmd: None,
                    mouse_mode: MouseMode::None,
                pane_title: None,
                },
                SplitLayoutInfo {
                    id: SplitId::from("sb"),
                    rect: Rect::new(56, 0, 54, 14),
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
                pane_title: None,
                },
                SplitLayoutInfo {
                    id: SplitId::from("sc"),
                    rect: Rect::new(56, 15, 54, 14),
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
                pane_title: None,
                },
            ],
            borders: vec![
                BorderSegment {
                    axis: Axis::Horizontal,
                    x: 55,
                    y: 0,
                    len: 29,
                    branch_path: vec![],
                    parent_rect: Rect::new(0, 0, 110, 29),
                },
                BorderSegment {
                    axis: Axis::Vertical,
                    x: 56,
                    y: 14,
                    len: 54,
                    branch_path: vec![true],
                    parent_rect: Rect::new(56, 0, 54, 29),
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
                split_count: 2,
                preview: Some(sample_tree.clone()),
            }],
            favorites: vec![
                FavoriteSummary {
                    id: FavoriteId::from("f1"),
                    name: "api-stack".into(),
                    split_count: 3,
                    preview: Some(sample_tree.clone()),
                },
                FavoriteSummary {
                    id: FavoriteId::from("f2"),
                    name: "prod-triage".into(),
                    split_count: 2,
                    preview: Some(sample_tree),
                },
            ],
            ssh_hosts: vec!["prod-api".into(), "staging-db".into()],
            recent_tabs: vec![],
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

        // 1. Signature obsidian default (Unicode & Nerd)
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
            None,
            &g_unicode,
        );
        record("1. obsidian (Unicode)", &r.back);

        r.compose_frame_with_glyphs(
            110,
            30,
            &cfg,
            Some(&snap),
            &OverlayState::None,
            false,
            None,
            None,
            None,
            &g_nerd,
        );
        record("2. obsidian (Nerd)", &r.back);

        // 2. terminal, paper, tokyo-night, catppuccin-mocha, rose-pine, minimal
        for theme_name in [
            "terminal",
            "paper",
            "tokyo-night",
            "catppuccin-mocha",
            "rose-pine",
            "minimal",
        ] {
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
                None,
                &g_unicode,
            );
            record(&format!("3. {theme_name} (Unicode)"), &r.back);
        }
        cfg.theme = "obsidian".to_string();

        // 3. RecentTabSwitcher in MRU order + BSP preview card
        r.compose_frame_with_glyphs(
            110,
            30,
            &cfg,
            Some(&snap),
            &OverlayState::RecentTabSwitcher {
                selected: 1,
                hold_cycling: true,
            },
            false,
            None,
            None,
            None,
            &g_unicode,
        );
        let plain_recent = buffer_to_plain(&r.back);
        assert!(plain_recent.contains("Recent Tabs"));
        assert!(!plain_recent.contains("Search tabs, favorites, archive"));
        assert!(!plain_recent.contains("FAVORITES"));
        assert!(!plain_recent.contains("ARCHIVED"));
        record("4. RecentTabSwitcher (MRU + BSP preview)", &r.back);

        // 4. Settings with sections + live swatches + toggles
        r.compose_frame_with_glyphs(
            110,
            30,
            &cfg,
            Some(&snap),
            &OverlayState::Settings { selected: 0 },
            false,
            None,
            None,
            None,
            &g_unicode,
        );
        record("5. Settings", &r.back);

        // 5. CommandPalette
        r.compose_frame_with_glyphs(
            110,
            30,
            &cfg,
            Some(&snap),
            &OverlayState::CommandPalette {
                query: "spl".into(),
                selected: 0,
            },
            false,
            None,
            None,
            None,
            &g_unicode,
        );
        record("6. CommandPalette (query=spl)", &r.back);

        // 6. ScrollbackSearch (floating top-right Find pill)
        let mut preview_searches = HashMap::new();
        preview_searches.insert(
            SplitId::from("sb"),
            SplitSearchState {
                query: "err".into(),
                mode: SearchMode::Plain,
                matches: vec![
                    SearchHit {
                        line_offset: 2,
                        start_col: 0,
                        end_col: 5,
                        preview: "ERROR".into(),
                        matched_text: "ERROR".into(),
                    },
                    SearchHit {
                        line_offset: 3,
                        start_col: 1,
                        end_col: 4,
                        preview: "err".into(),
                        matched_text: "err".into(),
                    },
                ],
                selected: 0,
                error: None,
            },
        );
        r.compose_frame_with_glyphs_and_searches(
            110,
            30,
            &cfg,
            Some(&snap),
            &OverlayState::None,
            &preview_searches,
            false,
            None,
            None,
            None,
            &g_unicode,
        );
        record("7. ScrollbackSearch (top-right pill)", &r.back);

        // 7. Prefix + Zoomed + Lifted Toast
        let mut zoomed_snap = snap.clone();
        zoomed_snap.zoomed = true;
        zoomed_snap.borders.clear();
        zoomed_snap.splits = vec![SplitLayoutInfo {
            id: SplitId::from("sb"),
            rect: cfg.layout_rects(110, 30).1,
            focused: true,
            cwd: "/var/log".into(),
            process_name: "ssh".into(),
            ssh: snap.focused_ssh.clone(),
            pending_reconnect_cmd: None,
            mouse_mode: MouseMode::None,
            pane_title: None,
        }];
        r.compose_frame_with_glyphs(
            110,
            30,
            &cfg,
            Some(&zoomed_snap),
            &OverlayState::None,
            true,
            None,
            None,
            Some("Tab archived"),
            &g_unicode,
        );
        record("8. Prefix + Zoomed + Toast", &r.back);

        // 8. Vertical Left Sidebar
        let left_cfg = Config {
            tab_bar_position: TabBarPosition::Left,
            ..cfg.clone()
        };
        let (_, left_content) = left_cfg.layout_rects(110, 30);
        let mut left_snap = snap.clone();
        left_snap.splits = vec![SplitLayoutInfo {
            id: SplitId::from("sa"),
            rect: left_content,
            focused: true,
            cwd: "~/c2/src/termul".into(),
            process_name: "cargo".into(),
            ssh: None,
            pending_reconnect_cmd: None,
            mouse_mode: MouseMode::None,
            pane_title: None,
        }];
        left_snap.borders.clear();
        r.compose_frame_with_glyphs(
            110,
            30,
            &left_cfg,
            Some(&left_snap),
            &OverlayState::None,
            false,
            None,
            None,
            None,
            &g_unicode,
        );
        record("9. Vertical Left Sidebar", &r.back);

        // 9. Empty-tabs state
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
            None,
            &g_unicode,
        );
        record("10. Empty State", &r.back);

        // 10. Small terminal 60x12 with RecentTabSwitcher (preview collapses cleanly)
        let mut r_small = Renderer::new(60, 12);
        let mut small_snap = snap.clone();
        small_snap.splits = vec![SplitLayoutInfo {
            id: SplitId::from("sa"),
            rect: Rect::new(0, 0, 60, 11),
            focused: true,
            cwd: "~/c2/src/termul".into(),
            process_name: "cargo".into(),
            ssh: None,
            pending_reconnect_cmd: None,
            mouse_mode: MouseMode::None,
            pane_title: None,
        }];
        small_snap.borders.clear();
        r_small.compose_frame_with_glyphs(
            60,
            12,
            &cfg,
            Some(&small_snap),
            &OverlayState::RecentTabSwitcher {
                selected: 0,
                hold_cycling: false,
            },
            false,
            None,
            None,
            None,
            &g_unicode,
        );
        record("11. Small 60x12 RecentTabSwitcher", &r_small.back);

        let out_path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../target/design-preview.ansi"
        );
        std::fs::create_dir_all(std::path::Path::new(out_path).parent().unwrap()).unwrap();
        std::fs::write(out_path, all_ansi).unwrap();
    }

    #[test]
    fn pane_picker_path_picker_and_search_mode_pills_render() {
        use termul_proto::{ExtractedItem, SearchPreset, TabSummary};

        let mut snap = test_snapshot();
        snap.tabs.push(TabSummary {
            id: TabId::from("t2"),
            title: "worker-logs".into(),
            pinned: true,
            is_favorite: false,
            split_count: 2,
            is_active: false,
            preview: None,
        });
        snap.splits[0].rect = Rect::new(0, 0, 80, 20);
        let cfg = Config::default();
        let mut r = Renderer::new(80, 22);

        // PanePicker modal
        let (_, cursor) = r.compose_frame(
            80,
            22,
            &cfg,
            Some(&snap),
            &OverlayState::PanePicker {
                mode: PaneTransferMode::Join,
                query: TextInput::default(),
                selected: 0,
                axis: Axis::Horizontal,
            },
            false,
            None,
            None,
            None,
        );
        assert!(cursor.is_some());
        let pp_txt = buffer_to_plain(&r.back);
        assert!(pp_txt.contains("Join Pane from Tab"));
        assert!(pp_txt.contains("worker-logs"));

        // PathPicker modal
        let _ = r.compose_frame(
            80,
            22,
            &cfg,
            Some(&snap),
            &OverlayState::PathPicker {
                split_id: SplitId::from("s1"),
                query: TextInput::default(),
                items: vec![
                    ExtractedItem {
                        kind: ExtractedItemKind::FilePath,
                        display: "src/lib.rs:42".into(),
                        target: "/tmp/src/lib.rs".into(),
                        line: Some(42),
                        exists: true,
                        context: "error in src/lib.rs:42".into(),
                    },
                    ExtractedItem {
                        kind: ExtractedItemKind::Url,
                        display: "https://termul.dev".into(),
                        target: "https://termul.dev".into(),
                        line: None,
                        exists: true,
                        context: "open https://termul.dev".into(),
                    },
                ],
                selected: 0,
                loading: false,
            },
            false,
            None,
            None,
            None,
        );
        let path_txt = buffer_to_plain(&r.back);
        assert!(path_txt.contains("Path & URL Picker"));
        assert!(path_txt.contains("src/lib.rs:42"));

        // Search pill with preset badge and regex error indicator
        let mut pill_searches = HashMap::new();
        pill_searches.insert(
            SplitId::from("s1"),
            SplitSearchState {
                query: "[bad".into(),
                mode: SearchMode::Preset(SearchPreset::Url),
                matches: vec![],
                selected: 0,
                error: Some("unclosed class".into()),
            },
        );
        let _ = r.compose_frame_with_glyphs_and_searches(
            80,
            22,
            &cfg,
            Some(&snap),
            &OverlayState::None,
            &pill_searches,
            false,
            None,
            None,
            None,
            &Glyphs::resolve(cfg.nerd_fonts),
        );
        let pill_txt = buffer_to_plain(&r.back);
        assert!(pill_txt.contains("[URL]"));
        assert!(pill_txt.contains("ERR"));
    }

    #[test]
    fn viewport_padding_blends_with_themes_and_all_bar_positions() {
        let g_nerd = Glyphs::for_tier(GlyphTier::Nerd);
        for &theme_name in Theme::AVAILABLE_NAMES {
            let theme = Theme::by_name(theme_name);
            for pos in [
                TabBarPosition::Bottom,
                TabBarPosition::Top,
                TabBarPosition::Left,
                TabBarPosition::Right,
            ] {
                let cfg = Config {
                    theme: theme_name.to_string(),
                    tab_bar_position: pos,
                    ..Default::default()
                };
                let (bar_rect, content_rect) = cfg.layout_rects(80, 24);
                let mut snap = test_snapshot();
                snap.splits[0].rect = content_rect;

                let mut r = Renderer::new(80, 24);
                seed_lines(&mut r, &SplitId::from("s1"), content_rect.width, content_rect.height, &["$ echo hi"]);
                r.compose_frame_with_glyphs(
                    80,
                    24,
                    &cfg,
                    Some(&snap),
                    &OverlayState::None,
                    false,
                    None,
                    None,
                    None,
                    &g_nerd,
                );

                // Left, right, and bottom outer viewport padding cells use theme.frame_bg
                let expected_frame = theme_color(theme.frame_bg);
                if theme_name == "terminal" {
                    assert_eq!(expected_frame, RColor::Reset);
                } else {
                    assert_ne!(expected_frame, RColor::Reset);
                }
                assert_eq!(r.back.cell((0, 0)).unwrap().bg, expected_frame);
                assert_eq!(r.back.cell((79, 0)).unwrap().bg, expected_frame);
                assert_eq!(r.back.cell((0, 23)).unwrap().bg, expected_frame);
                assert_eq!(r.back.cell((40, 23)).unwrap().bg, expected_frame);
                assert_eq!(r.back.cell((79, 23)).unwrap().bg, expected_frame);

                // Content cells keep host terminal Reset background
                assert_eq!(
                    r.back.cell((content_rect.x, content_rect.y)).unwrap().bg,
                    RColor::Reset
                );

                // Rounded dock caps & sidebar card corners blend cleanly onto frame_bg
                if theme_name != "terminal" {
                    if !pos.is_vertical() {
                        let left_cap = r.back.cell((bar_rect.x, bar_rect.y)).unwrap();
                        let right_cap = r
                            .back
                            .cell((bar_rect.right().saturating_sub(1), bar_rect.y))
                            .unwrap();
                        assert_eq!(left_cap.symbol(), g_nerd.pill_l);
                        assert_eq!(left_cap.fg, theme_color(theme.bar_bg));
                        assert_eq!(left_cap.bg, expected_frame);
                        assert_eq!(right_cap.symbol(), g_nerd.pill_r);
                        assert_eq!(right_cap.fg, theme_color(theme.bar_bg));
                        assert_eq!(right_cap.bg, expected_frame);
                    } else {
                        let tl = r.back.cell((bar_rect.x, bar_rect.y)).unwrap();
                        let br = r
                            .back
                            .cell((
                                bar_rect.right().saturating_sub(1),
                                bar_rect.bottom().saturating_sub(1),
                            ))
                            .unwrap();
                        assert_eq!(tl.symbol(), "╭");
                        assert_eq!(tl.bg, expected_frame);
                        assert_eq!(br.symbol(), "╯");
                        assert_eq!(br.bg, expected_frame);
                    }
                }
            }
        }

        // PaddingConfig::ZERO restores zero-margin layout and Reset cap/corner backgrounds
        let zero_cfg = Config {
            padding: PaddingConfig::ZERO,
            ..Default::default()
        };
        let (zbar, zcontent) = zero_cfg.layout_rects(80, 24);
        assert_eq!(zcontent, Rect::new(0, 0, 80, 23));
        let mut snap = test_snapshot();
        snap.splits[0].rect = zcontent;
        let mut rz = Renderer::new(80, 24);
        rz.compose_frame_with_glyphs(
            80,
            24,
            &zero_cfg,
            Some(&snap),
            &OverlayState::None,
            false,
            None,
            None,
            None,
            &g_nerd,
        );
        // Zero-pad dock keeps its inner 1-col outer_pad and uses Reset outside caps
        assert_eq!(rz.back.cell((0, zbar.y)).unwrap().bg, RColor::Reset);
        assert_eq!(rz.back.cell((1, zbar.y)).unwrap().symbol(), g_nerd.pill_l);
        assert_eq!(rz.back.cell((1, zbar.y)).unwrap().bg, RColor::Reset);

        // Tiny screens render safely without panics
        for &(w, h) in &[(1u16, 1u16), (10, 5), (12, 6)] {
            let mut rt = Renderer::new(w, h);
            let _ = rt.compose_frame_with_glyphs(
                w,
                h,
                &Config::default(),
                Some(&snap),
                &OverlayState::None,
                false,
                None,
                None,
                None,
                &g_nerd,
            );
        }
    }

    #[test]
    fn active_tab_highlight_and_move_tab_picker_render() {
        use termul_proto::{TabSummary, WindowSummary};

        let g_nerd = Glyphs::for_tier(GlyphTier::Nerd);
        let mut snap = test_snapshot();
        snap.windows = vec![
            WindowSummary {
                id: termul_core::WindowId::from("w1"),
                name: "main".into(),
                tab_count: 2,
                is_current: true,
                tabs: Vec::new(),
            },
            WindowSummary {
                id: termul_core::WindowId::from("w2"),
                name: "ops".into(),
                tab_count: 1,
                is_current: false,
                tabs: Vec::new(),
            },
        ];
        snap.tabs = vec![
            TabSummary {
                id: TabId::from("t1"),
                title: "alpha".into(),
                pinned: false,
                is_favorite: false,
                split_count: 1,
                is_active: true,
                preview: None,
            },
            TabSummary {
                id: TabId::from("t2"),
                title: "beta".into(),
                pinned: false,
                is_favorite: false,
                split_count: 1,
                is_active: false,
                preview: None,
            },
        ];

        for &theme_name in Theme::AVAILABLE_NAMES {
            let theme = Theme::by_name(theme_name);
            for pos in [TabBarPosition::Bottom, TabBarPosition::Left] {
                let cfg = Config {
                    theme: theme_name.to_string(),
                    tab_bar_position: pos,
                    ..Default::default()
                };
                let mut r = Renderer::new(90, 22);
                let (hits, _) = r.compose_frame_with_glyphs(
                    90,
                    22,
                    &cfg,
                    Some(&snap),
                    &OverlayState::None,
                    false,
                    None,
                    None,
                    None,
                    &g_nerd,
                );
                let active_rect = hits.tab_rects[0].1;
                let inactive_rect = hits.tab_rects[1].1;
                // Find the 'a' cell of "alpha" inside active_rect
                let mut found_title_cell = None;
                for x in active_rect.x..active_rect.right() {
                    let cell = r.back.cell((x, active_rect.y)).unwrap();
                    if cell.symbol() == "a" {
                        found_title_cell = Some(cell);
                        break;
                    }
                }
                let tcell = found_title_cell.expect("active tab title cell");
                let icell = r.back.cell((inactive_rect.x + 1, inactive_rect.y)).unwrap();
                if theme_name == "terminal" {
                    assert!(
                        tcell.modifier.contains(Modifier::REVERSED | Modifier::BOLD),
                        "expected REVERSED | BOLD on terminal active tab ({pos:?})"
                    );
                } else {
                    assert_eq!(tcell.bg, theme_color(theme.tab_active_bg));
                    assert_eq!(tcell.bg, theme_color(theme.accent));
                    assert_eq!(tcell.fg, theme_color(theme.tab_active_fg));
                    assert!(tcell.modifier.contains(Modifier::BOLD));
                    assert_ne!(tcell.bg, icell.bg);
                }
            }
        }

        // MoveTabPicker lists other windows (excluding current "main") and offers create prompt
        let mut rm = Renderer::new(90, 24);
        rm.compose_frame_with_glyphs(
            90,
            24,
            &Config::default(),
            Some(&snap),
            &OverlayState::MoveTabPicker {
                query: TextInput::default(),
                selected: 0,
            },
            false,
            None,
            None,
            None,
            &g_nerd,
        );
        let plain = buffer_to_plain(&rm.back);
        assert!(plain.contains("Move Tab to Window"));
        assert!(plain.contains("ops"));
        assert!(plain.contains("1 tabs"));

        rm.compose_frame_with_glyphs(
            90,
            24,
            &Config::default(),
            Some(&snap),
            &OverlayState::MoveTabPicker {
                query: TextInput::new("deploy"),
                selected: 0,
            },
            false,
            None,
            None,
            None,
            &g_nerd,
        );
        let create_plain = buffer_to_plain(&rm.back);
        assert!(create_plain.contains("Create window"));
        assert!(create_plain.contains("deploy"));
    }

    #[test]
    fn window_switcher_tabs_and_paste_confirm_render() {
        use termul_proto::{TabSummary, WindowSummary};

        let g_nerd = Glyphs::for_tier(GlyphTier::Nerd);
        let mut snap = test_snapshot();
        let tab_alpha = TabSummary {
            id: TabId::from("t1"),
            title: "alpha".into(),
            pinned: false,
            is_favorite: false,
            split_count: 1,
            is_active: true,
            preview: None,
        };
        let tab_beta = TabSummary {
            id: TabId::from("t2"),
            title: "beta-ops".into(),
            pinned: false,
            is_favorite: false,
            split_count: 2,
            is_active: true,
            preview: None,
        };
        snap.windows = vec![
            WindowSummary {
                id: termul_core::WindowId::from("w1"),
                name: "main".into(),
                tab_count: 1,
                is_current: true,
                tabs: vec![tab_alpha.clone()],
            },
            WindowSummary {
                id: termul_core::WindowId::from("w2"),
                name: "ops".into(),
                tab_count: 1,
                is_current: false,
                tabs: vec![tab_beta],
            },
        ];
        snap.tabs = vec![tab_alpha];

        let mut rw = Renderer::new(100, 26);
        rw.compose_frame_with_glyphs(
            100,
            26,
            &Config::default(),
            Some(&snap),
            &OverlayState::WindowSwitcher {
                query: TextInput::default(),
                selected: 1,
            },
            false,
            None,
            None,
            None,
            &g_nerd,
        );
        let ws_plain = buffer_to_plain(&rw.back);
        assert!(ws_plain.contains("Windows & Tabs"));
        assert!(ws_plain.contains("main"));
        assert!(ws_plain.contains("alpha"));
        assert!(ws_plain.contains("ops"));
        assert!(ws_plain.contains("beta-ops"));

        let mut rp = Renderer::new(90, 24);
        rp.compose_frame_with_glyphs(
            90,
            24,
            &Config::default(),
            Some(&snap),
            &OverlayState::PasteConfirm {
                split_id: SplitId::from("s1"),
                text: "echo 1\necho 2\necho 3\necho 4\necho 5\necho 6\n".into(),
                scroll: 0,
            },
            false,
            None,
            None,
            None,
            &g_nerd,
        );
        let paste_plain = buffer_to_plain(&rp.back);
        assert!(paste_plain.contains("Paste contains Enter?"));
        assert!(paste_plain.contains("6 newlines"));
        assert!(paste_plain.contains("echo 1"));
        assert!(paste_plain.contains("echo 6"));
        assert!(paste_plain.contains("Paste"));
        assert!(paste_plain.contains("Cancel"));
    }

    #[test]
    fn global_search_sync_badge_and_scrollable_paste_confirm_render() {
        let g_nerd = Glyphs::for_tier(GlyphTier::Nerd);
        let mut snap = test_snapshot();
        snap.sync_typing = true;

        // Horizontal bar shows SYNC pill
        let mut rh = Renderer::new(90, 24);
        let cfg_top = Config {
            tab_bar_position: TabBarPosition::Top,
            ..Config::default()
        };
        rh.compose_frame_with_glyphs(
            90,
            24,
            &cfg_top,
            Some(&snap),
            &OverlayState::None,
            false,
            None,
            None,
            None,
            &g_nerd,
        );
        assert!(buffer_to_plain(&rh.back).contains("SYNC"));

        // Vertical sidebar shows SYNC status tag
        let mut rv = Renderer::new(90, 24);
        let cfg_left = Config {
            tab_bar_position: TabBarPosition::Left,
            ..Config::default()
        };
        rv.compose_frame_with_glyphs(
            90,
            24,
            &cfg_left,
            Some(&snap),
            &OverlayState::None,
            false,
            None,
            None,
            None,
            &g_nerd,
        );
        assert!(buffer_to_plain(&rv.back).contains("SYNC"));

        // GlobalSearch renders tab labels, previews, and hit/tab badge
        let mut rg = Renderer::new(100, 26);
        let (_hits, cursor) = rg.compose_frame_with_glyphs(
            100,
            26,
            &Config::default(),
            Some(&snap),
            &OverlayState::GlobalSearch {
                query: "needle".into(),
                hits: vec![
                    termul_proto::GlobalSearchHit {
                        window_id: termul_core::WindowId::from("w1"),
                        window_name: "main".into(),
                        tab_id: TabId::from("t1"),
                        tab_index: 1,
                        tab_title: "api".into(),
                        split_id: SplitId::from("s1"),
                        split_index: 1,
                        split_count: 2,
                        is_current_window: true,
                        row: 2,
                        start_col: 6,
                        end_col: 12,
                        preview: "found needle here".into(),
                        matched_text: "needle".into(),
                    },
                    termul_proto::GlobalSearchHit {
                        window_id: termul_core::WindowId::from("w2"),
                        window_name: "ops".into(),
                        tab_id: TabId::from("t2"),
                        tab_index: 2,
                        tab_title: "logs".into(),
                        split_id: SplitId::from("s2"),
                        split_index: 1,
                        split_count: 1,
                        is_current_window: false,
                        row: 0,
                        start_col: 0,
                        end_col: 6,
                        preview: "NEEDLE in logs".into(),
                        matched_text: "NEEDLE".into(),
                    },
                ],
                selected: 0,
                loading: false,
            },
            false,
            None,
            None,
            None,
            &g_nerd,
        );
        let gs_plain = buffer_to_plain(&rg.back);
        assert!(cursor.is_some());
        assert!(gs_plain.contains("Global Search"));
        assert!(gs_plain.contains("2 hits · 2 tabs"));
        assert!(gs_plain.contains("#1 api · 1/2"));
        assert!(gs_plain.contains("ops:#2 logs"));
        assert!(gs_plain.contains("found needle here"));

        // Scrollable PasteConfirm renders scrolled window, line-range badge, and scroll hint
        let long_paste: String = (1..=30).map(|i| format!("echo line-{i:02}\n")).collect();
        let mut rp = Renderer::new(90, 24);
        let (hits, _) = rp.compose_frame_with_glyphs(
            90,
            24,
            &Config::default(),
            Some(&snap),
            &OverlayState::PasteConfirm {
                split_id: SplitId::from("s1"),
                text: long_paste,
                scroll: 10,
            },
            false,
            None,
            None,
            None,
            &g_nerd,
        );
        assert!(hits.paste_confirm_visible_lines > 0);
        let p_plain = buffer_to_plain(&rp.back);
        assert!(p_plain.contains("30 newlines"));
        assert!(p_plain.contains("/30"));
        assert!(p_plain.contains("line-11"));
        assert!(!p_plain.contains("line-01"));
        assert!(p_plain.contains("scroll"));
    }

    #[test]
    fn renders_multiple_search_pills_and_visible_screen_search_highlights() {
        let g_nerd = Glyphs::for_tier(GlyphTier::Nerd);
        let theme = Theme::obsidian();
        let cfg = Config::default();
        let mut snap = test_snapshot();
        snap.splits[0].rect = termul_core::Rect::new(0, 1, 40, 10);
        snap.splits[0].focused = true;
        snap.splits.push(termul_proto::SplitLayoutInfo {
            id: SplitId::from("s2"),
            rect: termul_core::Rect::new(41, 1, 39, 10),
            focused: false,
            cwd: "/tmp".into(),
            process_name: "zsh".into(),
            ssh: None,
            pending_reconnect_cmd: None,
            mouse_mode: termul_proto::MouseMode::None,
            pane_title: None,
        });

        let mut r = Renderer::new(80, 12);
        let cell_row = |s: &str, row: u16| -> Vec<DirtyCell> {
            s.chars()
                .enumerate()
                .map(|(c, ch)| DirtyCell {
                    col: c as u16,
                    row,
                    ch,
                    fg: CellColor::Default,
                    bg: CellColor::Default,
                    flags: 0,
                })
                .collect()
        };
        r.apply_grid_damage(
            SplitId::from("s1"),
            40,
            10,
            CursorState { col: 0, row: 3, shape: CursorShape::Block, visible: true },
            &cell_row("hit_one", 2),
            0,
            0,
            true,
        );
        r.apply_grid_damage(
            SplitId::from("s2"),
            39,
            10,
            CursorState { col: 0, row: 3, shape: CursorShape::Block, visible: true },
            &cell_row("hit_two", 2),
            0,
            0,
            true,
        );

        // Two independent per-split search pills render simultaneously; cursor stays on focused s1
        let mut searches = HashMap::new();
        searches.insert(
            SplitId::from("s1"),
            SplitSearchState {
                query: "one".into(),
                mode: SearchMode::Plain,
                matches: vec![],
                selected: 0,
                error: None,
            },
        );
        searches.insert(
            SplitId::from("s2"),
            SplitSearchState {
                query: "two".into(),
                mode: SearchMode::Plain,
                matches: vec![],
                selected: 0,
                error: None,
            },
        );
        let (hits, cursor) = r.compose_frame_with_glyphs_and_searches(
            80,
            12,
            &cfg,
            Some(&snap),
            &OverlayState::None,
            &searches,
            false,
            None,
            None,
            None,
            &g_nerd,
        );
        assert_eq!(hits.search_pill_rects.len(), 2);
        let (cx, cy, _) = cursor.expect("focused pill cursor");
        assert_eq!(cy, 1);
        assert!(cx < 40, "cursor must stay inside focused split s1 pill");
        let plain = buffer_to_plain(&r.back);
        assert!(plain.contains("one"));
        assert!(plain.contains("two"));

        // VisibleScreenSearch shows tab-centered [SCREEN] bar and highlights BOTH splits (accent only on active)
        let (vis_hits, _vis_cur) = r.compose_frame_with_glyphs_and_searches(
            80,
            12,
            &cfg,
            Some(&snap),
            &OverlayState::VisibleScreenSearch {
                tab_id: TabId::from("t1"),
                query: "hit".into(),
                mode: SearchMode::Plain,
                results: vec![
                    (
                        SplitId::from("s1"),
                        vec![SearchHit {
                            line_offset: 2,
                            start_col: 0,
                            end_col: 3,
                            preview: "hit_one".into(),
                            matched_text: "hit".into(),
                        }],
                    ),
                    (
                        SplitId::from("s2"),
                        vec![SearchHit {
                            line_offset: 2,
                            start_col: 0,
                            end_col: 3,
                            preview: "hit_two".into(),
                            matched_text: "hit".into(),
                        }],
                    ),
                ],
                selected: 1, // active match is on s2
                error: None,
                return_to_scrollback: None,
            },
            &HashMap::new(),
            false,
            None,
            None,
            None,
            &g_nerd,
        );
        let tab_bar = vis_hits.search_pill_rect.expect("tab search bar rect");
        assert!(vis_hits.search_pill_rects.is_empty(), "tab search bar must not register as a split pill");
        let content = cfg.layout_rects(80, 12).1;
        let expected_center = content.x + content.width / 2;
        let actual_center = tab_bar.x + tab_bar.width / 2;
        assert!(
            actual_center.abs_diff(expected_center) <= 1,
            "tab search bar should be centered across whole tab (expected ~{expected_center}, got {actual_center})"
        );
        let vis_plain = buffer_to_plain(&r.back);
        assert!(vis_plain.contains("SCREEN"));
        assert!(vis_plain.contains("2/2"));
        assert_eq!(
            r.back.cell((0, 3)).unwrap().bg,
            theme_color(theme.search_match_bg)
        );
        assert_eq!(
            r.back.cell((41, 3)).unwrap().bg,
            theme_color(theme.accent)
        );
    }

    #[test]
    fn setup_keys_confirm_renders_terminal_missing_binding_and_hints() {
        let mut r = Renderer::new(80, 24);
        let cfg = Config::default();
        let snap = test_snapshot();
        let g = Glyphs::for_tier(GlyphTier::Unicode);
        let overlay = OverlayState::SetupKeysConfirm {
            terminal: crate::setup_keys::TerminalKind::Alacritty,
            config_path: std::path::PathBuf::from("/tmp/alacritty.toml"),
            missing: vec!["Shift+Enter"],
            file_exists: true,
        };
        let _ = r.compose_frame_with_glyphs(
            80,
            24,
            &cfg,
            Some(&snap),
            &overlay,
            false,
            None,
            None,
            None,
            &g,
        );
        let plain = buffer_to_plain(&r.back);
        assert!(plain.contains("Update Alacritty keybindings?"));
        assert!(plain.contains("Shift+Enter"));
        assert!(plain.contains("Apply"));
        assert!(plain.contains("Later"));
        assert!(plain.contains("Skip version"));
    }

    #[test]
    fn inactive_split_dimming_preserves_contrast_and_avoids_double_dim() {
        let theme = Theme::obsidian();
        let rect = termul_core::Rect::new(0, 0, 10, 1);
        let mut grid = SplitGrid::new(10, 1);
        // col 0: default color -> gets DIM
        grid.cells[0] = GridCell {
            ch: 'd',
            fg: CellColor::Default,
            bg: CellColor::Default,
            flags: 0,
        };
        // col 1: RGB text on shaded RGB input box -> no DIM, keeps luminance separation >= 36
        grid.cells[1] = GridCell {
            ch: 'i',
            fg: CellColor::Rgb(120, 125, 135),
            bg: CellColor::Rgb(42, 45, 55),
            flags: 0,
        };
        // col 2: already FLAG_DIM -> untouched
        grid.cells[2] = GridCell {
            ch: 's',
            fg: CellColor::Rgb(160, 165, 175),
            bg: CellColor::Default,
            flags: FLAG_DIM,
        };
        // col 3: Indexed(8) (BrightBlack) -> no DIM on dark theme
        grid.cells[3] = GridCell {
            ch: 'b',
            fg: CellColor::Indexed(8),
            bg: CellColor::Default,
            flags: 0,
        };
        // col 4: Indexed(240) (dark gray) -> no DIM on dark theme
        grid.cells[4] = GridCell {
            ch: 'g',
            fg: CellColor::Indexed(240),
            bg: CellColor::Default,
            flags: 0,
        };
        // col 5: FLAG_INVERSE with explicit RGB colors -> no DIM, keeps contrast
        grid.cells[5] = GridCell {
            ch: 'r',
            fg: CellColor::Rgb(20, 22, 28),
            bg: CellColor::Rgb(200, 210, 230),
            flags: FLAG_INVERSE,
        };

        let mut buf = Buffer::empty(RatatuiRect::new(0, 0, 10, 1));
        draw_split_grid(&mut buf, rect, &grid, None, None, None, true, &theme);

        // col 0: default inactive text gets DIM
        assert!(buf.cell((0, 0)).unwrap().modifier.contains(Modifier::DIM));

        // col 1: shaded RGB input box does not get DIM and keeps >= 36 luma gap
        let c1 = buf.cell((1, 0)).unwrap();
        assert!(!c1.modifier.contains(Modifier::DIM));
        if let (RColor::Rgb(fr, fg, fb), RColor::Rgb(br, bg, bb)) = (c1.fg, c1.bg) {
            let gap = rgb_luma(Rgb(fr, fg, fb)).abs_diff(rgb_luma(Rgb(br, bg, bb)));
            assert!(gap >= 36, "expected contrast >= 36, got {gap}");
        } else {
            panic!("expected RGB colors on col 1, got {:?} / {:?}", c1.fg, c1.bg);
        }

        // col 2: already-dim RGB text is not further darkened
        let c2 = buf.cell((2, 0)).unwrap();
        assert_eq!(c2.fg, RColor::Rgb(160, 165, 175));
        assert!(c2.modifier.contains(Modifier::DIM));

        // col 3 & 4: low-contrast indexed grays do not get DIM on dark theme
        assert!(!buf.cell((3, 0)).unwrap().modifier.contains(Modifier::DIM));
        assert!(!buf.cell((4, 0)).unwrap().modifier.contains(Modifier::DIM));

        // col 5: reversed RGB cell does not get DIM and keeps high contrast
        let c5 = buf.cell((5, 0)).unwrap();
        assert!(c5.modifier.contains(Modifier::REVERSED));
        assert!(!c5.modifier.contains(Modifier::DIM));
        if let (RColor::Rgb(fr, fg, fb), RColor::Rgb(br, bg, bb)) = (c5.fg, c5.bg) {
            assert!(rgb_luma(Rgb(fr, fg, fb)).abs_diff(rgb_luma(Rgb(br, bg, bb))) >= 100);
        } else {
            panic!("expected RGB colors on col 5");
        }
    }

    #[test]
    fn stale_wide_char_spacer_does_not_skip_without_preceding_wide_char() {
        let theme = Theme::obsidian();
        let rect = termul_core::Rect::new(0, 0, 6, 1);
        let mut grid = SplitGrid::new(6, 1);
        // col 0: stale spacer with no preceding wide char
        grid.cells[0] = GridCell {
            ch: ' ',
            fg: CellColor::Default,
            bg: CellColor::Rgb(30, 32, 40),
            flags: FLAG_WIDE_CHAR_SPACER,
        };
        // col 1: ASCII char
        grid.cells[1] = GridCell {
            ch: 'a',
            fg: CellColor::Default,
            bg: CellColor::Default,
            flags: 0,
        };
        // col 2: stale spacer after ASCII char
        grid.cells[2] = GridCell {
            ch: ' ',
            fg: CellColor::Default,
            bg: CellColor::Default,
            flags: FLAG_WIDE_CHAR_SPACER,
        };
        // col 3..=4: genuine wide char + spacer
        grid.cells[3] = GridCell {
            ch: '中',
            fg: CellColor::Default,
            bg: CellColor::Default,
            flags: 0,
        };
        grid.cells[4] = GridCell {
            ch: ' ',
            fg: CellColor::Default,
            bg: CellColor::Default,
            flags: FLAG_WIDE_CHAR_SPACER,
        };

        let mut buf = Buffer::empty(RatatuiRect::new(0, 0, 6, 1));
        draw_split_grid(&mut buf, rect, &grid, None, None, None, false, &theme);

        assert!(!buf.cell((0, 0)).unwrap().skip);
        assert_eq!(buf.cell((0, 0)).unwrap().symbol(), " ");
        assert_eq!(buf.cell((0, 0)).unwrap().bg, RColor::Rgb(30, 32, 40));
        assert!(!buf.cell((1, 0)).unwrap().skip);
        assert_eq!(buf.cell((1, 0)).unwrap().symbol(), "a");
        assert!(!buf.cell((2, 0)).unwrap().skip);
        assert_eq!(buf.cell((2, 0)).unwrap().symbol(), " ");
        assert!(!buf.cell((3, 0)).unwrap().skip);
        assert_eq!(buf.cell((3, 0)).unwrap().symbol(), "中");
        assert!(buf.cell((4, 0)).unwrap().skip);
    }

    #[test]
    fn to_ct_color_maps_standard_16_ansi_colors() {
        assert_eq!(to_ct_color(RColor::Indexed(0)), CtColor::Black);
        assert_eq!(to_ct_color(RColor::Indexed(1)), CtColor::DarkRed);
        assert_eq!(to_ct_color(RColor::Indexed(7)), CtColor::Grey);
        assert_eq!(to_ct_color(RColor::Indexed(8)), CtColor::DarkGrey);
        assert_eq!(to_ct_color(RColor::Indexed(9)), CtColor::Red);
        assert_eq!(to_ct_color(RColor::Indexed(15)), CtColor::White);
        assert_eq!(to_ct_color(RColor::Indexed(16)), CtColor::AnsiValue(16));
        assert_eq!(to_ct_color(RColor::Indexed(240)), CtColor::AnsiValue(240));
    }
}
