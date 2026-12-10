use crate::overlays::{
    filter_archived_tabs, filter_palette_entries, filter_quick_items, OverlayState, PromptKind,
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
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, Paragraph, Widget};
use std::collections::HashMap;
use std::io::{stdout, BufWriter, Write};
use termul_core::{
    glob_match, Axis, Config, NerdFontsMode, Rgb, ShowUserMode, SplitId, SshContext, TabBarPosition,
    TabId, Theme,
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

#[derive(Debug, Default, Clone)]
pub struct HitRegions {
    pub tab_bar_y: u16,
    pub tab_rects: Vec<(TabId, u16, u16)>,
    pub archive_badge_rect: Option<(u16, u16)>,
    pub favorite_badge_rect: Option<(u16, u16)>,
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
        let area = RatatuiRect::new(0, 0, cols.max(1), rows.max(1));
        if self.back.area != area {
            self.resize(cols, rows);
        }
        self.back.reset();

        let theme = Theme::by_name(&config.theme);
        let nerd = resolve_nerd_fonts(config.nerd_fonts);
        let mut hits = HitRegions::default();

        let mut desired_cursor: Option<(u16, u16, CursorShape)> = None;

        if let Some(snap) = snapshot {
            hits = self.draw_tab_bar(area, config, &theme, nerd, snap, prefix_active);

            if snap.tabs.is_empty() {
                let msg =
                    "No active tabs — press Ctrl+Space c for new tab or Ctrl+Space A for Archive";
                let content_y = area.height / 2;
                let start_x = area.width.saturating_sub(msg.width() as u16) / 2;
                put_str(
                    &mut self.back,
                    start_x,
                    content_y,
                    msg,
                    Style::default().fg(rgb(theme.muted)),
                    area.width,
                );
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
                            let badge = format!(" [scroll +{}] ", grid.display_offset);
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
                                    .fg(rgb(theme.overlay_bg))
                                    .bg(rgb(theme.warning))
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
                        let banner =
                            format!(" Last session: ssh {alias} — press Enter to reconnect ");
                        let by = split
                            .rect
                            .y
                            .saturating_add(split.rect.height.saturating_sub(1));
                        put_str(
                            &mut self.back,
                            split.rect.x,
                            by,
                            &banner,
                            Style::default()
                                .fg(rgb(theme.warning))
                                .bg(rgb(theme.overlay_bg)),
                            split.rect.right(),
                        );
                    }
                }

                self.draw_borders(snap, &theme);
            }

            if let Some(ov_cursor) = self.draw_overlay(area, config, &theme, snap, overlay) {
                desired_cursor = Some(ov_cursor);
            }
        }

        if let Some(notice) = notification {
            let max_w = area.width.saturating_sub(4) as usize;
            let text = truncate_to_width(notice, max_w);
            let padded = format!(" {text} ");
            let padded_w = padded.width() as u16;
            let nx = area.width.saturating_sub(padded_w.saturating_add(1));
            let ny = area.height.saturating_sub(2);
            put_str(
                &mut self.back,
                nx,
                ny,
                &padded,
                Style::default()
                    .fg(rgb(theme.overlay_bg))
                    .bg(rgb(theme.warning))
                    .add_modifier(Modifier::BOLD),
                area.width,
            );
        }

        (hits, desired_cursor)
    }

    fn draw_tab_bar(
        &mut self,
        area: RatatuiRect,
        config: &Config,
        theme: &Theme,
        nerd: bool,
        snap: &UiSnapshot,
        prefix_active: bool,
    ) -> HitRegions {
        let bar_y = match config.tab_bar_position {
            TabBarPosition::Top => 0,
            TabBarPosition::Bottom => area.height.saturating_sub(1),
        };
        let mut hits = HitRegions {
            tab_bar_y: bar_y,
            ..Default::default()
        };

        // Fill bar background
        for x in 0..area.width {
            if let Some(cell) = self.back.cell_mut((x, bar_y)) {
                cell.set_symbol(" ");
                cell.set_style(Style::default().fg(rgb(theme.bar_fg)).bg(rgb(theme.bar_bg)));
            }
        }

        // Right-aligned pills first so we know max x for tabs.
        let mut right_x = area.width;

        // Archive pill
        let arch_icon = if nerd { "🗄" } else { "A:" };
        let arch_text = format!(" {arch_icon} {} ", snap.archive_count);
        let arch_w = arch_text.width() as u16;
        if right_x > arch_w + 2 {
            let start = right_x - arch_w;
            put_str(
                &mut self.back,
                start,
                bar_y,
                &arch_text,
                Style::default()
                    .fg(rgb(theme.bar_fg))
                    .bg(rgb(theme.tab_pinned_bg)),
                right_x,
            );
            hits.archive_badge_rect = Some((start, right_x));
            right_x = start.saturating_sub(1);
        }

        // Favorite star indicator
        let has_fav = snap.tabs.iter().any(|t| t.is_active && t.is_favorite);
        let star_text = " ★ ";
        let star_w = star_text.width() as u16;
        if right_x > star_w + 2 {
            let start = right_x - star_w;
            let star_fg = if has_fav { theme.warning } else { theme.muted };
            put_str(
                &mut self.back,
                start,
                bar_y,
                star_text,
                Style::default().fg(rgb(star_fg)).bg(rgb(theme.bar_bg)),
                right_x,
            );
            hits.favorite_badge_rect = Some((start, right_x));
            right_x = start;
        }

        // SSH context pill
        if config.ssh.enabled {
            if let Some(ref ssh) = snap.focused_ssh {
                let (pill_text, pill_color) = format_ssh_pill(ssh, config, theme, nerd);
                let pw = pill_text.width() as u16;
                if right_x > pw + 2 {
                    let start = right_x - pw - 1;
                    put_str(
                        &mut self.back,
                        start,
                        bar_y,
                        &pill_text,
                        Style::default()
                            .fg(rgb(theme.overlay_bg))
                            .bg(rgb(pill_color))
                            .add_modifier(Modifier::BOLD),
                        right_x,
                    );
                    right_x = start.saturating_sub(1);
                }
            }
        }

        if prefix_active {
            let ptxt = " PREFIX ";
            let pw = ptxt.width() as u16;
            if right_x > pw + 2 {
                let start = right_x - pw;
                put_str(
                    &mut self.back,
                    start,
                    bar_y,
                    ptxt,
                    Style::default()
                        .fg(rgb(theme.overlay_bg))
                        .bg(rgb(theme.accent))
                        .add_modifier(Modifier::BOLD),
                    right_x,
                );
                right_x = start.saturating_sub(1);
            }
        }

        // Window badge on far left
        let mut x = 0u16;
        let win_badge = format!(" {} ", snap.window_name);
        let win_w = win_badge.width() as u16;
        if x + win_w < right_x {
            put_str(
                &mut self.back,
                x,
                bar_y,
                &win_badge,
                Style::default()
                    .fg(rgb(theme.overlay_bg))
                    .bg(rgb(theme.accent))
                    .add_modifier(Modifier::BOLD),
                right_x,
            );
            x += win_w + 1;
        }

        let pin_icon = if nerd { "📌" } else { "*" };
        let pinned_tabs: Vec<_> = snap.tabs.iter().filter(|t| t.pinned).collect();
        let unpinned_tabs: Vec<_> = snap.tabs.iter().filter(|t| !t.pinned).collect();

        for tab in &pinned_tabs {
            let label = format!(" [{pin_icon} {}] ", truncate(&tab.title, 14));
            let w = label.width() as u16;
            if x + w > right_x {
                break;
            }
            let style = if tab.is_active {
                Style::default()
                    .fg(rgb(theme.tab_active_fg))
                    .bg(rgb(theme.tab_active_bg))
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
                    .fg(rgb(theme.tab_pinned_fg))
                    .bg(rgb(theme.tab_pinned_bg))
            };
            put_str(&mut self.back, x, bar_y, &label, style, right_x);
            hits.tab_rects.push((tab.id.clone(), x, x + w));
            x += w;
        }

        if !pinned_tabs.is_empty() && !unpinned_tabs.is_empty() && x + 3 < right_x {
            put_str(
                &mut self.back,
                x,
                bar_y,
                " │ ",
                Style::default().fg(rgb(theme.muted)).bg(rgb(theme.bar_bg)),
                right_x,
            );
            x += 3;
        }

        for tab in &unpinned_tabs {
            let split_badge = if tab.split_count > 1 {
                format!(" [{}]", tab.split_count)
            } else {
                String::new()
            };
            let label = format!(" {}{} ", truncate(&tab.title, 22), split_badge);
            let w = label.width() as u16;
            if x + w > right_x {
                break;
            }
            let style = if tab.is_active {
                Style::default()
                    .fg(rgb(theme.tab_active_fg))
                    .bg(rgb(theme.tab_active_bg))
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
                    .fg(rgb(theme.tab_inactive_fg))
                    .bg(rgb(theme.tab_inactive_bg))
            };
            put_str(&mut self.back, x, bar_y, &label, style, right_x);
            hits.tab_rects.push((tab.id.clone(), x, x + w));
            x += w + 1;
        }

        hits
    }

    fn draw_borders(&mut self, snap: &UiSnapshot, theme: &Theme) {
        let focused_rect = snap.splits.iter().find(|s| s.focused).map(|s| s.rect);

        for border in &snap.borders {
            let touches_focus = focused_rect.is_some_and(|fr| match border.axis {
                Axis::Horizontal => {
                    (fr.right() == border.x || fr.x == border.x + 1)
                        && fr.y < border.y + border.len
                        && fr.bottom() > border.y
                }
                Axis::Vertical => {
                    (fr.bottom() == border.y || fr.y == border.y + 1)
                        && fr.x < border.x + border.len
                        && fr.right() > border.x
                }
            });

            let color = if touches_focus {
                rgb(theme.border_active)
            } else {
                rgb(theme.border_inactive)
            };

            match border.axis {
                Axis::Horizontal => {
                    for dy in 0..border.len {
                        if let Some(cell) = self.back.cell_mut((border.x, border.y + dy)) {
                            let sym = if cell.symbol() == "─" { "┼" } else { "│" };
                            cell.set_symbol(sym);
                            cell.set_style(Style::default().fg(color).bg(rgb(theme.bar_bg)));
                        }
                    }
                }
                Axis::Vertical => {
                    for dx in 0..border.len {
                        if let Some(cell) = self.back.cell_mut((border.x + dx, border.y)) {
                            let sym = if cell.symbol() == "│" { "┼" } else { "─" };
                            cell.set_symbol(sym);
                            cell.set_style(Style::default().fg(color).bg(rgb(theme.bar_bg)));
                        }
                    }
                }
            }
        }

        // Unfocused SSH split border badge `[⇄ alias]`
        for split in &snap.splits {
            if split.focused {
                continue;
            }
            if let Some(ref ssh) = split.ssh {
                let badge = format!("[⇄ {}]", ssh.alias);
                let bw = badge.width() as u16;
                if split.rect.width >= bw + 2 {
                    let y = if split.rect.y > 1 {
                        // Draw directly onto the top horizontal border when available.
                        let above_is_border = self
                            .back
                            .cell((split.rect.x, split.rect.y - 1))
                            .is_some_and(|c| matches!(c.symbol(), "─" | "┼"));
                        if above_is_border {
                            split.rect.y - 1
                        } else {
                            split.rect.y
                        }
                    } else {
                        split.rect.y
                    };
                    put_str(
                        &mut self.back,
                        split.rect.x + 1,
                        y,
                        &badge,
                        Style::default()
                            .fg(rgb(theme.info))
                            .bg(rgb(theme.overlay_bg)),
                        split.rect.right(),
                    );
                }
            }
        }
    }

    fn draw_overlay(
        &mut self,
        area: RatatuiRect,
        _config: &Config,
        theme: &Theme,
        snap: &UiSnapshot,
        overlay: &OverlayState,
    ) -> Option<(u16, u16, CursorShape)> {
        match overlay {
            OverlayState::None => None,
            OverlayState::QuickSwitcher { query, selected } => {
                let items = filter_quick_items(snap, query);
                let sel = (*selected).min(items.len().saturating_sub(1));
                let modal = centered_rect(72, 65, area);
                Clear.render(modal, &mut self.back);
                let inner_h = modal.height.saturating_sub(2) as usize;
                let (start, end) = window_slice(items.len(), sel, inner_h);
                let pos_badge = if items.len() > inner_h {
                    format!(" ({}/{})", sel + 1, items.len())
                } else {
                    String::new()
                };
                let block = Block::default()
                    .title(format!(" Quick Switcher{pos_badge} — > {query} "))
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(rgb(theme.overlay_border)))
                    .style(Style::default().bg(rgb(theme.overlay_bg)).fg(rgb(theme.bar_fg)));
                let inner = block.inner(modal);
                block.render(modal, &mut self.back);

                let list_items: Vec<ListItem> = items
                    .iter()
                    .enumerate()
                    .skip(start)
                    .take(end - start)
                    .map(|(i, item)| {
                        let line = Line::from(vec![
                            Span::styled(
                                format!("[{}] ", item.group),
                                Style::default().fg(rgb(theme.accent)),
                            ),
                            Span::raw(&item.label),
                            Span::styled(
                                format!("  {}", item.detail),
                                Style::default().fg(rgb(theme.muted)),
                            ),
                        ]);
                        let st = if i == sel {
                            Style::default()
                                .bg(rgb(theme.tab_active_bg))
                                .fg(rgb(theme.tab_active_fg))
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::default()
                        };
                        ListItem::new(line).style(st)
                    })
                    .collect();
                List::new(list_items).render(inner, &mut self.back);
                let max_cx = modal.right().saturating_sub(2).max(modal.x);
                let cx = modal
                    .x
                    .saturating_add(21)
                    .saturating_add(pos_badge.width() as u16)
                    .saturating_add(query.width() as u16)
                    .min(max_cx)
                    .min(area.width.saturating_sub(1));
                Some((cx, modal.y, CursorShape::Beam))
            }
            OverlayState::CommandPalette { query, selected } => {
                let entries = filter_palette_entries(query);
                let sel = (*selected).min(entries.len().saturating_sub(1));
                let modal = centered_rect(68, 65, area);
                Clear.render(modal, &mut self.back);
                let inner_h = modal.height.saturating_sub(2) as usize;
                let (start, end) = window_slice(entries.len(), sel, inner_h);
                let pos_badge = if entries.len() > inner_h {
                    format!(" ({}/{})", sel + 1, entries.len())
                } else {
                    String::new()
                };
                let block = Block::default()
                    .title(format!(" Command Palette{pos_badge} — > {query} "))
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(rgb(theme.overlay_border)))
                    .style(Style::default().bg(rgb(theme.overlay_bg)).fg(rgb(theme.bar_fg)));
                let inner = block.inner(modal);
                block.render(modal, &mut self.back);

                let list_items: Vec<ListItem> = entries
                    .iter()
                    .enumerate()
                    .skip(start)
                    .take(end - start)
                    .map(|(i, entry)| {
                        let line = Line::from(vec![
                            Span::raw(entry.name),
                            Span::styled(
                                if entry.shortcut.is_empty() {
                                    String::new()
                                } else {
                                    format!("  ({})", entry.shortcut)
                                },
                                Style::default().fg(rgb(theme.muted)),
                            ),
                        ]);
                        let st = if i == sel {
                            Style::default()
                                .bg(rgb(theme.tab_active_bg))
                                .fg(rgb(theme.tab_active_fg))
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::default()
                        };
                        ListItem::new(line).style(st)
                    })
                    .collect();
                List::new(list_items).render(inner, &mut self.back);
                let max_cx = modal.right().saturating_sub(2).max(modal.x);
                let cx = modal
                    .x
                    .saturating_add(22)
                    .saturating_add(pos_badge.width() as u16)
                    .saturating_add(query.width() as u16)
                    .min(max_cx)
                    .min(area.width.saturating_sub(1));
                Some((cx, modal.y, CursorShape::Beam))
            }
            OverlayState::ArchiveDrawer { query, selected } => {
                let items = filter_archived_tabs(snap, query);
                let sel = (*selected).min(items.len().saturating_sub(1));
                let modal = centered_rect(76, 65, area);
                Clear.render(modal, &mut self.back);
                let block = Block::default()
                    .title(format!(
                        " Archive Drawer ({}) — Enter: Restore · Del/Ctrl+D: Delete · Filter: {query} ",
                        snap.archive_count
                    ))
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(rgb(theme.overlay_border)))
                    .style(Style::default().bg(rgb(theme.overlay_bg)).fg(rgb(theme.bar_fg)));
                let inner = block.inner(modal);
                block.render(modal, &mut self.back);

                if items.is_empty() {
                    Paragraph::new("No archived tabs")
                        .style(Style::default().fg(rgb(theme.muted)))
                        .render(inner, &mut self.back);
                } else {
                    let (start, end) = window_slice(items.len(), sel, inner.height as usize);
                    let list_items: Vec<ListItem> = items
                        .iter()
                        .enumerate()
                        .skip(start)
                        .take(end - start)
                        .map(|(i, (arch, status))| {
                            let dot_color = if arch.warm { theme.info } else { theme.muted };
                            let line = Line::from(vec![
                                Span::styled(
                                    format!("{status} "),
                                    Style::default().fg(rgb(dot_color)),
                                ),
                                Span::raw(&arch.title),
                                Span::styled(
                                    format!("  [{}]", arch.window_name),
                                    Style::default().fg(rgb(theme.muted)),
                                ),
                            ]);
                            let st = if i == sel {
                                Style::default()
                                    .bg(rgb(theme.tab_active_bg))
                                    .fg(rgb(theme.tab_active_fg))
                                    .add_modifier(Modifier::BOLD)
                            } else {
                                Style::default()
                            };
                            ListItem::new(line).style(st)
                        })
                        .collect();
                    List::new(list_items).render(inner, &mut self.back);
                }
                None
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
                        let y = if area.height > 1 { 1 } else { 0 };
                        let h = area.height.saturating_sub(y).max(1);
                        termul_core::Rect::new(0, y, area.width, h)
                    });
                let bar_y = split_rect
                    .y
                    .saturating_add(split_rect.height.saturating_sub(1))
                    .min(area.height.saturating_sub(1));
                let sel = (*selected).min(matches.len().saturating_sub(1));
                let count_str = if matches.is_empty() {
                    "0/0".to_string()
                } else {
                    format!("{}/{}", sel + 1, matches.len())
                };
                let text = format!(
                    " Search: {query}  [{count_str}]  (Enter: next · Shift+Enter: prev · Esc: close) "
                );
                let max_x = split_rect.right().min(area.width);
                for x in split_rect.x..max_x {
                    if let Some(cell) = self.back.cell_mut((x, bar_y)) {
                        cell.set_symbol(" ");
                        cell.set_style(
                            Style::default()
                                .bg(rgb(theme.overlay_bg))
                                .fg(rgb(theme.bar_fg)),
                        );
                    }
                }
                put_str(
                    &mut self.back,
                    split_rect.x,
                    bar_y,
                    &text,
                    Style::default()
                        .fg(rgb(theme.search_match_bg))
                        .bg(rgb(theme.overlay_bg))
                        .add_modifier(Modifier::BOLD),
                    max_x,
                );
                let cx = split_rect
                    .x
                    .saturating_add(9)
                    .saturating_add(query.width() as u16)
                    .min(max_x.saturating_sub(1));
                Some((cx, bar_y, CursorShape::Beam))
            }
            OverlayState::WindowSwitcher { query, selected } => {
                let modal = centered_rect(54, 50, area);
                Clear.render(modal, &mut self.back);
                let block = Block::default()
                    .title(format!(" Windows (type name + Enter to create) — {query} "))
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(rgb(theme.overlay_border)))
                    .style(Style::default().bg(rgb(theme.overlay_bg)).fg(rgb(theme.bar_fg)));
                let inner = block.inner(modal);
                block.render(modal, &mut self.back);

                let filtered: Vec<_> = snap
                    .windows
                    .iter()
                    .filter(|w| {
                        query.is_empty()
                            || w.name.to_lowercase().contains(&query.to_lowercase())
                    })
                    .collect();
                let sel = (*selected).min(filtered.len().saturating_sub(1));

                let (start, end) = window_slice(filtered.len(), sel, inner.height as usize);
                let list_items: Vec<ListItem> = filtered
                    .iter()
                    .enumerate()
                    .skip(start)
                    .take(end - start)
                    .map(|(i, w)| {
                        let line = format!(
                            "{} {} ({} tabs)",
                            if w.is_current { "●" } else { "○" },
                            w.name,
                            w.tab_count
                        );
                        let st = if i == sel {
                            Style::default()
                                .bg(rgb(theme.tab_active_bg))
                                .fg(rgb(theme.tab_active_fg))
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::default()
                        };
                        ListItem::new(line).style(st)
                    })
                    .collect();
                List::new(list_items).render(inner, &mut self.back);
                None
            }
            OverlayState::TextPrompt { kind, input } => {
                let title = match kind {
                    PromptKind::RenameTab(_) => " Rename Tab ",
                    PromptKind::SaveFavorite(_) => " Save Tab as Favorite (name) ",
                    PromptKind::CreateWindow => " New Window Name ",
                };
                let w = area.width.min(50);
                let h = area.height.min(3);
                let modal = RatatuiRect::new(
                    area.x.saturating_add(area.width.saturating_sub(w) / 2),
                    area.y.saturating_add(area.height.saturating_sub(h) / 2),
                    w,
                    h,
                )
                .intersection(area);
                Clear.render(modal, &mut self.back);
                let block = Block::default()
                    .title(title)
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(rgb(theme.overlay_border)))
                    .style(Style::default().bg(rgb(theme.overlay_bg)).fg(rgb(theme.bar_fg)));
                let inner = block.inner(modal);
                block.render(modal, &mut self.back);
                Paragraph::new(input.as_str()).render(inner, &mut self.back);
                if inner.width > 0 && inner.height > 0 {
                    let cx = inner
                        .x
                        .saturating_add(input.width() as u16)
                        .min(inner.right().saturating_sub(1));
                    Some((cx, inner.y, CursorShape::Beam))
                } else {
                    None
                }
            }
            OverlayState::PinnedCloseConfirm => {
                let w = area.width.min(54);
                let h = area.height.min(5);
                let modal = RatatuiRect::new(
                    area.x.saturating_add(area.width.saturating_sub(w) / 2),
                    area.y.saturating_add(area.height.saturating_sub(h) / 2),
                    w,
                    h,
                )
                .intersection(area);
                Clear.render(modal, &mut self.back);
                let block = Block::default()
                    .title(" Pinned Tab Close Guard ")
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(rgb(theme.danger)))
                    .style(Style::default().bg(rgb(theme.overlay_bg)).fg(rgb(theme.bar_fg)));
                let inner = block.inner(modal);
                block.render(modal, &mut self.back);
                Paragraph::new(
                    "This tab is pinned.\nPress [y / Enter] to force close, or [n / Esc] to cancel.",
                )
                .render(inner, &mut self.back);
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

fn rgb(c: Rgb) -> RColor {
    RColor::Rgb(c.0, c.1, c.2)
}

fn put_str(buf: &mut Buffer, start_x: u16, y: u16, text: &str, style: Style, max_x: u16) {
    let max_x = max_x.min(buf.area.width);
    if y >= buf.area.height || start_x >= max_x {
        return;
    }

    // If starting on the trailing spacer of a pre-existing wide char, blank its leading half
    // so the wide glyph does not visually bleed over `start_x`.
    if start_x > 0 && buf.cell((start_x, y)).is_some_and(|c| c.skip) {
        if let Some(prev) = buf.cell_mut((start_x - 1, y)) {
            prev.set_skip(false);
            prev.set_symbol(" ");
        }
    }

    let mut x = start_x;
    for raw_ch in text.chars() {
        let ch = if raw_ch.is_control() { ' ' } else { raw_ch };
        let cw = match unicode_width::UnicodeWidthChar::width(ch) {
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
    if x < buf.area.width && buf.cell((x, y)).is_some_and(|c| c.skip) {
        if let Some(orphaned) = buf.cell_mut((x, y)) {
            orphaned.set_skip(false);
            orphaned.set_symbol(" ");
        }
    }
}

/// Truncates `s` on UTF-8 char boundaries so its Unicode display width is at most `max_width`.
fn truncate_to_width(s: &str, max_width: usize) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    for ch in s.chars() {
        let ch = if ch.is_control() { ' ' } else { ch };
        let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + cw > max_width {
            break;
        }
        out.push(ch);
        used += cw;
    }
    out
}

fn truncate(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else if max_chars > 1 {
        let mut out: String = s.chars().take(max_chars - 1).collect();
        out.push('…');
        out
    } else {
        s.chars().take(max_chars).collect()
    }
}

fn centered_rect(percent_x: u16, percent_y: u16, area: RatatuiRect) -> RatatuiRect {
    let w = ((area.width as u32 * percent_x as u32) / 100)
        .max(30)
        .min(area.width as u32) as u16;
    let h = ((area.height as u32 * percent_y as u32) / 100)
        .max(8)
        .min(area.height as u32) as u16;
    let x = area.x.saturating_add(area.width.saturating_sub(w) / 2);
    let y = area.y.saturating_add(area.height.saturating_sub(h) / 2);
    RatatuiRect::new(x, y, w, h).intersection(area)
}

fn format_ssh_pill(ssh: &SshContext, config: &Config, theme: &Theme, nerd: bool) -> (String, Rgb) {
    let mut icon = if nerd { "⇄" } else { "SSH" }.to_string();
    let mut color = theme.info;

    for rule in &config.ssh.styles {
        if glob_match(&rule.pattern, &ssh.alias) {
            if !rule.icon.is_empty() && nerd {
                icon = rule.icon.clone();
            } else if !nerd && rule.color.eq_ignore_ascii_case("red") {
                icon = "!".to_string();
            }
            color = match rule.color.to_ascii_lowercase().as_str() {
                "red" => theme.danger,
                "yellow" | "amber" => theme.warning,
                "cyan" | "blue" => theme.info,
                _ => theme.info,
            };
            break;
        }
    }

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
        format!(" {icon} {jump_prefix}{user_prefix}{} ", ssh.alias),
        color,
    )
}

fn resolve_nerd_fonts(mode: NerdFontsMode) -> bool {
    match mode {
        NerdFontsMode::True => true,
        NerdFontsMode::False => false,
        NerdFontsMode::Auto => {
            if let Ok(term_prog) = std::env::var("TERM_PROGRAM") {
                let lp = term_prog.to_ascii_lowercase();
                if lp.contains("ghostty")
                    || lp.contains("kitty")
                    || lp.contains("wezterm")
                    || lp.contains("iterm")
                {
                    return true;
                }
            }
            let lang = std::env::var("LANG")
                .or_else(|_| std::env::var("LC_ALL"))
                .unwrap_or_default();
            lang.to_ascii_uppercase().contains("UTF-8")
                || lang.to_ascii_uppercase().contains("UTF8")
        }
    }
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
                        .fg(rgb(theme.tab_active_fg))
                        .bg(rgb(theme.tab_active_bg))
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
        assert_eq!(matched.bg, rgb(theme.tab_active_bg));
        // Unmatched cell (col 0, row 0) keeps default bg
        let unmatched = back.cell((0, 0)).unwrap();
        assert_ne!(unmatched.bg, rgb(theme.tab_active_bg));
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
            OverlayState::TextPrompt {
                kind: PromptKind::RenameTab(TabId::from("t1")),
                input: "hello 🚀".into(),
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
}
